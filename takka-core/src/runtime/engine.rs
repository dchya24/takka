use super::protocol::{
    ConnectionCapabilities, InitOverrides, NotificationKind, ProtocolEvent, Request, PROTOCOL_NAME,
    PROTOCOL_VERSION,
};
use super::transport::Transport;
use crate::events::Event;
use crate::providers::{LLMProvider, OpenAIProvider};
use crate::sync;
use crate::{
    Config, Orchestrator, QuestionAnswer, QuestionHandler, QuestionPrompt, SkillTool,
    SpawnSubagentTool, TodoChangeHandler, TodoItem, ToolDeps, ToolRegistry,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

/// Single choke point for every engine event write: opt-out filtering is
/// applied here AND only here. The `NotificationKind` allowlist guarantees
/// interactive gates and per-request responses are never filtered — an
/// opt-out cannot kill a run in progress. Clones share the same opt-out
/// set, so filtering is global across the whole engine (handler sites
/// included).
pub struct EventSink<T: Transport> {
    transport: Arc<T>,
    opt_outs: Arc<Mutex<std::collections::HashSet<NotificationKind>>>,
}

impl<T: Transport> EventSink<T> {
    pub fn new(
        transport: Arc<T>,
        opt_outs: Arc<Mutex<std::collections::HashSet<NotificationKind>>>,
    ) -> Self {
        Self {
            transport,
            opt_outs,
        }
    }

    /// Replace the opt-out set (connection-level, set at `Init`).
    pub fn set_opt_outs(&self, kinds: &[NotificationKind]) {
        *sync::lock(&self.opt_outs) = kinds.iter().copied().collect();
    }

    fn suppressed(&self, event: &Event) -> bool {
        let kind = match event {
            Event::Thinking { .. } => NotificationKind::Thinking,
            Event::AssistantDelta { .. } => NotificationKind::AssistantDelta,
            Event::Warning { .. } => NotificationKind::Warning,
            Event::TodoChanged { .. } => NotificationKind::TodoChanged,
            _ => return false,
        };
        sync::lock(&self.opt_outs).contains(&kind)
    }

    pub fn send(&self, request_id: Option<String>, event: Event) {
        if self.suppressed(&event) {
            return;
        }
        if let Err(error) = self
            .transport
            .write_event(&ProtocolEvent::new(request_id, event))
        {
            tracing::warn!(%error, "failed to write runtime event");
        }
    }
}

impl<T: Transport> Clone for EventSink<T> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            opt_outs: self.opt_outs.clone(),
        }
    }
}

pub struct RuntimeEngine<T: Transport> {
    transport: Arc<T>,
    sink: EventSink<T>,
    orchestrator: Option<Arc<Orchestrator>>,
    /// Strict initialization gate: only a successful `Request::Init` (or
    /// an embedded `with_session`/`with_provider` constructor) opens the
    /// resource requests below.
    initialized: bool,
    /// Capabilities declared at `Init` — immutable afterwards.
    capabilities: ConnectionCapabilities,
    /// Daemon shared secret (Fase 3a). `None` (default) = non-daemon:
    /// `Init` tokens are ignored entirely (jalur lama).
    daemon_token: Option<String>,
    /// Adopt-on-re-init (Fase 3a, daemon-only): ketika true, `Init`
    /// kedua yang kompatibel meng-adopt session berjalan alih-alih
    /// ditolak strict. Default `false` — embedded/spawned tidak berubah.
    adopt_on_reinit: bool,
    /// Overrides yang BERJALAN: disimpan saat init pertama sukses saja
    /// (adopt tidak menimpa) — pembanding untuk mismatch config.
    current_overrides: InitOverrides,
    /// Discovered skill index — populated by [`Self::initialize`], used
    /// by `Request::SkillActivate` (resolve + inject).
    skill_index: Option<Arc<std::sync::RwLock<crate::SkillIndex>>>,
    /// Loaded config, kept for `Request::SetSessionModel` (provider +
    /// model lookup, reorder, persist). `None` for embedded sessions
    /// built via `with_session`/`with_provider`.
    session_config: Option<crate::Config>,
    /// Where `session_config` was loaded from — model switches are
    /// written back there (never to the ambient config unless the engine
    /// actually loaded it).
    session_config_path: Option<std::path::PathBuf>,
    /// Steer queue (Fase 2b): `Request::Steer` pushes here while a run
    /// is active; the orchestrator's steering source drains the whole
    /// FIFO at each iteration boundary. One shared `Arc` connects the
    /// engine arm to the orchestrator hook, wherever it was built.
    steer_queue: Arc<Mutex<std::collections::VecDeque<String>>>,
    running: Arc<AtomicBool>,
    current_request_id: Arc<Mutex<Option<String>>>,
    pending_question: Arc<Mutex<Option<mpsc::Sender<Vec<QuestionAnswer>>>>>,
    pending_confirmation: Arc<Mutex<Option<mpsc::Sender<bool>>>>,
    run_threads: Vec<std::thread::JoinHandle<()>>,
}

