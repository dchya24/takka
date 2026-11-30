//! Tool-call execution paths.
//!
//! Two flavors live here:
//! - [`Orchestrator::handle_tool_calls`] — synchronous. Used by
//!   [`Orchestrator::run`].
//! - [`Orchestrator::handle_tool_calls_parallel`] — async. Used by
//!   [`Orchestrator::run_stream`].
//!
//! Both share the same shape: a sequential safety + confirmation
//! pre-pass produces a slot list, then `ToolRegistry::plan_batches`
//! decides the schedule (consecutive parallel-safe calls run
//! concurrently via `ToolRegistry::execute_batch`; everything else runs
//! alone in original order).

use crate::events::Event;
use crate::memory::Message;
use crate::orchestrator::progress::DeltaThrottler;
use crate::sync;

use std::sync::Arc;

use super::{Orchestrator, OrchestratorState};
use crate::context::builder::{build_tool_call_responses, truncate_tool_result};
use crate::tool_registry::{BatchCall, BatchOutcome, ScheduleEntry};

/// Hasil eksekusi satu tool + metadata untuk `Event::ToolOutput`.
struct SlotOutcome {
    name: String,
    id: String,
    result: String, // sudah di-truncate
    duration_ms: u64,
    success: bool,
    truncated: bool,
}

/// Error-shape markers worth ONE automatic in-loop retry: timeouts and
/// flaky transport failures. Anything else (file not found, schema
/// validation, permission denied) is persistent — retrying it just
/// wastes a turn and teaches the model to repeat itself.
const TRANSIENT_ERROR_MARKERS: [&str; 15] = [
    "timed out",
    "timeout",
    "temporarily unavailable",
    "connection reset",
    "connection refused",
    // Windows wording for the same failures (WSAECONNREFUSED / WSAECONNRESET).
    "actively refused",
    "forcibly closed",
    "broken pipe",
    "rate limit",
    "too many requests",
    "bad gateway",
    "429",
    "502",
    "503",
    "504",
];

/// Error shapes that are persistent by construction — checked first so a
/// message that happens to contain both shapes never retries.
const PERSISTENT_ERROR_MARKERS: [&str; 6] = [
    "not found",
    "no such file",
    "permission denied",
    "schema",
    "invalid arguments",
    "denied",
];

/// Classify a truncated tool-result string. `Some(error message)` when the
/// call failed with a transient error worth one automatic retry; `None`
/// when it succeeded or failed persistently.
fn transient_tool_error(result: &str) -> Option<String> {
    let msg = result.strip_prefix("Tool error: ")?;
    // Markers are matched outside URLs: a port (`:5031`) or path
    // (`/timeout`) says nothing about why the call failed.
    let lower = strip_urls(&msg.to_lowercase());
    if PERSISTENT_ERROR_MARKERS.iter().any(|m| lower.contains(m)) {
        return None;
    }
    TRANSIENT_ERROR_MARKERS
        .iter()
        .any(|m| contains_marker(&lower, m))
        .then(|| msg.to_string())
}

