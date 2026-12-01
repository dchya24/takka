//! Probe: how often does a long tool-heavy run break the request prefix
//! (what a provider's prompt cache keys on)? Drives a real `Orchestrator`
//! through 45 tool calls and, per model call, reports how many leading
//! messages are identical to the previous request.

use std::sync::Arc;
use takka_core::{safety::PermissionMode, LLMProvider, Orchestrator, ToolRegistry};

mod support;
use support::CapturingScriptedProvider;

struct ProbeTool;
impl takka_core::tool::Tool for ProbeTool {
    fn name(&self) -> &str {
        "probe"
    }
    fn description(&self) -> &str {
        "returns a distinct payload"
    }
    fn schema(&self) -> takka_core::tool::ToolSchema {
        takka_core::tool::ToolSchema::new("probe".to_string(), "probe")
    }
    fn execute(&self, args: serde_json::Value) -> takka_core::tool::ToolResult<serde_json::Value> {
        let n = args["n"].as_u64().unwrap_or(0);
        Ok(serde_json::json!({ "n": n, "payload": format!("result-{n} ").repeat(40) }))
    }
    fn metadata(&self) -> takka_core::tool::ToolMetadata {
        takka_core::tool::ToolMetadata::read_only()
    }
}

/// Per request: (messages, leading messages shared with the previous request).
fn run_probe(cadence: usize, calls: usize) -> Vec<(usize, usize)> {
    let mut script: Vec<_> = (1..=calls)
        .map(|i| {
            support::tool_call_response(&format!("c{i}"), "probe", &serde_json::json!({ "n": i }))
        })
        .collect();
    script.push(support::text_response("done"));
    let provider = Arc::new(CapturingScriptedProvider::new(script));
    let dynp: Arc<dyn LLMProvider> = provider.clone();
    let tools = ToolRegistry::new();
    tools.register(Box::new(ProbeTool));
    let mut orch = Orchestrator::new(dynp, tools);
    orch.set_permission_mode(PermissionMode::Yolo);
    orch.set_max_iterations(500);
    orch.set_tool_budget_shaping(false);
    orch.set_compaction_cadence(cadence);
    orch.run("probe many times").expect("run completes");

    let reqs = provider.requests.lock().unwrap();
    let ser = |r: &takka_core::providers::ChatRequest| -> Vec<String> {
        r.messages
            .iter()
            .map(|m| serde_json::to_string(m).unwrap())
            .collect()
    };
    let mut out = Vec::new();
    let mut prev: Vec<String> = Vec::new();
    for r in reqs.iter() {
        let cur = ser(r);
        let shared = cur
            .iter()
            .zip(prev.iter())
            .take_while(|(a, b)| a == b)
            .count();
        out.push((cur.len(), shared));
        prev = cur;
    }
    out
}

fn report(label: &str, rows: &[(usize, usize)]) -> Vec<usize> {
    // A call "breaks" the cache when it does not keep the previous request
    // as a strict prefix (shared < previous request's length).
    let mut broken = Vec::new();
    let mut prev_len = 0;
    for (i, (len, shared)) in rows.iter().enumerate() {
        if i > 0 && *shared < prev_len {
            broken.push(i + 1);
            println!(
                "{label}: call {:>2} rewrote the prefix (kept {shared} of previous {prev_len} messages)",
                i + 1
            );
        }
        prev_len = *len;
    }
    println!(
        "{label}: {} of {} calls broke the prefix: {broken:?}",
        broken.len(),
        rows.len()
    );
    broken
}

#[test]
fn probe_prefix_stability_with_and_without_cadenced_collapse() {
    let with_cadence = report("cadence=10", &run_probe(10, 45));
    let without = report("cadence=0 ", &run_probe(0, 45));
    // Block clearing alone: the prefix is rewritten only when a new block of
    // 10 results is cleared (the 31st and 41st calls), never in between.
    assert_eq!(without, vec![31, 41]);
    // The cadenced collapse (P-06) rewrites memory one call *before* each of
    // those boundaries, so every boundary costs two cache misses, not one.
    assert_eq!(with_cadence, vec![30, 31, 40, 41]);
}