impl<T: Transport> RuntimeEngine<T> {
    pub fn new(transport: T) -> Self {
        let transport = Arc::new(transport);
        let sink = EventSink::new(
            transport.clone(),
            Arc::new(Mutex::new(std::collections::HashSet::new())),
        );
        Self {
            transport,
            sink,
            orchestrator: None,
            initialized: false,
            session_config: None,
            session_config_path: None,
            capabilities: ConnectionCapabilities::default(),
            daemon_token: None,
            adopt_on_reinit: false,
            current_overrides: InitOverrides::default(),
            skill_index: None,
            steer_queue: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            running: Arc::new(AtomicBool::new(false)),
            current_request_id: Arc::new(Mutex::new(None)),
            pending_question: Arc::new(Mutex::new(None)),
            pending_confirmation: Arc::new(Mutex::new(None)),
            run_threads: Vec::new(),
        }
    }

    pub fn with_session(transport: T, provider: Arc<dyn LLMProvider>, tools: ToolRegistry) -> Self {
        let mut engine = Self::new(transport);
        let mut orchestrator = Orchestrator::new(provider, tools);
        engine.install_steering_source(&mut orchestrator);
        engine.orchestrator = Some(Arc::new(orchestrator));
        engine.initialized = true;
        engine
    }

    /// Declare connection capabilities for an embedded session — the
    /// in-process equivalent of the wire `Init.capabilities`. Must be
    /// called before `run()`; capabilities stay immutable once the loop
    /// serves requests (a second init is rejected).
    pub fn with_capabilities(mut self, capabilities: ConnectionCapabilities) -> Self {
        self.sink.set_opt_outs(&capabilities.opt_out_notify);
        self.capabilities = capabilities;
        self
    }

    /// Declare the daemon shared secret (Fase 3a). `None` (default)
    /// berarti engine bukan daemon: token pada `Init` di-ignored dan
    /// jalur strict lama tetap berlaku.
    pub fn set_daemon_token(&mut self, token: Option<String>) {
        self.daemon_token = token;
    }

    /// Enable adopt-on-re-init (Fase 3a, daemon-only): a second
    /// compatible `Init` adopts the running session instead of being
    /// rejected. Default `false`.
    pub fn set_adopt_on_reinit(&mut self, enabled: bool) {
        self.adopt_on_reinit = enabled;
    }