/// Replace every `http://` / `https://` URL with a space. A URL ends at
/// whitespace, a quote or a closing parenthesis.
fn strip_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = ["http://", "https://"]
        .iter()
        .filter_map(|p| rest.find(p))
        .min()
    {
        out.push_str(&rest[..start]);
        out.push(' ');
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\''))
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// `marker` occurs in `haystack`; a purely numeric marker (an HTTP status)
/// must not be part of a longer number such as a port or an id.
fn contains_marker(haystack: &str, marker: &str) -> bool {
    if !marker.bytes().all(|b| b.is_ascii_digit()) {
        return haystack.contains(marker);
    }
    haystack.match_indices(marker).any(|(i, m)| {
        let before = haystack[..i].chars().next_back();
        let after = haystack[i + m.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

/// Budget live output per tool (chars).
const DELTA_BUDGET_CHARS: usize = 8_000;

impl Orchestrator {
    /// Extract the most relevant target string from tool args (for safety scoring).
    pub(super) fn extract_target(args: &serde_json::Value) -> Option<&str> {
        args.get("command")
            .or(args.get("path"))
            .or(args.get("file_path"))
            .and_then(|v| v.as_str())
    }

    /// Execute a tool, streaming progress deltas through `on_progress`.
    /// Returns the truncated result plus duration/success/truncated flags
    /// so callers can emit an enriched `Event::ToolOutput`. A transient
    /// error triggers ONE in-loop retry with the same args; both attempts
    /// land in a single annotated history entry.
    fn execute_tool_streaming(
        &self,
        name: &str,
        args: &serde_json::Value,
        on_progress: &dyn Fn(&str),
    ) -> SlotOutcome {
        let start = std::time::Instant::now();
        let raw = match self
            .tools
            .execute_streaming_by_name(name, args, on_progress)
        {
            Ok(result) => {
                serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string())
            }
            Err(e) => format!("Tool error: {}", e),
        };
        let (raw, retry_note) = self.apply_auto_retry(name, args, raw);
        let truncated = raw.len() > self.tool_result_max_chars;
        let mut result = truncate_tool_result(&raw, self.tool_result_max_chars);
        if let Some(note) = retry_note {
            result = format!("{}\n{}", note, result);
        }
        let success = !raw.starts_with("Tool error");
        SlotOutcome {
            name: name.to_string(),
            id: String::new(), // diisi pemanggil
            result,
            duration_ms: start.elapsed().as_millis() as u64,
            success,
            truncated,
        }
    }

    /// One automatic retry for a transient tool error (O-04/P-02):
    /// re-execute once with the same args and annotate the final entry
    /// with both attempts, so the model sees the failure history in one
    /// message instead of being invited to repeat the call itself.
    /// Persistent errors pass through untouched.
    fn apply_auto_retry(
        &self,
        name: &str,
        args: &serde_json::Value,
        raw: String,
    ) -> (String, Option<String>) {
        if !self.auto_retry {
            return (raw, None);
        }
        let Some(first_error) = transient_tool_error(&raw) else {
            return (raw, None);
        };
        tracing::info!(
            tool = %name,
            error = %first_error,
            "transient tool error; auto-retrying once"
        );
        let retry_raw = match self.tools.execute_streaming_by_name(name, args, &|_| {}) {
            Ok(result) => {
                serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string())
            }
            Err(e) => format!("Tool error: {}", e),
        };
        let note = if retry_raw.starts_with("Tool error") {
            format!(
                "[auto-retry] first attempt failed: {}; retry failed again: {}",
                first_error,
                retry_raw.strip_prefix("Tool error: ").unwrap_or(&retry_raw)
            )
        } else {
            format!(
                "[auto-retry] first attempt failed: {}; retry succeeded",
                first_error
            )
        };
        (retry_raw, Some(note))
    }

    /// Batch-outcome variant of [`Self::apply_auto_retry`] for parallel
    /// batch members: retry a transiently-failed call once and annotate.
    fn apply_auto_retry_batch(
        &self,
        args: &serde_json::Value,
        max_chars: usize,
        outcome: BatchOutcome,
    ) -> BatchOutcome {
        let Some(_first_error) = transient_tool_error(&outcome.output) else {
            return outcome;
        };
        let (raw, note) = self.apply_auto_retry(&outcome.name, args, outcome.output.clone());
        BatchOutcome {
            name: outcome.name,
            id: outcome.id,
            output: format!(
                "{}\n{}",
                note.unwrap_or_default(),
                truncate_tool_result(&raw, max_chars)
            ),
            duration_ms: outcome.duration_ms,
            success: !raw.starts_with("Tool error"),
            truncated: raw.len() > max_chars,
        }
    }

    /// Execute a tool with live `ToolDelta` emission (sync path).
    fn execute_tool_live(&self, id: &str, name: &str, args: &serde_json::Value) -> SlotOutcome {
        self.events.emit(Event::ToolStarted {
            tool_call_id: id.to_string(),
            tool_name: name.to_string(),
            arguments: args.clone(),
        });
        let throttler = DeltaThrottler::new(DELTA_BUDGET_CHARS);
        let oid = id.to_string();
        let oname = name.to_string();
        let mut outcome = self.execute_tool_streaming(name, args, &|delta| {
            if throttler.accept(delta) {
                self.events.emit(Event::ToolDelta {
                    tool_call_id: oid.clone(),
                    tool_name: oname.clone(),
                    delta: delta.to_string(),
                });
            }
        });
        outcome.id = id.to_string();
        outcome
    }

    pub(super) fn handle_tool_calls(&self, content: &str, tool_calls: &[(String, String, String)]) {
        let tool_call_responses = build_tool_call_responses(tool_calls);
        sync::lock(&self.memory).add_message(Message::assistant_with_tool_calls(
            content,
            tool_call_responses,
        ));
        // P1-2: the tool turn is observable — entry marks ExecutingTools;
        // confirmations below temporarily move to WaitingForUser.
        self.set_state(OrchestratorState::ExecutingTools);

        // Same Slot model as the async path: pre-pass for safety +
        // confirmation in the original tool-call order, then batched
        // execution planned by `ToolRegistry::plan_batches`.
        enum Slot {
            PreResolved {
                name: String,
                id: String,
                message: String,
            },
            Pending {
                name: String,
                id: String,
                args: serde_json::Value,
            },
        }

        let mut slots: Vec<Slot> = Vec::with_capacity(tool_calls.len());
        for (tc_id, tc_name, tc_args_str) in tool_calls {
            let args: serde_json::Value =
                serde_json::from_str(tc_args_str).unwrap_or(serde_json::json!({}));

            // Surface the call before safety so subscribers see denied
            // calls too (matches handle_tool_calls_parallel).
            self.events.emit(Event::ToolCall {
                tool_name: tc_name.clone(),
                arguments: args.clone(),
            });

            // P2-1: one policy pipeline for builtin, MCP, and external
            // tools — per-arg scoring + the tool's static risk floor.
            let policy = self
                .safety
                .evaluate_tool(&crate::safety::PolicyRequest::new(
                    tc_name.clone(),
                    args.clone(),
                    self.tools.metadata(tc_name).risk,
                ));
            let target = Self::extract_target(&args);

            if !policy.allowed {
                let reason = policy
                    .denial_reason
                    .unwrap_or_else(|| "Action denied by safety policy".to_string());
                self.events.emit(Event::System {
                    message: format!("Tool {} denied: {}", tc_name, reason),
                });
                self.events.emit(Event::ToolOutput {
                    tool_name: tc_name.clone(),
                    output: serde_json::Value::String(format!("Blocked: {}", reason)),
                    error: None,
                    tool_call_id: tc_id.clone(),
                    duration_ms: 0,
                    success: false,
                    truncated: false,
                });
                slots.push(Slot::PreResolved {
                    name: tc_name.clone(),
                    id: tc_id.clone(),
                    message: format!("Blocked: {}", reason),
                });
                continue;
            }

            if policy.confirmation_required {
                let mut request = self.safety.create_request_for(
                    tc_name,
                    &confirmation_description(tc_name, &args),
                    confirmation_target(tc_name, &args),
                );
                request.preview_diff = preview_diff_for_tool(tc_name, &args);
                self.set_state(OrchestratorState::WaitingForUser);
                self.events.emit(crate::events::Event::WaitingForUser);
                let confirmed = self.require_confirmation(request);
                self.set_state(OrchestratorState::ExecutingTools);
                if !confirmed {
                    self.events.emit(Event::System {
                        message: format!("Tool {} skipped: confirmation denied", tc_name),
                    });
                    self.events.emit(Event::ToolOutput {
                        tool_name: tc_name.clone(),
                        output: serde_json::Value::String(
                            "Skipped: Confirmation denied".to_string(),
                        ),
                        error: None,
                        tool_call_id: tc_id.clone(),
                        duration_ms: 0,
                        success: false,
                        truncated: false,
                    });
                    slots.push(Slot::PreResolved {
                        name: tc_name.clone(),
                        id: tc_id.clone(),
                        message: "Skipped: Confirmation denied".to_string(),
                    });
                    continue;
                }
                self.safety
                    .record_confirmation(tc_name, target, &policy.score, true);
            }

            slots.push(Slot::Pending {
                name: tc_name.clone(),
                id: tc_id.clone(),
                args,
            });
        }

        // Execution pass: the registry plans the batches — consecutive
        // parallel-safe Pending entries run concurrently via
        // `execute_batch`; everything else runs alone in original order.
        let entries: Vec<crate::tool_registry::ScheduleEntry> = slots
            .iter()
            .map(|slot| match slot {
                Slot::PreResolved { .. } => ScheduleEntry::PreResolved,
                Slot::Pending { name, .. } => ScheduleEntry::Execute(name.clone()),
            })
            .collect();
        let batches = self.tools.plan_batches(&entries);

        let mut results: Vec<Option<SlotOutcome>> = (0..slots.len()).map(|_| None).collect();

        for batch in batches {
            let members: Vec<usize> = batch
                .indices
                .iter()
                .copied()
                .filter(|&i| matches!(slots[i], Slot::Pending { .. }))
                .collect();

            if batch.parallel && members.len() > 1 {
                // Emit ToolStart for every tool in the batch on the main
                // thread (read-only tools don't stream, so no deltas
                // follow).
                for &i in &members {
                    if let Slot::Pending { name, id, args } = &slots[i] {
                        self.events.emit(Event::ToolStarted {
                            tool_call_id: id.clone(),
                            tool_name: name.clone(),
                            arguments: args.clone(),
                        });
                    }
                }

                let calls: Vec<BatchCall> = members
                    .iter()
                    .filter_map(|&i| match &slots[i] {
                        Slot::Pending { name, id, args } => Some(BatchCall {
                            name: name.clone(),
                            id: id.clone(),
                            args: args.clone(),
                        }),
                        _ => None,
                    })
                    .collect();
                let outcomes = self.tools.execute_batch(&calls, self.tool_result_max_chars);
                for (&i, outcome) in members.iter().zip(outcomes) {
                    // P-02: one in-loop retry for transient errors, with
                    // both attempts annotated into the single entry.
                    let outcome = match &slots[i] {
                        Slot::Pending { args, .. } => {
                            self.apply_auto_retry_batch(args, self.tool_result_max_chars, outcome)
                        }
                        _ => outcome,
                    };
                    results[i] = Some(SlotOutcome {
                        name: outcome.name,
                        id: outcome.id,
                        result: outcome.output,
                        duration_ms: outcome.duration_ms,
                        success: outcome.success,
                        truncated: outcome.truncated,
                    });
                }
            } else {
                for i in batch.indices {
                    match &slots[i] {
                        Slot::PreResolved { name, id, message } => {
                            results[i] = Some(SlotOutcome {
                                name: name.clone(),
                                id: id.clone(),
                                result: message.clone(),
                                duration_ms: 0,
                                success: false,
                                truncated: false,
                            });
                        }
                        Slot::Pending { name, id, args } => {
                            // Exclusive / singleton: run alone,
                            // sequentially, with live deltas
                            // (run_command/run_script stream).
                            results[i] = Some(self.execute_tool_live(id, name, args));
                        }
                    }
                }
            }
        }

        // Push results in original order. Emit ToolOutput events only
        // for Pending slots (PreResolved already emitted theirs above).
        {
            let mut mem = sync::lock(&self.memory);
            for (idx, entry) in results.into_iter().enumerate() {
                if let Some(outcome) = entry {
                    if matches!(slots[idx], Slot::Pending { .. }) {
                        self.events.emit(Event::ToolOutput {
                            tool_name: outcome.name.clone(),
                            output: serde_json::Value::String(outcome.result.clone()),
                            error: None,
                            tool_call_id: outcome.id.clone(),
                            duration_ms: outcome.duration_ms,
                            success: outcome.success,
                            truncated: outcome.truncated,
                        });
                    }
                    mem.add_message(Message::tool(outcome.name, outcome.id, outcome.result));
                }
            }
        }

        // P1-3: tool boundary — persist the turn before the next model
        // request goes out. (Outside the memory lock: checkpointing
        // re-locks memory.)
        self.checkpoint();
    }

    /// Async variant of [`Self::handle_tool_calls`] that batches
    /// consecutive read-only tools and runs them concurrently.
    ///
    /// Sequencing rules (matching the architecture doc):
    /// - Read-only tools (read_file, list_files, glob, grep, search_files)
    ///   in the same batch run in parallel via spawn_blocking.
    /// - State-changing tools run alone, sequentially.
    /// - Results are pushed to memory in the **original tool-call order**
    ///   regardless of which batch finished first.
    /// - Safety evaluation and user confirmation happen sequentially on the
    ///   main task before any execution starts (parallelism doesn't change
    ///   gating semantics).
    pub(super) async fn handle_tool_calls_parallel(
        &self,
        content: &str,
        tool_calls: &[(String, String, String)],
    ) {
        let tool_call_responses = build_tool_call_responses(tool_calls);
        sync::lock(&self.memory).add_message(Message::assistant_with_tool_calls(
            content,
            tool_call_responses,
        ));
        // P1-2: the tool turn is observable — entry marks ExecutingTools;
        // confirmations below temporarily move to WaitingForUser.
        self.set_state(OrchestratorState::ExecutingTools);

        // Outcome of the safety+confirmation pre-pass for a single call.
        enum Slot {
            /// Pre-resolved (denied, skipped). The string is the message we
            /// will record verbatim as the tool result.
            PreResolved {
                name: String,
                id: String,
                message: String,
            },
            /// Needs to be executed. Carries the parsed args; batching
            /// is decided by `ToolRegistry::plan_batches`.
            Pending {
                name: String,
                id: String,
                args: serde_json::Value,
            },
        }

        // Pre-pass: evaluate every call. Confirmation prompts run here, in
        // the original order, before anything is executed.
        let mut slots: Vec<Slot> = Vec::with_capacity(tool_calls.len());
        for (tc_id, tc_name, tc_args_str) in tool_calls {
            let args: serde_json::Value =
                serde_json::from_str(tc_args_str).unwrap_or(serde_json::json!({}));

            // Surface the call before safety evaluation so subscribers see
            // even denied calls.
            self.events.emit(Event::ToolCall {
                tool_name: tc_name.clone(),
                arguments: args.clone(),
            });

            // P2-1: one policy pipeline for builtin, MCP, and external
            // tools — per-arg scoring + the tool's static risk floor.
            let policy = self
                .safety
                .evaluate_tool(&crate::safety::PolicyRequest::new(
                    tc_name.clone(),
                    args.clone(),
                    self.tools.metadata(tc_name).risk,
                ));
            let target = Self::extract_target(&args);

            if !policy.allowed {
                let reason = policy
                    .denial_reason
                    .unwrap_or_else(|| "Action denied by safety policy".to_string());
                self.events.emit(Event::System {
                    message: format!("Tool {} denied: {}", tc_name, reason),
                });
                self.events.emit(Event::ToolOutput {
                    tool_name: tc_name.clone(),
                    output: serde_json::Value::String(format!("Blocked: {}", reason)),
                    error: None,
                    tool_call_id: tc_id.clone(),
                    duration_ms: 0,
                    success: false,
                    truncated: false,
                });
                slots.push(Slot::PreResolved {
                    name: tc_name.clone(),
                    id: tc_id.clone(),
                    message: format!("Blocked: {}", reason),
                });
                continue;
            }

            if policy.confirmation_required {
                let mut request = self.safety.create_request_for(
                    tc_name,
                    &confirmation_description(tc_name, &args),
                    confirmation_target(tc_name, &args),
                );
                request.preview_diff = preview_diff_for_tool(tc_name, &args);
                self.set_state(OrchestratorState::WaitingForUser);
                self.events.emit(crate::events::Event::WaitingForUser);
                let confirmed = self.require_confirmation(request);
                self.set_state(OrchestratorState::ExecutingTools);
                if !confirmed {
                    self.events.emit(Event::System {
                        message: format!("Tool {} skipped: confirmation denied", tc_name),
                    });
                    self.events.emit(Event::ToolOutput {
                        tool_name: tc_name.clone(),
                        output: serde_json::Value::String(
                            "Skipped: Confirmation denied".to_string(),
                        ),
                        error: None,
                        tool_call_id: tc_id.clone(),
                        duration_ms: 0,
                        success: false,
                        truncated: false,
                    });
                    slots.push(Slot::PreResolved {
                        name: tc_name.clone(),
                        id: tc_id.clone(),
                        message: "Skipped: Confirmation denied".to_string(),
                    });
                    continue;
                }
                self.safety
                    .record_confirmation(tc_name, target, &policy.score, true);
            }

            slots.push(Slot::Pending {
                name: tc_name.clone(),
                id: tc_id.clone(),
                args,
            });
        }

        // Execute slots in batches planned by the registry. Output is
        // collected position-aligned to `slots` so we can push to memory
        // in original order at the end.
        let entries: Vec<ScheduleEntry> = slots
            .iter()
            .map(|slot| match slot {
                Slot::PreResolved { .. } => ScheduleEntry::PreResolved,
                Slot::Pending { name, .. } => ScheduleEntry::Execute(name.clone()),
            })
            .collect();
        let batches = self.tools.plan_batches(&entries);

        let mut results: Vec<Option<SlotOutcome>> = (0..slots.len()).map(|_| None).collect();

        for batch in batches {
            let members: Vec<usize> = batch
                .indices
                .iter()
                .copied()
                .filter(|&i| matches!(slots[i], Slot::Pending { .. }))
                .collect();

            if batch.parallel && members.len() > 1 {
                // Parallel-safe batch: one spawn_blocking running the
                // registry's scoped-thread batch. These tools never
                // stream, so no delta forwarder is needed.
                for &i in &members {
                    if let Slot::Pending { name, id, args } = &slots[i] {
                        self.events.emit(Event::ToolStarted {
                            tool_call_id: id.clone(),
                            tool_name: name.clone(),
                            arguments: args.clone(),
                        });
                    }
                }
                let calls: Vec<BatchCall> = members
                    .iter()
                    .filter_map(|&i| match &slots[i] {
                        Slot::Pending { name, id, args } => Some(BatchCall {
                            name: name.clone(),
                            id: id.clone(),
                            args: args.clone(),
                        }),
                        _ => None,
                    })
                    .collect();
                let registry = self.tools.clone();
                let max_chars = self.tool_result_max_chars;
                let joined =
                    tokio::task::spawn_blocking(move || registry.execute_batch(&calls, max_chars))
                        .await;
                match joined {
                    Ok(outcomes) => {
                        for (&i, outcome) in members.iter().zip(outcomes) {
                            // P-02: one in-loop retry for transient errors.
                            let outcome = match &slots[i] {
                                Slot::Pending { args, .. } => {
                                    self.apply_auto_retry_batch(args, max_chars, outcome)
                                }
                                _ => outcome,
                            };
                            results[i] = Some(SlotOutcome {
                                name: outcome.name,
                                id: outcome.id,
                                result: outcome.output,
                                duration_ms: outcome.duration_ms,
                                success: outcome.success,
                                truncated: outcome.truncated,
                            });
                        }
                    }
                    Err(join_err) => {
                        // Whole batch task failed; synthetic error for
                        // every member.
                        for &i in &members {
                            if let Slot::Pending { name, id, .. } = &slots[i] {
                                results[i] = Some(SlotOutcome {
                                    name: name.clone(),
                                    id: id.clone(),
                                    result: format!("Tool error: task panicked: {}", join_err),
                                    duration_ms: 0,
                                    success: false,
                                    truncated: false,
                                });
                            }
                        }
                    }
                }
                continue;
            }

            // Singleton batch: PreResolved is written directly; a Pending
            // call runs alone with a delta forwarder so streaming tools
            // (run_command/run_script) emit live output.
            let i = batch.indices[0];
            if let Slot::PreResolved { name, id, message } = &slots[i] {
                results[i] = Some(SlotOutcome {
                    name: name.clone(),
                    id: id.clone(),
                    result: message.clone(),
                    duration_ms: 0,
                    success: false,
                    truncated: false,
                });
                continue;
            }

            if let Slot::Pending { name, id, args } = &slots[i] {
                let (tx, rx) = std::sync::mpsc::channel::<(String, String, String)>();
                let emitter = self.events.clone();
                let throttler = Arc::new(DeltaThrottler::new(DELTA_BUDGET_CHARS));
                let t2 = throttler.clone();
                let fwd = std::thread::Builder::new()
                    .name("agentic-delta-fwd".into())
                    .spawn(move || {
                        for (id, name, delta) in rx {
                            if t2.accept(&delta) {
                                emitter.emit(Event::ToolDelta {
                                    tool_call_id: id,
                                    tool_name: name,
                                    delta,
                                });
                            }
                        }
                    })
                    .expect("spawn delta forwarder");

                self.events.emit(Event::ToolStarted {
                    tool_call_id: id.clone(),
                    tool_name: name.clone(),
                    arguments: args.clone(),
                });

                let registry = self.tools.clone();
                let max_chars = self.tool_result_max_chars;
                let name = name.clone();
                let id = id.clone();
                let args = args.clone();
                let tx2 = tx.clone();
                let handle = tokio::task::spawn_blocking(move || {
                    let start = std::time::Instant::now();
                    let raw = match registry.execute_streaming_by_name(&name, &args, &|delta| {
                        let _ = tx2.send((id.clone(), name.clone(), delta.to_string()));
                    }) {
                        Ok(v) => serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()),
                        Err(e) => format!("Tool error: {}", e),
                    };
                    let duration_ms = start.elapsed().as_millis() as u64;
                    let truncated = raw.len() > max_chars;
                    let result = truncate_tool_result(&raw, max_chars);
                    (name, id, result, duration_ms, truncated)
                });

                match handle.await {
                    Ok((name, id, output, duration_ms, truncated)) => {
                        // P-02: one in-loop retry for transient errors,
                        // annotated into the single recorded entry.
                        let (output, truncated, success) = if transient_tool_error(&output)
                            .is_some()
                        {
                            let args = match &slots[i] {
                                Slot::Pending { args, .. } => args.clone(),
                                _ => serde_json::Value::Null,
                            };
                            let (raw, note) = self.apply_auto_retry(&name, &args, output);
                            let result = match note {
                                Some(note) => {
                                    format!("{}\n{}", note, truncate_tool_result(&raw, max_chars))
                                }
                                None => truncate_tool_result(&raw, max_chars),
                            };
                            (
                                result,
                                raw.len() > max_chars,
                                !raw.starts_with("Tool error"),
                            )
                        } else {
                            let success = !output.starts_with("Tool error");
                            (output, truncated, success)
                        };
                        results[i] = Some(SlotOutcome {
                            name,
                            id,
                            result: output,
                            duration_ms,
                            success,
                            truncated,
                        });
                    }
                    Err(join_err) => {
                        // Recover slot identity for the error message.
                        if let Slot::Pending { name, id, .. } = &slots[i] {
                            results[i] = Some(SlotOutcome {
                                name: name.clone(),
                                id: id.clone(),
                                result: format!("Tool error: task panicked: {}", join_err),
                                duration_ms: 0,
                                success: false,
                                truncated: false,
                            });
                        }
                    }
                }

                // Drop our Sender + drain the forwarder so every delta is
                // emitted BEFORE the final ToolOutput for this batch.
                drop(tx);
                fwd.join().expect("delta forwarder panicked");
            }
        }

        // Push results in the original order so the model sees a coherent
        // tool/assistant/tool/assistant interleaving. Also emit ToolOutput
        // events for any executed (Pending) slots; PreResolved slots
        // already emitted their outcome above.
        {
            let mut mem = sync::lock(&self.memory);
            for (idx, entry) in results.into_iter().enumerate() {
                if let Some(outcome) = entry {
                    // Only Pending slots produce real tool output; PreResolved
                    // already emitted theirs.
                    if matches!(slots[idx], Slot::Pending { .. }) {
                        self.events.emit(Event::ToolOutput {
                            tool_name: outcome.name.clone(),
                            output: serde_json::Value::String(outcome.result.clone()),
                            error: None,
                            tool_call_id: outcome.id.clone(),
                            duration_ms: outcome.duration_ms,
                            success: outcome.success,
                            truncated: outcome.truncated,
                        });
                    }
                    mem.add_message(Message::tool(outcome.name, outcome.id, outcome.result));
                }
            }
        }

        // P1-3: tool boundary — persist the turn before the next model
        // request goes out. (Outside the memory lock: checkpointing
        // re-locks memory.)
        self.checkpoint();
    }
}

// ---------------------------------------------------------------------------
// Diff preview
// ---------------------------------------------------------------------------

/// Compute a unified-diff preview of what a state-changing tool would do,
/// without executing it. Returns `None` for tools we don't know how to
/// preview, or when the source file is unreadable.
///
/// Supported tools:
/// - `write_file`: diff between current file content and `args.content`.
/// - `edit_file`: diff between current content and the result of applying
///   the requested string replacement (or `None` if old_string is missing
///   or doesn't match — the user will see the same error the tool would
///   return on execution).
/// - `apply_patch`: returns the patch text directly (it's already a
///   unified diff).
///
/// One-line, human-readable description of a tool call for the confirmation
/// prompt: `run_command(command="cat nope.txt")`.
///
/// The confirmation panel used to be fed `format!("{:?}", args)`, which showed
/// Rust's `Debug` output (`Object {"command": String("cat nope.txt")}`) — noisy
/// and hard to read when approving a risky action.
/// What the request is actually aimed at — the same convention the safety
/// engine scores (`command` > `path` > `file_path`), so the confirmation panel
/// can report a real risk level instead of "LOW" for everything.
fn confirmation_target<'a>(tool_name: &str, args: &'a serde_json::Value) -> Option<&'a str> {
    let _ = tool_name;
    args.get("command")
        .or_else(|| args.get("path"))
        .or_else(|| args.get("file_path"))
        .and_then(|value| value.as_str())
}

