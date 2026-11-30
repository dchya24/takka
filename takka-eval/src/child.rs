//! The agent side of one eval run. Runs in its own process (spawned by the
//! runner) with the task workdir as cwd, because the builtin tools resolve
//! relative paths against the process cwd and that is not safe to change
//! in a shared process.

use crate::task::TaskSpec;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use takka_core::providers::CassetteProvider;
use takka_core::safety::PermissionMode;
use takka_core::tools::{builtin_tools_with_deps, ToolDeps};
use takka_core::{Event, LLMProvider, Orchestrator, ToolRegistry};

/// Model name used for replay when neither the task nor `--model` sets one.
pub const DEFAULT_REPLAY_MODEL: &str = "eval-model";

/// An orchestrator feature the eval can switch off to measure what it buys.
/// Default behaviour (all on) is what ships; these exist for ablation runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Feature {
    /// P-01 semantic loop nudge (the exact-match abort stays on).
    #[value(name = "loop-nudge")]
    LoopNudge,
    /// P-02 single in-loop retry of transient tool errors.
    #[value(name = "auto-retry")]
    AutoRetry,
    /// P-06 graduated tool-set shrinking at 80%/90% of the iteration cap.
    #[value(name = "budget-shaping")]
    BudgetShaping,
    /// Replacing tool results older than the newest few with a placeholder.
    /// Disabling keeps every result verbatim.
    #[value(name = "result-clearing")]
    ResultClearing,
}

impl Feature {
    /// The CLI spelling, used when passing the switch on to the child.
    pub fn name(self) -> &'static str {
        match self {
            Feature::LoopNudge => "loop-nudge",
            Feature::AutoRetry => "auto-retry",
            Feature::BudgetShaping => "budget-shaping",
            Feature::ResultClearing => "result-clearing",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ProviderSource {
    /// Replay a cassette. Hermetic: no config, no network.
    Cassette(PathBuf),
    /// Real provider built from an explicit config file.
    Live { config_path: PathBuf },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChildOutcome {
    pub answer: Option<String>,
    pub error: Option<String>,
    pub events: Vec<Event>,
    pub wall_ms: u64,
    pub model: String,
}

pub fn build_provider(
    source: &ProviderSource,
    model_override: Option<&str>,
) -> Result<(Arc<dyn LLMProvider>, String)> {
    match source {
        ProviderSource::Cassette(path) => {
            let p = CassetteProvider::from_path(path)
                .map_err(|e| anyhow::anyhow!("{e}"))
                .with_context(|| format!("loading cassette {}", path.display()))?;
            Ok((
                Arc::new(p),
                model_override.unwrap_or(DEFAULT_REPLAY_MODEL).to_string(),
            ))
        }
        ProviderSource::Live { config_path } => {
            let config = takka_core::Config::load_from_path(
                config_path.to_str().context("config path is not UTF-8")?,
            )
            .with_context(|| format!("loading config {}", config_path.display()))?;
            let pc = config
                .to_provider_config()
                .context("no provider configured in that config")?;
            let model = model_override
                .map(str::to_string)
                .unwrap_or_else(|| pc.default_model.clone());
            Ok((Arc::new(takka_core::OpenAIProvider::new(pc)), model))
        }
    }
}

/// Where the child streams events while it runs, next to its outcome file.
/// The outcome file is only written when the run ends; this log survives a
/// kill, so the runner can still report what a timed-out run did.
pub fn events_log_path(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".events");
    PathBuf::from(s)
}

/// Read a streamed event log, skipping a line cut off by a kill.
pub fn read_events_log(path: &Path) -> Vec<Event> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Run the task prompt against `provider` in the current directory. When
/// `events_log` is set, every event is also appended there as one JSON line.
pub fn run_in_cwd(
    spec: &TaskSpec,
    provider: Arc<dyn LLMProvider>,
    model: &str,
    disabled: &[Feature],
    events_log: Option<&Path>,
) -> ChildOutcome {
    let tools = ToolRegistry::new();
    for t in builtin_tools_with_deps(ToolDeps::new()) {
        tools.register(t);
    }

    // Hermetic prompt: base prompt only (no project instructions, skills,
    // or persistent memory from the developer's machine).
    let system_prompt = takka_core::assemble_system_prompt(None, None, None, None);

    let mut orch = Orchestrator::new(provider, tools);
    orch.set_permission_mode(PermissionMode::Yolo);
    orch.set_model(model);
    orch.set_system_prompt(system_prompt);
    orch.set_max_iterations(spec.max_iterations);
    orch.set_max_cost_usd(spec.max_cost_usd);
    for feature in disabled {
        match feature {
            Feature::LoopNudge => orch.set_semantic_loop_nudge(false),
            Feature::AutoRetry => orch.set_auto_retry(false),
            Feature::BudgetShaping => orch.set_tool_budget_shaping(false),
            // `0` would mean "collapse everything" in the cadenced pass, so
            // keep-all is a very large window instead.
            Feature::ResultClearing => orch.set_keep_recent_tool_results(usize::MAX / 2),
        }
    }

    let events: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let log = events_log.and_then(|p| std::fs::File::create(p).ok());
    orch.on_event(move |e| {
        if let Some(mut f) = log.as_ref() {
            use std::io::Write;
            if let Ok(mut line) = serde_json::to_vec(&e) {
                line.push(b'\n');
                let _ = f.write_all(&line);
            }
        }
        if let Ok(mut v) = sink.lock() {
            v.push(e);
        }
    });

    let started = std::time::Instant::now();
    let result = orch.run(&spec.prompt);
    let wall_ms = started.elapsed().as_millis() as u64;
    let events = events.lock().map(|v| v.clone()).unwrap_or_default();
    let (answer, error) = match result {
        Ok(a) => (Some(a), None),
        Err(e) => (None, Some(e.to_string())),
    };
    ChildOutcome {
        answer,
        error,
        events,
        wall_ms,
        model: model.to_string(),
    }
}

/// Entry point of the `child` subcommand.
pub fn run_child(
    spec_path: &Path,
    source: &ProviderSource,
    model_override: Option<&str>,
    default_max_cost_usd: Option<f64>,
    disabled: &[Feature],
    out: &Path,
) -> Result<()> {
    let mut spec: TaskSpec = serde_json::from_str(&std::fs::read_to_string(spec_path)?)?;
    if spec.max_cost_usd.is_none() {
        spec.max_cost_usd = default_max_cost_usd;
    }
    let model_override = model_override.or(spec.model.as_deref());
    // Real providers drive reqwest through `futures::executor::block_on`,
    // which needs a Tokio reactor in context (the CLI gets it from
    // `#[tokio::main]`). A multi-thread runtime keeps the IO driver running
    // on its own workers while this thread blocks.
    let runtime = tokio::runtime::Runtime::new().context("starting tokio runtime")?;
    let _entered = runtime.enter();
    let (provider, model) = build_provider(source, model_override)?;
    let outcome = run_in_cwd(
        &spec,
        provider,
        &model,
        disabled,
        Some(&events_log_path(out)),
    );
    std::fs::write(out, serde_json::to_vec(&outcome)?)?;
    Ok(())
}