    pub fn with_provider(transport: T, provider: Arc<dyn LLMProvider>) -> Self {
        let mut engine = Self::new(transport);
        let question_handler = RuntimeQuestionHandler {
            sink: engine.sink.clone(),
            current_request_id: engine.current_request_id.clone(),
            pending: engine.pending_question.clone(),
        };
        let todo_handler = RuntimeTodoHandler {
            sink: engine.sink.clone(),
            current_request_id: engine.current_request_id.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut deps = ToolDeps::new();
        deps.question_handler = Some(Arc::new(question_handler));
        deps.todo_handler = Some(Box::new(todo_handler));
        deps.cancel = Some(cancel.clone());
        let tools = ToolRegistry::new();
        for tool in crate::tools::builtin_tools_with_deps(deps) {
            tools.register(tool);
        }
        let mut orchestrator = Orchestrator::new(provider, tools);
        orchestrator.set_cancel_handle(cancel);
        let sink = engine.sink.clone();
        let current_request_id = engine.current_request_id.clone();
        let pending_confirmation = engine.pending_confirmation.clone();
        orchestrator.set_confirmation_handler(move |request| {
            let (sender, receiver) = mpsc::channel();
            *sync::lock(&pending_confirmation) = Some(sender);
            let request_id = sync::lock(&current_request_id).clone();
            sink.send(
                request_id,
                Event::ConfirmationRequest {
                    target: request.target.clone(),
                    action: request.action,
                    description: request.description,
                    risk_level: request.risk_level.as_str().to_string(),
                },
            );
            receiver.recv().unwrap_or(false)
        });
        engine.install_steering_source(&mut orchestrator);
        engine.orchestrator = Some(Arc::new(orchestrator));
        engine.initialized = true;
        engine
    }

    pub fn run(&mut self) {
        self.emit(
            None,
            Event::Ready {
                protocol: PROTOCOL_NAME.to_string(),
                version: PROTOCOL_VERSION,
            },
        );

        loop {
            let request = match self.transport.read_request() {
                Ok(Some(request)) => request,
                Ok(None) => break,
                Err(error) => {
                    self.emit(
                        None,
                        Event::Error {
                            message: format!("protocol_error: {error}"),
                        },
                    );
                    continue;
                }
            };
            if request.v != PROTOCOL_VERSION {
                self.emit(
                    Some(request.id),
                    Event::Error {
                        message: format!("unsupported protocol version: {}", request.v),
                    },
                );
                continue;
            }

            match request.request {
                Request::Init {
                    overrides,
                    capabilities,
                    daemon_token,
                } => {
                    // Daemon token (Fase 3a): dicek SEBELUM jalur
                    // init/adopt mana pun — token salah tidak pernah
                    // menyentuh session.
                    if let Some(expected) = &self.daemon_token {
                        if daemon_token.as_deref() != Some(expected.as_str()) {
                            self.emit(
                                Some(request.id),
                                Event::Error {
                                    message: "unauthorized".to_string(),
                                },
                            );
                            continue;
                        }
                    }
                    if self.initialized && !self.adopt_on_reinit {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "already initialized".to_string(),
                            },
                        );
                        continue;
                    }
                    if self.initialized {
                        // Adopt path (daemon-only): frontend yang reconnect
                        // mengambil alih session berjalan. Caps dan opt-out
                        // TIDAK ditimpa — engine berjalan tetap menang
                        // (opt-out baru di-ignore, bukan fatal).
                        if !self.capabilities.compatible_caps(&capabilities) {
                            self.emit(
                                Some(request.id),
                                Event::Error {
                                    message: "capability 'experimental_api' required".to_string(),
                                },
                            );
                            continue;
                        }
                        if self.current_overrides != overrides {
                            self.emit(
                                Some(request.id),
                                Event::Error {
                                    message:
                                        "daemon already running with different config; restart daemon or match its config"
                                            .to_string(),
                                },
                            );
                            continue;
                        }
                        let session_id = self.orchestrator.as_ref().and_then(|o| o.session_id());
                        self.emit(
                            Some(request.id.clone()),
                            Event::InitOk {
                                protocol: PROTOCOL_NAME.to_string(),
                                version: PROTOCOL_VERSION,
                            },
                        );
                        self.emit(Some(request.id), Event::SessionAdopted { session_id });
                        continue;
                    }
                    match self.initialize(overrides.clone()) {
                        Ok(()) => {
                            self.current_overrides = overrides;
                            self.capabilities = capabilities.clone();
                            self.sink.set_opt_outs(&capabilities.opt_out_notify);
                            self.initialized = true;
                            self.emit(
                                Some(request.id),
                                Event::InitOk {
                                    protocol: PROTOCOL_NAME.to_string(),
                                    version: PROTOCOL_VERSION,
                                },
                            );
                        }
                        Err(message) => self.emit(Some(request.id), Event::Error { message }),
                    }
                }
                Request::Run { task, attachments } => {
                    if !self.initialized {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                        continue;
                    }
                    self.start_run(request.id, task, attachments);
                }
                Request::Cancel => {
                    if let Some(orchestrator) = self.orchestrator.as_ref() {
                        orchestrator.cancel_handle().store(true, Ordering::SeqCst);
                    }
                }
                Request::Steer { content } => {
                    if !self.initialized {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                    } else if !self.running.load(Ordering::SeqCst) {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "no active run".to_string(),
                            },
                        );
                    } else {
                        sync::lock(&self.steer_queue).push_back(content.clone());
                        self.emit(Some(request.id), Event::SteerQueued { content });
                    }
                }
                Request::ResetSession => {
                    if let Some(orchestrator) = self.orchestrator.as_ref() {
                        orchestrator.clear_memory();
                        orchestrator.reset_cancel();
                        orchestrator.clear_event_handlers();
                        self.emit(Some(request.id), Event::SessionReset);
                    } else {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                    }
                }
                Request::SearchMemory { query } => {
                    let Some(orchestrator) = self.orchestrator.as_ref() else {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                        continue;
                    };
                    let matches = orchestrator
                        .search_memory(&query)
                        .into_iter()
                        .map(|(role, content)| crate::events::MemorySearchMatch {
                            role: role.as_str().to_string(),
                            content,
                        })
                        .collect();
                    self.emit(
                        Some(request.id),
                        Event::MemorySearchResult { query, matches },
                    );
                }
                Request::AddSystemMessage { content } => {
                    if let Some(orchestrator) = self.orchestrator.as_ref() {
                        orchestrator.add_system_message(content);
                    } else {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                    }
                }
                Request::ListTools => {
                    let Some(orchestrator) = self.orchestrator.as_ref() else {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                        continue;
                    };
                    let tools = orchestrator
                        .tool_registry()
                        .list()
                        .into_iter()
                        .map(|schema| crate::events::ToolInfo {
                            name: schema.name,
                            description: schema.description,
                        })
                        .collect();
                    self.emit(Some(request.id), Event::ToolList { tools });
                }
                Request::SkillActivate { name } => {
                    self.handle_skill_activate(request.id, name);
                }
                Request::Plan {
                    goal,
                    require_approval,
                } => {
                    if !self.initialized {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                        continue;
                    }
                    if !self.capabilities.experimental_api {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "capability 'experimental_api' required".to_string(),
                            },
                        );
                        continue;
                    }
                    self.handle_plan(request.id, goal, require_approval);
                }
                Request::Shutdown => break,
                // ACP `session/load` / `session/resume`: load a stored
                // checkpoint onto this session's orchestrator. The stored
                // history streams out as `HistoryReplay` events before the
                // `SessionLoaded` ack; a failed load answers as `Error`.
                Request::LoadSession { session_id } => {
                    if self.orchestrator.is_none() {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                        continue;
                    }
                    // `resume_session` needs `&mut`: the orchestrator is
                    // only safely exclusive while no run is active (a run
                    // clones the Arc into its event handler). Same busy gate
                    // as `Request::Run`.
                    if self.running.swap(true, Ordering::SeqCst) {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "busy: another run is active".to_string(),
                            },
                        );
                        continue;
                    }
                    self.running.store(false, Ordering::SeqCst);
                    let orchestrator =
                        Arc::get_mut(self.orchestrator.as_mut().expect("checked above"))
                            .expect("no run holds the orchestrator between runs");
                    orchestrator.reset_cancel();
                    // Outside a run the orchestrator has no event
                    // subscribers: forward the replayed history to this
                    // request's reply stream, then drop the handler again
                    // (a run re-subscribes its own handlers anyway).
                    let sink = self.sink.clone();
                    let reply_id = request.id.clone();
                    orchestrator.clear_event_handlers();
                    orchestrator.on_event(move |event| {
                        if matches!(event, Event::HistoryReplay { .. }) {
                            sink.send(Some(reply_id.clone()), event);
                        }
                    });
                    let store = crate::session::SessionStore::new(session_store_root(
                        &self.current_overrides,
                    ));
                    let outcome = orchestrator.resume_session(store, &session_id);
                    orchestrator.clear_event_handlers();
                    match outcome {
                        Ok(()) => self.emit(
                            Some(request.id),
                            Event::SessionLoaded {
                                session_id: session_id.clone(),
                            },
                        ),
                        Err(error) => self.emit(
                            Some(request.id),
                            Event::Error {
                                message: error.to_string(),
                            },
                        ),
                    }
                }
                // ACP model switch (`session/set_config_option`, model
                // option): rebuild the provider + model, refresh the
                // spawn_subagent tool, persist the reorder, and ack. Needs
                // exclusive orchestrator access — same gate as Run.
                Request::SetSessionModel { model } => {
                    if self.session_config.is_none() {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                        continue;
                    }
                    let Some((provider_name, model_id)) = model.split_once('/') else {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: format!(
                                    "invalid model id: {model:?} (expected \"<provider>/<model>\")"
                                ),
                            },
                        );
                        continue;
                    };
                    if self.running.swap(true, Ordering::SeqCst) {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "busy: another run is active".to_string(),
                            },
                        );
                        continue;
                    }
                    self.running.store(false, Ordering::SeqCst);
                    let config = self.session_config.as_mut().expect("checked above");
                    let orchestrator =
                        Arc::get_mut(self.orchestrator.as_mut().expect("checked above"))
                            .expect("no run holds the orchestrator between runs");
                    let outcome = apply_session_model(
                        config,
                        self.session_config_path.as_deref(),
                        orchestrator,
                        provider_name,
                        model_id,
                    );
                    match outcome {
                        Ok(()) => self.emit(
                            Some(request.id),
                            Event::SessionModelChanged {
                                provider: provider_name.to_string(),
                                model: model_id.to_string(),
                            },
                        ),
                        Err(message) => self.emit(Some(request.id), Event::Error { message }),
                    }
                }
                // Client's "always allow": add the command to the safety
                // engine's dynamic auto-approve list (fire-and-forget).
                Request::AllowCommand { command } => {
                    if let Some(orchestrator) = self.orchestrator.as_ref() {
                        orchestrator.allow_command(&command);
                    } else {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                    }
                }
                // ACP `session/set_mode` (D9): switch the permission mode of
                // the running session. Safety is consulted per boundary, so
                // the new mode governs the next turn.
                Request::SetPermissionMode { mode } => {
                    if let Some(orchestrator) = self.orchestrator.as_ref() {
                        orchestrator.set_permission_mode(mode);
                        self.current_overrides.permission_mode = Some(mode);
                        self.emit(Some(request.id), Event::PermissionModeChanged { mode });
                    } else {
                        self.emit(
                            Some(request.id),
                            Event::Error {
                                message: "not initialized".to_string(),
                            },
                        );
                    }
                }
                Request::QuestionResponse { answers, .. } => {
                    if let Some(sender) = sync::lock(&self.pending_question).take() {
                        let _ = sender.send(answers);
                    } else {
                        self.emit(
                            Some(request.id),
                            Event::Warning {
                                message: "no question response is pending".to_string(),
                            },
                        );
                    }
                }
                Request::ConfirmResponse { approved, .. } => {
                    if let Some(sender) = sync::lock(&self.pending_confirmation).take() {
                        let _ = sender.send(approved);
                    } else {
                        self.emit(
                            Some(request.id),
                            Event::Warning {
                                message: "no confirmation response is pending".to_string(),
                            },
                        );
                    }
                }
            }
        }

        for handle in self.run_threads.drain(..) {
            let _ = handle.join();
        }
    }

    fn initialize(&mut self, overrides: super::protocol::InitOverrides) -> Result<(), String> {
        let config = match overrides.config_path.as_deref() {
            Some(path) => Config::load_from_path(path)
                .ok_or_else(|| format!("failed to load config from: {path}"))?,
            None => Config::load().unwrap_or_else(Config::fallback),
        };
        self.session_config_path = overrides.config_path.as_ref().map(std::path::PathBuf::from);
        self.session_config = Some(config.clone());
        let provider_config = config
            .to_provider_config()
            .ok_or_else(|| "no provider configured".to_string())?;
        let model = overrides
            .model
            .clone()
            .unwrap_or_else(|| provider_config.default_model.clone());
        // Developer switch (`TAKKA_CASSETTE`): replay/record this session.
        let provider = crate::providers::wrap_provider_from_env(Arc::new(OpenAIProvider::new(
            provider_config,
        )))
        .map_err(|e| e.to_string())?;

        let cancel = Arc::new(AtomicBool::new(false));
        let mut deps = self.runtime_tool_deps();
        deps.url_policy = config.url_policy();
        deps.cancel = Some(cancel.clone());
        let tools = ToolRegistry::new();
        for tool in crate::tools::builtin_tools_with_deps(deps) {
            tools.register(tool);
        }
        tools.register(Box::new(
            SpawnSubagentTool::new(provider.clone(), tools.clone(), model.clone())
                .with_mode(overrides.permission_mode.unwrap_or_default()),
        ));

        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let discovery_config: crate::DiscoveryConfig = (&config.skills).into();
        let skill_index = Arc::new(std::sync::RwLock::new(crate::discover_skills(
            &discovery_config,
        )));
        self.skill_index = Some(skill_index.clone());
        tools.register(Box::new(SkillTool::new(skill_index.clone())));

        let project_instructions = crate::load_project_instructions(&cwd).map(|(_, text)| text);
        let skills_section = {
            let index = skill_index.read().unwrap();
            let pairs: Vec<(&str, &str)> = index
                .all()
                .iter()
                .map(|skill| (skill.name(), skill.description()))
                .collect();
            crate::skills_system_section(&pairs)
        };
        let prompt_override = overrides
            .system_prompt
            .as_deref()
            .or(config.system_prompt.as_deref());
        let mut system_prompt = crate::assemble_system_prompt(
            None,
            project_instructions.as_deref(),
            skills_section.as_deref(),
            prompt_override,
        );
        if let Some(memory) = crate::assemble_memory_section(&cwd) {
            system_prompt.push_str("\n\n---\n# Persistent Memory\n\n");
            system_prompt.push_str(&memory);
        }

        let mut orchestrator = Orchestrator::new(provider, tools);
        orchestrator.set_cancel_handle(cancel);
        orchestrator.set_model(model);
        orchestrator.set_system_prompt(system_prompt);
        // Boot permission mode: explicit override wins, then the
        // per-project config default, then `default` (pre-existing).
        orchestrator.set_permission_mode(
            overrides
                .permission_mode
                .or(config.agent.default_permission_mode)
                .unwrap_or_default(),
        );
        // User-configured auto-approve list: `auto_approve_commands`
        // replaces the built-in one, `auto_approve_extra_commands` adds to it.
        apply_auto_approve_config(&mut orchestrator, &config.safety);
        apply_safety_config(&mut orchestrator, &config.safety);
        if let Some(session_id) = overrides.session_id.as_deref() {
            // Stable session identity (ACP): persist under the adopted id so
            // `Request::LoadSession` can find the checkpoint later.
            orchestrator.set_session_store(crate::session::SessionStore::new(session_store_root(
                &overrides,
            )));
            orchestrator.adopt_session_id(session_id);
        }
        if config.agent.auto_compact_with_llm {
            orchestrator.set_auto_compact_with_llm(true);
        }
        if let Some(summarizer) = config.agent.summarizer_model {
            orchestrator.set_summarizer_model(summarizer);
        }
        if let Some(max_iterations) = config.agent.max_iterations {
            orchestrator.set_max_iterations(max_iterations);
        }
        // O-03 cadenced compaction + O-05 plan-then-execute (both default
        // to the loop's compiled-in behaviour when unset).
        orchestrator.set_compaction_cadence(config.agent.compaction_cadence.unwrap_or(10));
        if config.agent.plan_then_execute {
            orchestrator.set_plan_then_execute(true);
        }
        // Spend ceiling (`agent.max_cost_usd`): `None` leaves the loop
        // unlimited, exactly as before the key existed.
        orchestrator.set_max_cost_usd(config.agent.max_cost_usd);
        // Session spend ceiling (P-07): `None` leaves the session
        // unlimited, exactly as before the key existed.
        orchestrator.set_max_cost_usd_per_session(config.agent.max_cost_usd_per_session);
        self.install_confirmation_handler(&mut orchestrator);
        self.install_steering_source(&mut orchestrator);
        self.orchestrator = Some(Arc::new(orchestrator));
        Ok(())
    }

    /// Bind the engine's steer queue to an orchestrator (Fase 2b): the
    /// steering source drains the whole FIFO at every iteration boundary
    /// (Fase 2b orchestrator poll). One shared `Arc` queue is used
    /// across the engine field and this closure.
    fn install_steering_source(&self, orchestrator: &mut Orchestrator) {
        let queue = self.steer_queue.clone();
        orchestrator.set_steering_source(Box::new(move || sync::lock(&queue).drain(..).collect()));
    }

    fn runtime_tool_deps(&self) -> ToolDeps {
        let mut deps = ToolDeps::new();
        deps.question_handler = Some(Arc::new(RuntimeQuestionHandler {
            sink: self.sink.clone(),
            current_request_id: self.current_request_id.clone(),
            pending: self.pending_question.clone(),
        }));
        deps.todo_handler = Some(Box::new(RuntimeTodoHandler {
            sink: self.sink.clone(),
            current_request_id: self.current_request_id.clone(),
        }));
        deps
    }

    fn install_confirmation_handler(&self, orchestrator: &mut Orchestrator) {
        let sink = self.sink.clone();
        let current_request_id = self.current_request_id.clone();
        let pending_confirmation = self.pending_confirmation.clone();
        orchestrator.set_confirmation_handler(move |request| {
            let (sender, receiver) = mpsc::channel();
            *sync::lock(&pending_confirmation) = Some(sender);
            let request_id = sync::lock(&current_request_id).clone();
            sink.send(
                request_id,
                Event::ConfirmationRequest {
                    target: request.target.clone(),
                    action: request.action,
                    description: request.description,
                    risk_level: request.risk_level.as_str().to_string(),
                },
            );
            receiver.recv().unwrap_or(false)
        });
    }

    /// `Request::SkillActivate`: resolve the skill from the daemon's
    /// discovered index, inject its instructions as a system message,
    /// and report the outcome.
    fn handle_skill_activate(&mut self, request_id: String, name: String) {
        let Some(orchestrator) = self.orchestrator.as_ref() else {
            self.emit(
                Some(request_id),
                Event::Error {
                    message: "not initialized".to_string(),
                },
            );
            return;
        };
        let Some(index) = self.skill_index.as_ref() else {
            self.emit(
                Some(request_id),
                Event::SkillActivatedResult {
                    skill: name.clone(),
                    activated: false,
                    message: Some("no skills discovered in this session".to_string()),
                    content: String::new(),
                },
            );
            return;
        };

        let skill = index.read().unwrap().get(&name).cloned();
        match skill {
            None => {
                self.emit(
                    Some(request_id),
                    Event::SkillActivatedResult {
                        skill: name.clone(),
                        activated: false,
                        message: Some(format!("skill '{name}' not found")),
                        content: String::new(),
                    },
                );
            }
            Some(skill) => {
                // Full content: SKILL.md body + referenced files, same
                // policy the CLI used in-process.
                let mut content = skill.body.clone();
                if let Ok(entries) = std::fs::read_dir(&skill.dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_file() {
                            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                            if fname == "SKILL.md" {
                                continue;
                            }
                            if let Ok(text) = std::fs::read_to_string(&path) {
                                content.push_str(&format!(
                                    "\n\n---\n# Referenced file: {}\n\n{}",
                                    fname, text
                                ));
                            }
                        }
                    }
                }
                orchestrator.add_system_message(format!(
                    "---\n# Active Skill: {} — {}\n\n{}",
                    skill.name(),
                    skill.description(),
                    content
                ));
                self.emit(
                    Some(request_id),
                    Event::SkillActivatedResult {
                        skill: name.clone(),
                        activated: true,
                        message: None,
                        content,
                    },
                );
            }
        }
    }

    /// `Request::Plan`: full planner cycle on its own thread — LLM plan
    /// creation, approval gate (routed through the standard
    /// confirmation channel when `require_approval`), then execution.
    /// Planner events stream to the transport tagged with the request id.
    fn handle_plan(&mut self, request_id: String, goal: String, require_approval: bool) {
        let Some(orchestrator) = self.orchestrator.clone() else {
            self.emit(
                Some(request_id),
                Event::Error {
                    message: "not initialized".to_string(),
                },
            );
            return;
        };

        let provider = orchestrator.provider();
        let tools = orchestrator.tool_registry().clone();
        let sink = self.sink.clone();
        let pending_confirmation = self.pending_confirmation.clone();
        let current_request_id = self.current_request_id.clone();
        let running = self.running.clone();

        *sync::lock(&self.current_request_id) = Some(request_id.clone());

        let handle = std::thread::spawn(move || {
            let write = |event: crate::events::Event| {
                sink.send(sync::lock(&current_request_id).clone(), event);
            };

            let planner = crate::PlannerAgent::new(provider).with_config(crate::PlannerConfig {
                require_approval,
                ..Default::default()
            });

            // Forward planner lifecycle events to the transport.
            {
                let sink = sink.clone();
                let current_request_id = current_request_id.clone();
                planner.on(move |event| {
                    sink.send(sync::lock(&current_request_id).clone(), event);
                });
            }

            // Approval gate: surface the rendered plan through the same
            // confirmation channel the CLI already answers.
            if require_approval {
                let pending = pending_confirmation.clone();
                let sink = sink.clone();
                let current_request_id = current_request_id.clone();
                planner.set_approval_callback(move |plan| {
                    let steps = plan
                        .steps
                        .iter()
                        .map(|step| crate::events::PlanStepInfo {
                            id: step.id.clone(),
                            description: step.description.clone(),
                        })
                        .collect();
                    // Install the reply channel BEFORE announcing the
                    // gate. The frontend answers as soon as it sees
                    // `PlanApprovalRequest`, and the engine thread
                    // forwards `ConfirmResponse` into whatever sender is
                    // installed at that instant. Announcing first left a
                    // window where a fast reply found no sender, was
                    // dropped as "no confirmation response is pending",
                    // and the planner then waited for an answer that had
                    // already arrived (issue #4: a run that wedges until
                    // the test deadline with no events). Same order as
                    // `install_confirmation_handler` and the question
                    // handler.
                    let (sender, receiver) = mpsc::channel();
                    *sync::lock(&pending) = Some(sender);
                    sink.send(
                        sync::lock(&current_request_id).clone(),
                        Event::PlanApprovalRequest {
                            plan_id: plan.id.clone(),
                            goal: plan.goal.clone(),
                            steps,
                        },
                    );
                    receiver.recv().unwrap_or(false)
                });
            }

            let result = planner
                .create_plan(&goal, &tools)
                .and_then(|mut plan| planner.execute_plan(&mut plan, &tools));

            match result {
                Ok(plan_result) => write(Event::Done {
                    result: format!(
                        "plan '{}': {} step(s) completed, {} failed",
                        goal, plan_result.steps_completed, plan_result.steps_failed
                    ),
                }),
                Err(error) => write(Event::Error {
                    message: error.to_string(),
                }),
            }
            running.store(false, Ordering::SeqCst);
        });
        self.run_threads.push(handle);
    }

    fn start_run(&mut self, request_id: String, task: String, attachments: Vec<crate::Attachment>) {
        if self.running.swap(true, Ordering::SeqCst) {
            self.emit(
                Some(request_id),
                Event::Error {
                    message: "busy: another run is active".to_string(),
                },
            );
            return;
        }

        let Some(orchestrator) = self.orchestrator.clone() else {
            self.running.store(false, Ordering::SeqCst);
            self.emit(
                Some(request_id),
                Event::Error {
                    message: "not initialized".to_string(),
                },
            );
            return;
        };

        *sync::lock(&self.current_request_id) = Some(request_id.clone());
        orchestrator.reset_cancel();
        orchestrator.clear_event_handlers();

        let sink = self.sink.clone();
        let running = self.running.clone();
        let current_request_id = self.current_request_id.clone();
        let event_request_id = request_id.clone();
        orchestrator.on_event(move |event| {
            let finished = match &event {
                Event::ToolOutput {
                    tool_call_id,
                    tool_name,
                    success,
                    ..
                } => Some(Event::ToolFinished {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    success: *success,
                }),
                _ => None,
            };
            sink.send(Some(event_request_id.clone()), event);
            if let Some(finished) = finished {
                sink.send(Some(event_request_id.clone()), finished);
            }
        });

        let sink = self.sink.clone();
        self.run_threads.push(std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime engine tokio runtime");
            let delta_sink = sink.clone();
            let delta_request_id = request_id.clone();
            let result = runtime.block_on(orchestrator.run_stream_with_attachments(
                &task,
                attachments,
                move |content| {
                    delta_sink.send(
                        Some(delta_request_id.clone()),
                        Event::AssistantDelta { content },
                    );
                },
            ));

            let event = match result {
                Ok(result) => Event::Done { result },
                Err(error) => Event::Error {
                    message: error.to_string(),
                },
            };
            sink.send(Some(request_id), event);
            running.store(false, Ordering::SeqCst);
            *sync::lock(&current_request_id) = None;
        }));
    }

    fn emit(&self, request_id: Option<String>, event: Event) {
        self.sink.send(request_id, event);
    }
}