fn confirmation_description(tool_name: &str, args: &serde_json::Value) -> String {
    let mut preview = match args {
        serde_json::Value::Object(map) => {
            let pairs: Vec<String> = map
                .iter()
                .take(2)
                .map(|(key, value)| format!("{}={}", key, compact_value(value)))
                .collect();
            pairs.join(", ")
        }
        serde_json::Value::Null => String::new(),
        other => compact_value(other),
    };
    // Long but bounded: the confirmation panel wraps this for display, so the
    // operator can read the whole command before approving it.
    const MAX_DESCRIPTION: usize = 400;
    if preview.chars().count() > MAX_DESCRIPTION {
        let truncated: String = preview.chars().take(MAX_DESCRIPTION - 1).collect();
        preview = format!("{truncated}\u{2026}");
    }
    if preview.is_empty() {
        tool_name.to_string()
    } else {
        format!("{tool_name}({preview})")
    }
}

/// Compact rendering of a JSON value for prompts: strings are flattened to one
/// line and quoted, everything else renders as compact JSON.
fn compact_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => {
            let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
            if flat.is_empty() {
                "\"\"".to_string()
            } else {
                format!("\"{flat}\"")
            }
        }
        other => other.to_string(),
    }
}

pub(super) fn preview_diff_for_tool(tool_name: &str, args: &serde_json::Value) -> Option<String> {
    let obj = args.as_object()?;
    match tool_name {
        "write_file" => {
            let path = obj.get("path")?.as_str()?;
            let new_content = obj.get("content")?.as_str()?;
            let before = std::fs::read_to_string(path).unwrap_or_default();
            let diff = crate::diff_util::unified_diff(path, &before, new_content, 3);
            if diff.is_empty() {
                None
            } else {
                Some(diff)
            }
        }
        "edit_file" => {
            let path = obj.get("file_path")?.as_str()?;
            let old_string = obj.get("old_string")?.as_str()?;
            let new_string = obj.get("new_string")?.as_str()?;
            let replace_all = obj
                .get("replace_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let before = std::fs::read_to_string(path).ok()?;
            // Mirror EditFileTool's matching: exact, then unique. We only
            // need a usable preview, so fall back gracefully if the
            // string isn't found.
            if !before.contains(old_string) {
                return None;
            }
            let after = if replace_all {
                before.replace(old_string, new_string)
            } else {
                // First-occurrence replace.
                before.replacen(old_string, new_string, 1)
            };
            if after == before {
                return None;
            }
            let diff = crate::diff_util::unified_diff(path, &before, &after, 3);
            if diff.is_empty() {
                None
            } else {
                Some(diff)
            }
        }
        "apply_patch" => obj
            .get("patch")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod preview_diff_tests {
    use super::{confirmation_description, preview_diff_for_tool};
    use std::io::Write;

    fn temp_file(name: &str, content: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("agentic-preview-{}-{}", pid, nanos));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    #[test]
    fn returns_none_for_unknown_tool() {
        let args = serde_json::json!({"path": "x.txt", "content": "hello"});
        assert!(preview_diff_for_tool("read_file", &args).is_none());
        assert!(preview_diff_for_tool("run_command", &args).is_none());
    }

    #[test]
    fn write_file_diffs_against_existing_file() {
        let p = temp_file("a.txt", "hello\nworld\n");
        let args = serde_json::json!({
            "path": p.to_string_lossy(),
            "content": "hello\nrust\n",
        });
        let diff = preview_diff_for_tool("write_file", &args).expect("diff");
        assert!(diff.contains("-world"));
        assert!(diff.contains("+rust"));
    }

    #[test]
    fn write_file_returns_none_when_content_unchanged() {
        let p = temp_file("same.txt", "unchanged\n");
        let args = serde_json::json!({
            "path": p.to_string_lossy(),
            "content": "unchanged\n",
        });
        assert!(preview_diff_for_tool("write_file", &args).is_none());
    }

    #[test]
    fn write_file_treats_missing_path_as_creation() {
        // Non-existent path: the diff should look like a creation
        // (all `+` lines, no `-`). diff_util keeps it concise.
        let args = serde_json::json!({
            "path": "/tmp/agentic-preview-doesnotexist.txt",
            "content": "new\nfile\n",
        });
        let diff = preview_diff_for_tool("write_file", &args).expect("diff");
        assert!(diff.contains("+new"));
        assert!(diff.contains("+file"));
    }

    #[test]
    fn edit_file_returns_none_when_old_string_missing() {
        let p = temp_file("miss.txt", "alpha\nbeta\n");
        let args = serde_json::json!({
            "file_path": p.to_string_lossy(),
            "old_string": "NOT_PRESENT",
            "new_string": "x",
        });
        assert!(preview_diff_for_tool("edit_file", &args).is_none());
    }

    #[test]
    fn edit_file_diffs_first_occurrence() {
        let p = temp_file("edit.txt", "alpha\nbeta\nalpha\n");
        let args = serde_json::json!({
            "file_path": p.to_string_lossy(),
            "old_string": "alpha",
            "new_string": "ALPHA",
        });
        let diff = preview_diff_for_tool("edit_file", &args).expect("diff");
        assert!(diff.contains("-alpha"));
        assert!(diff.contains("+ALPHA"));
        // Replace_all not set — the second alpha must remain in diff context.
        assert!(diff.contains(" alpha") || diff.matches('a').count() >= 2);
    }

    #[test]
    fn edit_file_replace_all_changes_every_occurrence() {
        let p = temp_file("edit-all.txt", "x\nx\nx\n");
        let args = serde_json::json!({
            "file_path": p.to_string_lossy(),
            "old_string": "x",
            "new_string": "y",
            "replace_all": true,
        });
        let diff = preview_diff_for_tool("edit_file", &args).expect("diff");
        // Three occurrences should produce three `+y` and three `-x`.
        assert_eq!(diff.matches("+y").count(), 3);
        assert_eq!(diff.matches("-x").count(), 3);
    }

    #[test]
    fn apply_patch_returns_patch_text_directly() {
        let patch = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n";
        let args = serde_json::json!({"patch": patch});
        let preview =
            preview_diff_for_tool("apply_patch", &args).expect("apply_patch should pass through");
        assert_eq!(preview, patch);
    }

    #[test]
    fn apply_patch_returns_none_for_empty() {
        let args = serde_json::json!({"patch": "   "});
        assert!(preview_diff_for_tool("apply_patch", &args).is_none());
    }
    #[test]
    fn confirmation_description_is_human_readable() {
        let args = serde_json::json!({"command": "cat nope.txt"});
        assert_eq!(
            confirmation_description("run_command", &args),
            "run_command(command=\"cat nope.txt\")"
        );
    }

    #[test]
    fn confirmation_description_shows_at_most_two_arguments() {
        let args = serde_json::json!({"path": "a.rs", "content": "x", "mode": "w"});
        let described = confirmation_description("write_file", &args);
        assert!(described.starts_with("write_file("), "{described}");
        assert_eq!(described.matches('=').count(), 2, "{described}");
    }

    #[test]
    fn confirmation_description_flattens_and_truncates() {
        let long = "a\n".repeat(200);
        let described =
            confirmation_description("run_command", &serde_json::json!({"command": long}));
        assert!(!described.contains('\n'), "must stay one line");
        assert!(described.ends_with("\u{2026})"), "{described}");
    }

    #[test]
    fn confirmation_description_handles_null_arguments() {
        assert_eq!(
            confirmation_description("status", &serde_json::Value::Null),
            "status"
        );
    }
}

#[cfg(test)]
mod transient_classification_tests {
    use super::transient_tool_error;
    use crate::tool::Tool;
    use crate::tools::FetchTool;

    #[test]
    fn real_fetch_connection_failure_is_transient() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let err = FetchTool::new()
            .execute(serde_json::json!({"url": format!("http://127.0.0.1:{port}/")}))
            .expect_err("nothing listens on that port");
        // Same shape the registry hands the orchestrator.
        let raw = format!("Tool error: {err}");
        assert!(
            transient_tool_error(&raw).is_some(),
            "a refused connection must qualify for the one automatic retry; got: {raw}"
        );
    }

    #[test]
    fn windows_connection_failures_are_transient() {
        for msg in [
            "Tool error: Fetch failed: tcp connect error: No connection could be made because the target machine actively refused it. (os error 10061)",
            "Tool error: Fetch failed: An existing connection was forcibly closed by the remote host. (os error 10054)",
        ] {
            assert!(transient_tool_error(msg).is_some(), "{msg}");
        }
    }

    #[test]
    fn markers_inside_the_url_do_not_make_an_error_transient() {
        // A persistent HTTP error whose URL happens to contain a marker
        // (port 5031, a `/timeout` path) must not be retried.
        for msg in [
            "Tool error: Fetch failed: HTTP 403 Forbidden for http://127.0.0.1:5031/x",
            "Tool error: Fetch failed: HTTP 401 Unauthorized for https://api.example.com/v1/timeout",
            "Tool error: Fetch failed: HTTP 400 Bad Request for http://h:8503/rate-limit",
        ] {
            assert!(transient_tool_error(msg).is_none(), "{msg}");
        }
    }

    #[test]
    fn gateway_and_throttle_statuses_are_transient() {
        for msg in [
            "Tool error: Fetch failed: HTTP 502 Bad Gateway for http://h/x",
            "Tool error: Fetch failed: HTTP 504 Gateway Timeout for http://h/x",
            "Tool error: Fetch failed: HTTP 429 Too Many Requests for http://h/x",
        ] {
            assert!(transient_tool_error(msg).is_some(), "{msg}");
        }
        // A port or id containing the digits is not a status.
        assert!(transient_tool_error("Tool error: bad value 15024 in config").is_none());
        assert!(transient_tool_error("Tool error: Fetch failed: HTTP 404 Not Found").is_none());
    }

    #[test]
    fn real_503_and_url_wrapped_transport_errors_stay_transient() {
        for msg in [
            "Tool error: Fetch failed: HTTP 503 Service Unavailable for http://127.0.0.1:5031/x",
            "Tool error: Fetch failed: error sending request for url (http://127.0.0.1:9/chat/completions): tcp connect error: Connection refused (os error 111)",
            "Tool error: command exited: operation timed out",
        ] {
            assert!(transient_tool_error(msg).is_some(), "{msg}");
        }
    }

    #[test]
    fn fetch_http_errors_stay_persistent() {
        // Unchanged behaviour: a 404 or a rejected scheme is not worth a retry.
        assert!(
            transient_tool_error("Tool error: Fetch failed: HTTP 404 Not Found for http://x/")
                .is_none()
        );
        assert!(
            transient_tool_error("Tool error: URL scheme not allowed (http/https only)").is_none()
        );
    }
}