struct RuntimeQuestionHandler<T: Transport> {
    sink: EventSink<T>,
    current_request_id: Arc<Mutex<Option<String>>>,
    pending: Arc<Mutex<Option<mpsc::Sender<Vec<QuestionAnswer>>>>>,
}

impl<T: Transport> QuestionHandler for RuntimeQuestionHandler<T> {
    fn handle(&self, questions: &[QuestionPrompt]) -> Vec<QuestionAnswer> {
        let request_id = sync::lock(&self.current_request_id).clone();
        let (sender, receiver) = mpsc::channel();
        *sync::lock(&self.pending) = Some(sender);
        self.sink.send(
            request_id,
            Event::QuestionRequest {
                questions: questions.to_vec(),
            },
        );
        receiver.recv().unwrap_or_else(|_| {
            questions
                .iter()
                .map(|question| QuestionAnswer {
                    question: question.question.clone(),
                    answer: vec![],
                    skipped: true,
                })
                .collect()
        })
    }
}

struct RuntimeTodoHandler<T: Transport> {
    sink: EventSink<T>,
    current_request_id: Arc<Mutex<Option<String>>>,
}

impl<T: Transport> TodoChangeHandler for RuntimeTodoHandler<T> {
    fn on_change(&self, todos: &[TodoItem]) {
        let request_id = sync::lock(&self.current_request_id).clone();
        self.sink.send(
            request_id,
            Event::TodoChanged {
                todos: todos.to_vec(),
            },
        );
    }
}

/// `Request::SetSessionModel` body: reorder the config so
/// `provider_name/model_id` is active, persist it, rebuild the provider,
/// and refresh the spawn_subagent tool so spawned children follow the
/// switch. Called between runs (the arm holds the busy gate).
fn apply_session_model(
    session_config: &mut crate::Config,
    config_path: Option<&std::path::Path>,
    orchestrator: &mut Orchestrator,
    provider_name: &str,
    model_id: &str,
) -> Result<(), String> {
    // Rebuilding the provider would drop the cassette (or, recording, truncate
    // it), so refuse before touching the persisted config.
    if crate::providers::cassette_env_active() {
        return Err(format!(
            "switching models is unavailable while {} is set",
            crate::providers::cassette::ENV_CASSETTE
        ));
    }
    let (active_provider, active_model) = session_config.activate_model(provider_name, model_id)?;
    let _ = active_provider;
    // Persist the reorder so a restart keeps the choice. Best-effort: a
    // failed write must not break the live switch.
    let persist = match config_path {
        Some(path) => session_config.save_to(path),
        None => session_config.save(),
    };
    if let Err(error) = persist {
        tracing::warn!(error = %error, "failed to persist the model switch");
    }
    let provider_config = session_config
        .to_provider_config()
        .ok_or_else(|| "no provider configured".to_string())?;
    let provider: Arc<dyn LLMProvider> = Arc::new(OpenAIProvider::new(provider_config));
    orchestrator.set_provider(provider.clone());
    orchestrator.set_model(active_model.clone());
    let tools = orchestrator.tool_registry().clone();
    tools.unregister("spawn_subagent");
    tools.register(Box::new(
        SpawnSubagentTool::new(provider, tools.clone(), active_model)
            .with_mode(orchestrator.permission_mode()),
    ));
    Ok(())
}

/// Apply the user's `safety.auto_approve_commands` (replaces the built-in
/// list) and `safety.auto_approve_extra_commands` (adds to it).
fn apply_auto_approve_config(
    orchestrator: &mut Orchestrator,
    safety: &crate::config::SafetyConfig,
) {
    if let Some(commands) = safety.auto_approve_commands.clone() {
        orchestrator.set_auto_approve_commands(commands);
    }
    if !safety.auto_approve_extra_commands.is_empty() {
        orchestrator.extend_auto_approve_commands(safety.auto_approve_extra_commands.clone());
    }
}

/// Apply the remaining user-facing `safety.*` keys the engine understands:
/// `blocked_commands` (added to the built-ins), `auto_approve_low_risk` and
/// `require_confirmation`.
fn apply_safety_config(orchestrator: &mut Orchestrator, safety: &crate::config::SafetyConfig) {
    if !safety.blocked_commands.is_empty() {
        orchestrator.extend_blocked_commands(safety.blocked_commands.clone());
    }
    orchestrator.set_auto_approve_low_risk(safety.auto_approve_low_risk);
    orchestrator.set_require_confirmation(safety.require_confirmation);
}

/// Root of the session checkpoint store for a connection. With a pinned
/// config file (hermetic tests, per-config deployments) sessions live in a
/// unique sibling directory of the config; otherwise the shared user
/// sessions directory applies.
fn session_store_root(overrides: &super::protocol::InitOverrides) -> std::path::PathBuf {
    session_store_root_for(overrides.config_path.as_deref())
}

/// Same as the connection's store root, from a config path alone. Lets a
/// host (the ACP adapter) check which session ids are already taken.
pub fn session_store_root_for(config_path: Option<&str>) -> std::path::PathBuf {
    match config_path {
        Some(path) => {
            let config = std::path::Path::new(path);
            let stem = config
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("takka");
            config
                .parent()
                .unwrap_or(config)
                .join(format!("{stem}-sessions"))
        }
        None => crate::config::sessions_dir(),
    }
}

#[cfg(test)]
mod auto_approve_config_tests {
    use super::*;
    use crate::config::SafetyConfig;
    use crate::providers::{
        ChatChunk, ChatRequest, ChatResponse, LLMProvider, ProviderError, ProviderResult,
        StreamResult,
    };
    use crate::ToolRegistry;

    fn orchestrator() -> Orchestrator {
        struct Never;
        impl LLMProvider for Never {
            fn provider_type(&self) -> &str {
                "never"
            }
            fn provider_id(&self) -> &str {
                "never"
            }
            fn chat(&self, _: ChatRequest) -> ProviderResult<ChatResponse> {
                unreachable!("not called")
            }
            fn chat_stream(&self, _: ChatRequest) -> StreamResult<ChatChunk, ProviderError> {
                unreachable!("not called")
            }
        }
        Orchestrator::new(Arc::new(Never), ToolRegistry::new())
    }

    #[test]
    fn unset_config_keeps_the_built_in_list() {
        let mut orch = orchestrator();
        apply_auto_approve_config(&mut orch, &SafetyConfig::default());
        assert!(orch.is_auto_approved_command("ls"));
        assert!(!orch.is_auto_approved_command("go test ./..."));
    }

    #[test]
    fn extra_commands_add_and_explicit_list_replaces() {
        let mut orch = orchestrator();
        let mut safety = SafetyConfig {
            auto_approve_extra_commands: vec!["go test".into()],
            ..SafetyConfig::default()
        };
        apply_auto_approve_config(&mut orch, &safety);
        assert!(orch.is_auto_approved_command("go test ./..."));
        assert!(orch.is_auto_approved_command("ls"));

        let mut orch = orchestrator();
        safety.auto_approve_commands = Some(vec!["ls".into()]);
        safety.auto_approve_extra_commands = Vec::new();
        apply_auto_approve_config(&mut orch, &safety);
        assert!(orch.is_auto_approved_command("ls"));
        assert!(!orch.is_auto_approved_command("git log"));
    }

    #[test]
    fn safety_keys_reach_the_engine() {
        // Defaults: a low-risk read runs, a user-blocked command does not.
        let mut orch = orchestrator();
        let safety = SafetyConfig {
            blocked_commands: vec!["terraform destroy".into()],
            ..SafetyConfig::default()
        };
        apply_safety_config(&mut orch, &safety);
        let blocked = orch
            .safety_for_test()
            .evaluate("run_command", Some("terraform destroy -auto-approve"));
        assert!(!blocked.allowed, "user-blocked command must be denied");
        let builtin = orch
            .safety_for_test()
            .evaluate("run_command", Some("mkfs.ext4 /dev/sda1"));
        assert!(!builtin.allowed, "built-in blocks must stay");

        // require_confirmation=false: a medium-risk command no longer prompts.
        let mut orch = orchestrator();
        let prompts = |o: &Orchestrator| {
            o.safety_for_test()
                .evaluate("run_command", Some("sudo apt update"))
                .needs_confirmation
        };
        assert!(prompts(&orch), "sanity: default prompts for sudo");
        let lax = SafetyConfig {
            require_confirmation: false,
            ..SafetyConfig::default()
        };
        apply_safety_config(&mut orch, &lax);
        assert!(!prompts(&orch));
    }
}
