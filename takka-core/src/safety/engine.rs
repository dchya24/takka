//! Safety engine: scoring, sandboxing, rate-limiting, audit logging,
//! and the `evaluate` decision pipeline used by the orchestrator.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use tracing::{debug, info, warn};

use crate::sync;

use super::audit::{AuditDecision, AuditEntry, RateLimitState};
use super::config::SafetyConfig;
use super::risk::{
    is_state_changing_action, ConfirmationRequest, PermissionMode, RiskLevel, RiskScore,
};

// ---------------------------------------------------------------------------
// Safety Engine
// ---------------------------------------------------------------------------

/// Main safety engine. Thread-safe via interior mutability.
pub struct Safety {
    config: SafetyConfig,
    rate_limit_states: Mutex<HashMap<String, RateLimitState>>,
    audit_log: Mutex<Vec<AuditEntry>>,
    /// Active permission mode. Defaults to `Default` (ask).
    mode: Mutex<PermissionMode>,
    /// Commands allowed at runtime (the client's "always allow" answers).
    /// Checked alongside `config.auto_approve_commands`; never persisted.
    dynamic_allow: Mutex<Vec<String>>,
}

// ---------------------------------------------------------------------------
// Policy pipeline types (P2-1)
// ---------------------------------------------------------------------------

/// Input to the unified policy pipeline ([`Safety::evaluate_tool`]).
#[derive(Debug, Clone)]
pub struct PolicyRequest {
    /// Tool name (e.g. `run_command`, an MCP tool id).
    pub tool: String,
    /// Requested arguments (JSON as produced by the model).
    pub args: serde_json::Value,
    /// Static tool-level risk floor (0-100) from `ToolMetadata::risk`.
    /// `0` for unknown tools — never assume safety.
    pub risk_floor: u8,
}

impl PolicyRequest {
    pub fn new(tool: impl Into<String>, args: serde_json::Value, risk_floor: u8) -> Self {
        Self {
            tool: tool.into(),
            args,
            risk_floor,
        }
    }

    /// Extract the audit/sandbox target from the arguments — the same
    /// convention the orchestrator uses (`command` > `path` >
    /// `file_path`, first string wins).
    pub fn target(&self) -> Option<&str> {
        self.args
            .get("command")
            .or_else(|| self.args.get("path"))
            .or_else(|| self.args.get("file_path"))
            .and_then(|v| v.as_str())
    }
}

/// Output of the unified policy pipeline.
#[derive(Debug, Clone)]
pub struct PolicyDecision {
    /// Whether the call may proceed at all.
    pub allowed: bool,
    /// Why the call was denied (set iff `!allowed`).
    pub denial_reason: Option<String>,
    /// Whether a user confirmation is required before execution.
    pub confirmation_required: bool,
    /// Effective risk: max(per-argument score, tool risk floor).
    pub score: RiskScore,
    /// Post-decision notes (floor adjustments, sanitization hints) for
    /// audit trails and UIs.
    pub notes: Vec<String>,
}

impl Default for Safety {
    fn default() -> Self {
        Self::new()
    }
}

impl Safety {
    // -----------------------------------------------------------------------
    // Constructors
    // -----------------------------------------------------------------------

    pub fn new() -> Self {
        Self {
            config: SafetyConfig::default(),
            rate_limit_states: Mutex::new(HashMap::new()),
            audit_log: Mutex::new(Vec::new()),
            mode: Mutex::new(PermissionMode::default()),
            dynamic_allow: Mutex::new(Vec::new()),
        }
    }

    pub fn with_config(config: SafetyConfig) -> Self {
        Self {
            config,
            rate_limit_states: Mutex::new(HashMap::new()),
            audit_log: Mutex::new(Vec::new()),
            mode: Mutex::new(PermissionMode::default()),
            dynamic_allow: Mutex::new(Vec::new()),
        }
    }

    pub fn with_blocked_commands(mut self, commands: Vec<String>) -> Self {
        self.config.blocked_commands = commands;
        self
    }

    pub fn with_allowed_commands(mut self, commands: Vec<String>) -> Self {
        self.config.allowed_commands = commands;
        self
    }

    /// Replace the list of commands that run without a confirmation prompt
    /// (see [`super::config::SafetyConfig::auto_approve_commands`]).
    pub fn set_auto_approve_commands(&mut self, commands: Vec<String>) {
        self.config.auto_approve_commands = commands;
    }

    /// Add prefixes to the list of commands that run without a prompt,
    /// keeping what is already there (duplicates ignored).
    pub fn extend_auto_approve_commands(&mut self, commands: Vec<String>) {
        for command in commands {
            let command = command.trim().to_string();
            if !command.is_empty()
                && !self
                    .config
                    .auto_approve_commands
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&command))
            {
                self.config.auto_approve_commands.push(command);
            }
        }
    }

    /// Allow `command` (and anything prefixing beyond it) to run without a
    /// confirmation prompt for the rest of this Safety's lifetime — the
    /// engine-side effect of a client's "always allow" answer. Kept in a
    /// separate in-memory list (`&self`: the answer arrives mid-turn),
    /// deduplicated; the strict matching rules of
    /// [`SafetyConfig::auto_approve_commands`] still apply, so chained or
    /// destructive commands keep prompting.
    pub fn allow_command(&self, command: &str) {
        let command = command.trim();
        if command.is_empty() {
            return;
        }
        let mut dynamic = self.dynamic_allow.lock().expect("dynamic allow lock");
        if !dynamic
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(command))
        {
            dynamic.push(command.to_string());
        }
    }

    pub fn with_auto_approve_commands(mut self, commands: Vec<String>) -> Self {
        self.config.auto_approve_commands = commands;
        self
    }

    pub fn with_sandbox_paths(mut self, paths: Vec<String>) -> Self {
        self.config.sandbox_paths = paths;
        self
    }

    pub fn set_require_confirmation(&mut self, require: bool) {
        self.config.require_confirmation = require;
    }

    /// Risk score at or below which an action runs without a prompt.
    pub fn set_auto_approve_threshold(&mut self, threshold: f64) {
        self.config.auto_approve_threshold = threshold;
    }

    /// Add hard-blocked command patterns, keeping the built-in ones
    /// (case-insensitive duplicates ignored).
    pub fn extend_blocked_commands(&mut self, commands: Vec<String>) {
        for command in commands {
            let command = command.trim().to_string();
            if !command.is_empty()
                && !self
                    .config
                    .blocked_commands
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&command))
            {
                self.config.blocked_commands.push(command);
            }
        }
    }

    /// Switch the active permission mode at runtime.
    pub fn set_mode(&self, mode: PermissionMode) {
        *sync::lock(&self.mode) = mode;
    }

    /// Get the active permission mode.
    pub fn mode(&self) -> PermissionMode {
        *sync::lock(&self.mode)
    }

    // -----------------------------------------------------------------------
    // Core Risk Scoring
    // -----------------------------------------------------------------------

    /// Score a command/action and return a numeric risk assessment.
    pub fn score_command(&self, action: &str, target: Option<&str>) -> RiskScore {
        if !self.config.enabled {
            return RiskScore::low();
        }

        let target_str = target.unwrap_or("");
        let combined = format!("{} {}", action, target_str).to_lowercase();

        // 1) Hard blocklist check → automatic critical
        for blocked in &self.config.blocked_commands {
            if combined.contains(&blocked.to_lowercase()) {
                return RiskScore::new(1.0, RiskLevel::Critical);
            }
        }

        // 2) Allowed commands allowlist check (if configured)
        if !self.config.allowed_commands.is_empty() {
            let cmd_part = target_str.split_whitespace().next().unwrap_or(target_str);
            let is_allowed = self
                .config
                .allowed_commands
                .iter()
                .any(|a| cmd_part.eq_ignore_ascii_case(a.trim()));

            if !is_allowed && action == "run_command" {
                return RiskScore::new(0.7, RiskLevel::High);
            }
        }

        // 3) Pattern-based scoring — take the highest match
        let mut best_score = 0.0_f64;

        // We need &mut for lazy regex compilation, so we clone patterns
        // to avoid borrowing issues. The patterns are compiled once.
        let mut patterns = self.config.risk_patterns.clone();
        for pattern in &mut patterns {
            if pattern.matches(&combined) && pattern.score > best_score {
                best_score = pattern.score;
            }
        }

        // Also score based on action type
        let action_base = match action {
            "run_command" => 0.0, // scored by patterns above
            "write_file" | "edit_file" => 0.2,
            "delete_file" => 0.35,
            _ => 0.0,
        };

        if action_base > best_score {
            best_score = action_base;
        }

        // Classify using configurable thresholds
        let level = if best_score >= self.config.critical_threshold {
            RiskLevel::Critical
        } else if best_score >= self.config.high_threshold {
            RiskLevel::High
        } else if best_score >= self.config.medium_threshold {
            RiskLevel::Medium
        } else {
            RiskLevel::Low
        };

        RiskScore::new(best_score, level)
    }

    /// Would this command run without a confirmation prompt?
    ///
    /// True only when the command is (a) a single simple command — no shell
    /// chaining, pipelines, substitution or redirection, whose *extra* parts
    /// could be anything — and (b) matched by [`SafetyConfig::auto_approve_commands`]
    /// as a whole-word prefix, and (c) free of destructive flags.
    ///
    /// The flag guard matters because prefixes are coarse: `git branch --list`
    /// is read-only but `git branch -D` is not, and `find` is read-only but
    /// `find -delete` is not.
    pub fn is_auto_approved_command(&self, command: &str) -> bool {
        let Some(segments) = auto_approve_segments(command) else {
            return false;
        };
        segments
            .iter()
            .all(|segment| self.segment_is_auto_approved(segment))
    }

    /// One chained segment. `xargs <cmd>` is approved exactly when `<cmd>`
    /// (the command it runs) is, so `find . | xargs wc -l` passes while
    /// `grep foo | xargs rm` keeps prompting.
    fn segment_is_auto_approved(&self, segment: &str) -> bool {
        if has_blocking_flag(segment) {
            return false;
        }
        match xargs_inner_command(segment) {
            Some(Some(inner)) => self.segment_is_auto_approved(&inner),
            Some(None) => false,
            None => self.matches_auto_approve_prefix(segment),
        }
    }

    /// Does one (un-chained) command start with an auto-approve prefix?
    ///
    /// The "always allow" list (dynamic) is honored verbatim — it is an
    /// explicit human decision. The static config list additionally runs
    /// the per-binary content guard, because for some binaries the
    /// read/write split lives in the *argument content*, not the flags
    /// (`sed -n 's/x/y/w f'` writes, `python3 -c 'open(f,"w")'` writes,
    /// `psql -c 'DROP …'` writes).
    fn matches_auto_approve_prefix(&self, command: &str) -> bool {
        let normalized = command.trim().to_lowercase();
        if self
            .dynamic_allow
            .lock()
            .expect("dynamic allow lock")
            .iter()
            .any(|allowed| normalized.starts_with(&allowed.to_lowercase()))
        {
            return true;
        }
        self.config.auto_approve_commands.iter().any(|prefix| {
            let prefix = prefix.trim().to_lowercase();
            !prefix.is_empty()
                && (normalized == prefix || normalized.starts_with(&format!("{prefix} ")))
                && binary_content_guard(command)
        })
    }

    /// Stricter sibling of [`Self::is_auto_approved_command`]: the command only
    /// inspects state. Plan mode uses this so exploration is possible while
    /// `git add` / `git commit` (auto-approved elsewhere) stay denied.
    pub fn is_read_only_command(&self, command: &str) -> bool {
        if !self.is_auto_approved_command(command) {
            return false;
        }
        // Git subcommands that change the working tree or history. Everything
        // else on the auto-approve list is inspection by construction.
        const MUTATING_GIT_SUBCOMMANDS: [&str; 7] = [
            "add", "commit", "stash", "mv", "switch", "checkout", "restore",
        ];
        let Some(segments) = auto_approve_segments(command) else {
            return false;
        };
        segments.iter().all(|segment| {
            let mut parts = segment.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some(binary), Some(subcommand)) if binary.eq_ignore_ascii_case("git") => {
                    !MUTATING_GIT_SUBCOMMANDS.contains(&subcommand.to_lowercase().as_str())
                }
                _ => true,
            }
        })
    }

    /// Legacy compatibility: return RiskLevel for an action.
    pub fn check_risk(&self, action: &str, target: Option<&str>) -> RiskLevel {
        self.score_command(action, target).level
    }

    // -----------------------------------------------------------------------
    // Path Sandboxing
    // -----------------------------------------------------------------------

    /// Check if a file path is within allowed sandbox boundaries.
    /// Returns `true` if the path is allowed (or if no sandbox is configured).
    pub fn is_path_allowed(&self, path: &str) -> bool {
        if self.config.sandbox_paths.is_empty() {
            return true; // no sandbox configured → everything allowed
        }

        let resolved = Path::new(path);

        // Block traversal attempts
        if path.contains("..") {
            debug!(path = path, "Path traversal attempt blocked");
            return false;
        }

        self.config
            .sandbox_paths
            .iter()
            .any(|sandbox| resolved.starts_with(sandbox))
    }

    /// Check if a URL's host is permitted by the domain allowlist.
    ///
    /// Empty allowlist = everything allowed (matches `sandbox_paths`
    /// semantics). Non-empty allowlist = only listed domains and their
    /// subdomains are reachable.
    ///
    /// Matching rules:
    ///   - Case-insensitive on the host.
    ///   - Exact match: `"github.com"` permits `github.com`.
    ///   - Subdomain match: `"github.com"` permits `api.github.com`
    ///     (dot-boundary). It does NOT permit `evilgithub.com`.
    ///   - Leading `.` on an allowlist entry is tolerated (`".github.com"`).
    ///   - URLs that don't parse as `<scheme>://<host>...` are rejected
    ///     when an allowlist is active.
    ///   - When `block_ip_urls = true`, hosts that look like an IPv4
    ///     octet sequence or a bracketed IPv6 literal are rejected
    ///     regardless of the allowlist.
    pub fn is_url_allowed(&self, url: &str) -> bool {
        if self.config.allowed_domains.is_empty() && !self.config.block_ip_urls {
            return true;
        }
        let host = match parse_host(url) {
            Some(h) => h.to_lowercase(),
            None => {
                debug!(url = url, "URL rejected: unparseable host");
                return false;
            }
        };

        if self.config.block_ip_urls && is_ip_literal(&host) {
            debug!(url = url, host = %host, "URL rejected: IP literal blocked");
            return false;
        }

        if self.config.allowed_domains.is_empty() {
            // block_ip_urls was set but no allowlist; the IP check above
            // is the only filter. Anything else passes.
            return true;
        }

        let allowed = self.config.allowed_domains.iter().any(|entry| {
            let entry = entry.trim_start_matches('.').to_lowercase();
            if entry.is_empty() {
                return false;
            }
            host == entry || host.ends_with(&format!(".{}", entry))
        });

        if !allowed {
            debug!(
                url = url,
                host = %host,
                "URL rejected: host not in allowed_domains"
            );
        }
        allowed
    }

    /// Return a RiskScore for a file operation, incorporating sandbox check.
    pub fn score_file_operation(&self, path: &str, operation: &str) -> RiskScore {
        if !self.is_path_allowed(path) {
            return RiskScore::new(0.9, RiskLevel::Critical);
        }

        let mut score = self.score_command(operation, Some(path));

        // Extra risk for sensitive system paths
        let sensitive = [
            "/etc/",
            "/usr/",
            "/boot/",
            "/sys/",
            "/proc/",
            "/dev/",
            "C:\\Windows\\",
            "C:\\Program Files\\",
        ];
        for prefix in &sensitive {
            if path.starts_with(prefix) {
                score.value = (score.value + 0.3).min(1.0);
                score.level = RiskLevel::from_score(score.value);
                break;
            }
        }

        score
    }

    // -----------------------------------------------------------------------
    // Rate Limiting
    // -----------------------------------------------------------------------

    /// Check rate limit for a tool. Returns `true` if the call is allowed.
    pub fn check_rate_limit(&self, tool_name: &str) -> bool {
        let limit = match self.config.rate_limits.get(tool_name) {
            Some(l) => l,
            None => return true, // no limit configured → allowed
        };

        let mut states = sync::lock(&self.rate_limit_states);
        let state = states
            .entry(tool_name.to_string())
            .or_insert_with(RateLimitState::new);

        state.check_and_record(limit)
    }

    // -----------------------------------------------------------------------
    // Confirmation & Decision
    // -----------------------------------------------------------------------

    /// Should the user be prompted for confirmation?
    pub fn needs_confirmation(&self, action: &str, target: Option<&str>) -> bool {
        let mode = *sync::lock(&self.mode);
        match mode {
            // Yolo never asks.
            PermissionMode::Yolo => false,
            // Plan denies state-changing actions outright (no confirmation).
            PermissionMode::Plan if is_state_changing_action(action) => false,
            _ => {
                if !self.config.enabled || !self.config.require_confirmation {
                    return false;
                }
                let score = self.score_command(action, target);
                score.value > self.config.auto_approve_threshold
            }
        }
    }

    // -----------------------------------------------------------------------
    // Unified tool-request policy pipeline (P2-1)
    // -----------------------------------------------------------------------

    /// Evaluate a tool request through the ONE policy pipeline used for
    /// builtin, MCP, and external tools alike.
    ///
    /// Combines the safety engine's per-argument scoring (blocklist,
    /// sandbox, rate limit, plan mode — see [`Self::evaluate`]) with the
    /// tool's static capability metadata: the tool-level risk floor
    /// (`ToolMetadata::risk`, 0-100) raises the *effective* risk used
    /// for the confirmation gate, so a low-argument call to an
    /// inherently risky tool class still surfaces for review.
    ///
    /// Denial and sandbox decisions always come from the per-argument
    /// evaluation — a capability floor never *grants* permission.
    pub fn evaluate_tool(&self, request: &PolicyRequest) -> PolicyDecision {
        let decision = self.evaluate(&request.tool, request.target());

        let floor = f64::from(request.risk_floor) / 100.0;
        let mut notes: Vec<String> = Vec::new();

        if !decision.allowed {
            return PolicyDecision {
                allowed: false,
                denial_reason: Some(if decision.reason.is_empty() {
                    "Action denied by safety policy".to_string()
                } else {
                    decision.reason.clone()
                }),
                confirmation_required: false,
                score: decision.score,
                notes,
            };
        }

        // A read-only / local command from the auto-approve list is not what
        // the tool's blanket floor is meant to catch — `run_command` carries
        // risk 40 so *unknown* shell commands surface, but prompting for every
        // `git log` and `git add` trains the user to hit "yes" blindly.
        let auto_approved = request.tool == "run_command"
            && !decision.needs_confirmation
            && decision.score.value < self.config.medium_threshold
            && request
                .target()
                .map(|command| self.is_auto_approved_command(command))
                .unwrap_or(false);

        let effective = decision.score.value.max(floor);
        if floor > decision.score.value && !auto_approved {
            notes.push(format!(
                "tool risk floor {} raised effective risk {:.2} → {:.2}",
                request.risk_floor, decision.score.value, effective
            ));
        } else if auto_approved {
            notes.push("auto-approved: read-only/local command".to_string());
        }

        // The floor may only *raise* the confirmation bar in modes where
        // confirmations exist at all. Yolo auto-approves (except hard
        // blocks) and Plan decides by allow/deny — never prompt.
        let confirmation_required = match *sync::lock(&self.mode) {
            PermissionMode::Yolo | PermissionMode::Plan => decision.needs_confirmation,
            PermissionMode::Default => {
                if auto_approved {
                    // Per-argument scoring already cleared the thresholds; the
                    // floor must not force a prompt here.
                    false
                } else {
                    decision.needs_confirmation
                        || (self.config.require_confirmation
                            && effective > self.config.auto_approve_threshold)
                }
            }
        };

        PolicyDecision {
            allowed: true,
            denial_reason: None,
            confirmation_required,
            score: crate::safety::risk::RiskScore::new(
                effective,
                crate::safety::risk::RiskLevel::from_score(effective),
            ),
            notes,
        }
    }

    pub fn evaluate(&self, action: &str, target: Option<&str>) -> SafetyDecision {
        let mode = *sync::lock(&self.mode);

        // Plan mode: read-only `run_command`s (git log, grep, …) stay allowed —
        // exploring is what plan mode is for. Everything that mutates state is
        // denied below.
        if mode == PermissionMode::Plan
            && action == "run_command"
            && target
                .map(|command| self.is_read_only_command(command))
                .unwrap_or(false)
        {
            let score = self.score_command(action, target);
            if score.level == RiskLevel::Low {
                return SafetyDecision {
                    score,
                    allowed: true,
                    needs_confirmation: false,
                    reason: "plan mode: read-only command".into(),
                };
            }
        }

        // Plan mode: hard-deny any state-changing tool. Reads still allowed.
        if mode == PermissionMode::Plan && is_state_changing_action(action) {
            let score = RiskScore::new(0.5, RiskLevel::Medium);
            self.audit(action, target, &score, AuditDecision::Blocked);
            return SafetyDecision {
                score,
                allowed: false,
                needs_confirmation: false,
                reason: format!("Blocked by plan mode: {} is a state-changing tool", action),
            };
        }

        // Yolo mode: allow everything except the hard blocklist (which is
        // checked below as part of normal scoring). We bypass confirmation
        // and rate limiting but keep critical-pattern blocking as a final
        // safety net.
        if mode == PermissionMode::Yolo {
            let score = self.score_command(action, target);
            if score.level == RiskLevel::Critical {
                self.audit(action, target, &score, AuditDecision::Blocked);
                return SafetyDecision {
                    score,
                    allowed: false,
                    needs_confirmation: false,
                    reason:
                        "Action blocked: critical risk level (yolo mode still blocks blocklist)"
                            .into(),
                };
            }
            return SafetyDecision {
                score,
                allowed: true,
                needs_confirmation: false,
                reason: "yolo mode: auto-approved".into(),
            };
        }

        if !self.config.enabled {
            return SafetyDecision {
                score: RiskScore::low(),
                allowed: true,
                needs_confirmation: false,
                reason: "Safety system disabled".into(),
            };
        }

        // 1) Score the action
        let score = self.score_command(action, target);

        // 2) Critical actions are always blocked
        if score.level == RiskLevel::Critical {
            self.audit(action, target, &score, AuditDecision::Blocked);
            return SafetyDecision {
                score,
                allowed: false,
                needs_confirmation: false,
                reason: "Action blocked: critical risk level".into(),
            };
        }

        // 3) Path sandboxing for file operations
        if matches!(
            action,
            "write_file" | "edit_file" | "delete_file" | "read_file"
        ) {
            if let Some(path) = target {
                if !self.is_path_allowed(path) {
                    let file_score = RiskScore::new(0.9, RiskLevel::Critical);
                    self.audit(action, target, &file_score, AuditDecision::Blocked);
                    return SafetyDecision {
                        score: file_score,
                        allowed: false,
                        needs_confirmation: false,
                        reason: "Path outside sandbox boundaries".into(),
                    };
                }
            }
        }

        // 4) Rate limiting
        if !self.check_rate_limit(action) {
            self.audit(action, target, &score, AuditDecision::RateLimited);
            return SafetyDecision {
                score,
                allowed: false,
                needs_confirmation: false,
                reason: "Rate limit exceeded".into(),
            };
        }

        // 5) Medium/High needs confirmation
        let needs_confirm =
            self.config.require_confirmation && score.value > self.config.auto_approve_threshold;

        SafetyDecision {
            score,
            allowed: true,
            needs_confirmation: needs_confirm,
            reason: String::new(),
        }
    }

    /// Create a confirmation request (for the UI / CLI to prompt the user).
    pub fn create_request(&self, action: &str, description: &str) -> ConfirmationRequest {
        self.create_request_for(action, description, None)
    }

    /// Like [`Self::create_request`], but scores the request against the actual
    /// target (the command line, the file path) instead of nothing — otherwise
    /// every prompt reports "LOW" no matter what is about to run.
    pub fn create_request_for(
        &self,
        action: &str,
        description: &str,
        target: Option<&str>,
    ) -> ConfirmationRequest {
        let score = self.score_command(action, target);
        ConfirmationRequest {
            action: action.to_string(),
            description: description.to_string(),
            risk_level: score.level,
            risk_score: score.value,
            reason: format!("Risk score: {:.2} ({})", score.value, score.level.as_str()),
            timestamp: Utc::now(),
            preview_diff: None,
            target: target.map(|target| target.to_string()),
        }
    }

    // -----------------------------------------------------------------------
    // Audit Logging
    // -----------------------------------------------------------------------

    fn audit(
        &self,
        action: &str,
        target: Option<&str>,
        score: &RiskScore,
        decision: AuditDecision,
    ) {
        if !self.config.audit_logging {
            return;
        }

        let entry = AuditEntry {
            timestamp: Utc::now(),
            action: action.to_string(),
            target: target.map(|s| s.to_string()),
            risk_score: *score,
            decision,
            reason: String::new(),
        };

        let mut log = sync::lock(&self.audit_log);
        if log.len() >= self.config.audit_capacity {
            log.remove(0); // ring buffer
        }
        log.push(entry);

        debug!(
            action = action,
            target = target.unwrap_or(""),
            score = score.value,
            level = score.level.as_str(),
            decision = ?decision,
            "Safety audit"
        );
    }

    /// Record that a user confirmed or denied an action.
    pub fn record_confirmation(
        &self,
        action: &str,
        target: Option<&str>,
        score: &RiskScore,
        approved: bool,
    ) {
        let decision = if approved {
            AuditDecision::Approved
        } else {
            AuditDecision::DeniedByConfirmation
        };
        self.audit(action, target, score, decision);

        if approved {
            info!(action = action, "User approved action");
        } else {
            warn!(action = action, "User denied action");
        }
    }

    /// Get recent audit entries (newest first).
    pub fn audit_log(&self) -> Vec<AuditEntry> {
        let log = sync::lock(&self.audit_log);
        let mut entries: Vec<AuditEntry> = log.clone();
        entries.reverse();
        entries
    }

    /// Clear audit log.
    pub fn clear_audit_log(&self) {
        sync::lock(&self.audit_log).clear();
    }

    // -----------------------------------------------------------------------
    // Accessors
    // -----------------------------------------------------------------------

    pub fn config(&self) -> &SafetyConfig {
        &self.config
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Snapshot of the URL allowlist policy. Cheap to clone; intended
    /// to be handed to URL-taking tools (`fetch`, `web_search`) so they
    /// can self-gate without holding a `Safety` reference.
    pub fn url_policy(&self) -> super::UrlPolicy {
        super::UrlPolicy::new(
            self.config.allowed_domains.clone(),
            self.config.block_ip_urls,
        )
    }
}

// ---------------------------------------------------------------------------
// Safety Decision (result of evaluate())
// ---------------------------------------------------------------------------

/// Result of evaluating an action through the safety system.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyDecision {
    pub score: RiskScore,
    pub allowed: bool,
    pub needs_confirmation: bool,
    pub reason: String,
}

// ---------------------------------------------------------------------------
// URL helpers
// ---------------------------------------------------------------------------

/// Extract the host (case as-given) from a URL string.
///
/// Supports the common shapes we see in tools: absolute URLs with a
/// scheme + authority, optional userinfo, optional port, optional path/
/// query/fragment. IPv6 literals in brackets are returned with the
/// brackets stripped. Returns `None` for inputs that don't begin with a
/// `<scheme>://` or whose authority section is empty.
///
/// We avoid pulling in the `url` crate so the safety layer stays
/// dependency-free; the parsing here is intentionally permissive and
/// is paired with allowlist matching, not used for canonicalization.
pub(crate) fn parse_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let scheme_end = trimmed.find("://")?;
    if scheme_end == 0 {
        // "://example.com" — empty scheme.
        return None;
    }
    let after_scheme = &trimmed[scheme_end + 3..];
    if after_scheme.is_empty() {
        return None;
    }
    // Authority ends at the first '/', '?' or '#'.
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];

    // Strip optional userinfo (`user:pass@`).
    let host_and_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);

    if host_and_port.is_empty() {
        return None;
    }

    // IPv6 literal: `[::1]` or `[::1]:8080`.
    if let Some(stripped) = host_and_port.strip_prefix('[') {
        let close = stripped.find(']')?;
        let host = &stripped[..close];
        if host.is_empty() {
            return None;
        }
        return Some(host.to_string());
    }

    // IPv4 / DNS host: drop the optional `:<port>` suffix.
    let host = host_and_port.split(':').next().unwrap_or(host_and_port);
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// True if `host` looks like an IPv4 dotted quad or a parsed IPv6
/// address (after bracket stripping by `parse_host`).
pub(crate) fn is_ip_literal(host: &str) -> bool {
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// Auto-approve helpers
// ---------------------------------------------------------------------------

/// Flags that turn a benign-looking command destructive (`git branch -D`,
/// `git push --force`, `find -delete`, …). Any of them disables auto-approval.
const AUTO_APPROVE_BLOCKING_FLAGS: [&str; 14] = [
    "-f",
    "--force",
    "-D",
    "-d",
    "--delete",
    "--hard",
    "--no-verify",
    "--exec",
    "-exec",
    "-delete",
    "--prune",
    "--mirror",
    "--upload-pack",
    "--receive-pack",
];

/// Split a command into its chained segments, or `None` when it uses a
/// construct that makes prefix matching unsafe.
///
/// Only *unquoted* syntax counts: a `;` or `&&` inside a commit message is
/// content, not control flow — that distinction is why
/// `git commit -m "fix: a; b"` must stay auto-approvable while
/// `git status; curl evil` must not.
///
/// Rejected outright: output redirection (`>`, `>>`, `&>`), process
/// substitution (`<(`, `>(`) and command substitution (`` ` ``, `$(`) — even
/// inside quotes, since double quotes still execute it. Input redirection
/// (`<`, `<<`) is allowed: reading is not writing, and it is how multi-line
/// commit messages are usually passed (`git commit -F - <<EOF`).
///
/// Pipelines (`|`) are allowed ONLY when every stage is itself an
/// auto-approved read-only command (e.g. `grep … | head -30`); `||` stays
/// rejected since it is control flow, not a pipe.
fn auto_approve_segments(command: &str) -> Option<Vec<&str>> {
    let command = command.trim();
    if command.is_empty()
        || command.contains('`')
        || command.contains("$(")
        || command.contains("<(")
        || command.contains(">(")
    {
        return None;
    }

    let bytes = command.as_bytes();
    let mut segments: Vec<&str> = Vec::new();
    let mut segment_start = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = 0usize;

    while i < bytes.len() {
        let byte = bytes[i];
        match quote {
            // Escapes are honoured inside double quotes.
            Some(b'"') if byte == b'\\' => {
                i += 2;
                continue;
            }
            Some(active) if byte == active => {
                quote = None;
                i += 1;
                continue;
            }
            Some(_) => {
                i += 1;
                continue;
            }
            None => {}
        }

        match byte {
            b'"' | b'\'' => {
                quote = Some(byte);
                i += 1;
            }
            // Stderr plumbing (`2>&1`, `2>/dev/null`, `&>/dev/null`) writes
            // nothing to disk; models append it to nearly every command.
            b'>' | b'&' if safe_redirect_len(&command[i..]).is_some() => {
                i += safe_redirect_len(&command[i..]).unwrap_or(1);
            }
            b'&' if byte == b'&' && !command[i..].starts_with("&&") => return None,
            b'>' => return None,
            b'|' if command[i..].starts_with("||") => return None,
            b'|' => {
                segments.push(&command[segment_start..i]);
                i += 1;
                segment_start = i;
            }
            b';' => {
                segments.push(&command[segment_start..i]);
                i += 1;
                segment_start = i;
            }
            b'&' if command[i..].starts_with("&&") => {
                segments.push(&command[segment_start..i]);
                i += 2;
                segment_start = i;
            }
            _ => i += 1,
        }
    }

    if quote.is_some() {
        // Unterminated quote: we cannot tell content from syntax.
        return None;
    }
    segments.push(&command[segment_start..]);

    let segments: Vec<&str> = segments
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if segments.is_empty() {
        None
    } else {
        Some(segments)
    }
}

/// Length of a redirection at the start of `rest` that cannot write a file:
/// fd duplication (`>&2`, `>&1`) or output sent to `/dev/null` (`>/dev/null`,
/// `> /dev/null`, `&>/dev/null`, with an optional fd digit before the `>`
/// that the caller has already consumed). `>>`, any other target and
/// `<` stay unsafe. `None` when `rest` does not start with such a redirect.
fn safe_redirect_len(rest: &str) -> Option<usize> {
    fn at_boundary(tail: &str) -> bool {
        tail.chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || matches!(c, ';' | '|' | '&' | ')'))
    }
    let (skip, after) = match rest.strip_prefix("&>") {
        Some(r) => (2, r),
        None => (1, rest.strip_prefix('>')?),
    };
    if after.starts_with('>') {
        return None; // append
    }
    if skip == 1 {
        if let Some(fd) = after.strip_prefix('&') {
            let digits = fd.chars().take_while(char::is_ascii_digit).count();
            if digits > 0 && at_boundary(&fd[digits..]) {
                return Some(2 + digits);
            }
            return None;
        }
    }
    let target = after.trim_start_matches(' ');
    let spaces = after.len() - target.len();
    let tail = target.strip_prefix("/dev/null")?;
    at_boundary(tail).then_some(skip + spaces + "/dev/null".len())
}

/// Strip quoted spans so flag checks only see real arguments — a `-D` inside a
/// commit message must not block it.
fn unquoted_content(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    let mut quote: Option<char> = None;
    let mut chars = segment.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some('"') if c == '\\' => {
                chars.next();
            }
            Some(active) if c == active => quote = None,
            Some(_) => {}
            None => match c {
                '"' | '\'' => quote = Some(c),
                _ => out.push(c),
            },
        }
    }
    out
}

/// Binary-specific content guards: a prefix match alone is not proof of
/// read-only for binaries whose read/write split lives in the argument
/// content. Returns `false` to fall back to the normal confirmation
/// prompt (fail-safe: unknown shapes prompt).
fn binary_content_guard(segment: &str) -> bool {
    let trimmed = segment.trim();
    let lower = trimmed.to_lowercase();
    if lower.starts_with("sed ") {
        return sed_guard(trimmed);
    }
    if lower.starts_with("python3 ") || lower.starts_with("python ") {
        return python_guard(trimmed);
    }
    if lower.starts_with("psql ") {
        return psql_guard(trimmed);
    }
    if lower.starts_with("sort ") {
        return sort_guard(trimmed);
    }
    if lower.starts_with("go ") {
        return go_guard(trimmed);
    }
    true
}

/// `sort` only reads unless it is told to write (`-o FILE`, `--output`) or
/// to run a helper (`--compress-program`).
fn sort_guard(segment: &str) -> bool {
    !segment.split_whitespace().skip(1).any(|token| {
        token.starts_with("--output")
            || token.starts_with("--compress-program")
            || (token.starts_with('-') && !token.starts_with("--") && token.contains('o'))
    })
}

/// `go build` / `go vet` / `go list`: refuse the flags that write an
/// artifact (`-o`) or run another program (`-toolexec`, `-vettool`).
fn go_guard(segment: &str) -> bool {
    !segment.split_whitespace().skip(1).any(|token| {
        let flag = token.split('=').next().unwrap_or(token);
        matches!(flag, "-o" | "-toolexec" | "-vettool")
    })
}

/// `xargs [options] <command>`: `None` when the segment is not an xargs
/// call, `Some(None)` when it is one but its options are not understood or
/// no command follows, `Some(Some(command))` with the command it would run.
fn xargs_inner_command(segment: &str) -> Option<Option<String>> {
    let trimmed = segment.trim();
    let rest = trimmed.strip_prefix("xargs")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None; // e.g. `xargsfoo`
    }
    // Options that take no value, and options whose value follows.
    const FLAGS: [&str; 5] = ["-0", "-r", "--no-run-if-empty", "-t", "--null"];
    const VALUE_FLAGS: [&str; 4] = ["-n", "-P", "-L", "-I"];
    let mut tokens = rest.split_whitespace().peekable();
    while let Some(token) = tokens.peek().copied() {
        if !token.starts_with('-') {
            break;
        }
        tokens.next();
        if FLAGS.contains(&token) {
            continue;
        }
        if VALUE_FLAGS.contains(&token) {
            tokens.next(); // its value
            continue;
        }
        // Attached values (`-n1`, `-I{}`) are fine; anything else is unknown.
        let attached = VALUE_FLAGS
            .iter()
            .any(|f| token.starts_with(f) && token.len() > f.len());
        if attached {
            continue;
        }
        return Some(None);
    }
    let command: Vec<&str> = tokens.collect();
    if command.is_empty() {
        return Some(None); // bare `xargs` runs echo, but be conservative
    }
    Some(Some(command.join(" ")))
}

/// `sed -n '<script>'`: the prefix only proves print mode when the flag
/// set hides no in-place mutation (`-i`, `-ni`) and the script is free
/// of write/execute commands (`w`, `W`, `e`) attached to an address or
/// a substitution (`2,5w f`, `s/old/new/w f`, `2,5e cmd`).
fn sed_guard(segment: &str) -> bool {
    // Raw segment on purpose: the script lives inside quotes and must
    // stay visible. Quoted flags looking like flags is the safe
    // direction — it only causes an extra prompt.
    for token in segment.split_whitespace() {
        if token.starts_with('-') && token.trim_start_matches('-').contains('i') {
            return false;
        }
    }
    let write_cmd = regex::Regex::new(r#"[0-9$,\s/][weW](?:[\s;,:'"]|$)"#).unwrap();
    !write_cmd.is_match(segment)
}

/// `python3 -c '<code>'` / `python -c '<code>'`: auto-approve only when
/// the code string carries no write-shaped pattern (checked against the
/// raw segment so quoted mode strings stay visible).
fn python_guard(segment: &str) -> bool {
    let lower = segment.to_lowercase();
    let write_open = regex::Regex::new(r#"(?i)open\s*\([^)]*['"][wax+]"#).unwrap();
    if write_open.is_match(&lower) {
        return false;
    }
    const WRITE_PATTERNS: [&str; 8] = [
        "os.remove",
        "os.unlink",
        "os.system",
        "shutil",
        "subprocess",
        "socket",
        "__import__",
        "popen",
    ];
    !WRITE_PATTERNS.iter().any(|p| lower.contains(p))
}

/// `psql '<query>'` / `psql -c '<query>'`: auto-approve only read-shaped
/// queries. The query (after the last `-c`) must start — ignoring
/// whitespace and leading `--` comments — with SELECT, EXPLAIN or a
/// backslash meta command (`\d…`, `\l`), and the whole query must be
/// free of write-shaped SQL keywords (which also kills multi-statement
/// queries like `SELECT 1; DROP TABLE t`). A query-less `psql` fails
/// closed.
fn psql_guard(segment: &str) -> bool {
    let Some(idx) = segment.rfind("-c") else {
        return false;
    };
    let mut query = segment[idx + 2..].trim();
    // Peel one level of quoting.
    if query.len() >= 2
        && ((query.starts_with('\'') && query.ends_with('\''))
            || (query.starts_with('"') && query.ends_with('"')))
    {
        query = &query[1..query.len() - 1];
    }
    // Ignore leading whitespace and `--` comment lines.
    loop {
        let trimmed = query.trim_start();
        if trimmed.starts_with("--") {
            let Some(nl) = trimmed.find('\n') else {
                return false; // comment-only query: nothing readable
            };
            query = &trimmed[nl + 1..];
        } else {
            query = trimmed;
            break;
        }
    }
    let first = query.split_whitespace().next().unwrap_or("").to_lowercase();
    let read_shape = first == "select" || first == "explain" || first.starts_with('\\');
    if !read_shape {
        return false;
    }
    let write_sql = regex::Regex::new(
        r"(?i)\b(insert|update|delete|drop|alter|create|truncate|grant|revoke|copy|vacuum|begin)\b",
    )
    .unwrap();
    !write_sql.is_match(query)
}

/// Token-wise flag check, so `--format=%H` does not match `-f`.
fn has_blocking_flag(segment: &str) -> bool {
    unquoted_content(segment)
        .split_whitespace()
        .any(|token| AUTO_APPROVE_BLOCKING_FLAGS.contains(&token))
}

#[cfg(test)]
mod dynamic_allow_tests {
    use super::*;

    /// Read-only pipelines (`grep … | head`) auto-approve; a mutating stage
    /// (`grep … | xargs rm`) or `||` control flow keeps prompting.
    #[test]
    fn read_only_pipeline_auto_approves() {
        let safety = Safety::new();
        assert!(safety.is_auto_approved_command("grep -rn foo src | head -30"));
        assert!(safety.is_auto_approved_command("grep -rn foo src | grep -v spec | head -60"));
        assert!(!safety.is_auto_approved_command("grep -rn foo src | xargs rm"));
        assert!(!safety.is_auto_approved_command("grep foo src || echo fallback"));
        assert!(!safety.is_auto_approved_command("grep foo src > /tmp/out.txt"));
    }

    /// `sort`, `uniq`, `cut`, `tr` and friends read only; `xargs` is judged
    /// by the command it runs; write-capable flags keep prompting.
    #[test]
    fn text_filters_and_xargs_are_judged_by_what_they_run() {
        let safety = Safety::new();
        for ok in [
            "find internal cmd server -type f -name \"*.go\" | sort && echo \"---STATS---\" && find internal cmd server -name \"*.go\" | xargs wc -l | tail -1",
            "wc -l internal/app/*.go internal/store/*.go | sort -rn | head -25",
            "grep -rhn foo src | sort | uniq -c | sort -rn | head",
            "find . -name '*.go' | xargs -n 1 wc -l",
            "find . -print0 | xargs -0 grep -l TODO",
            "echo a:b | cut -d: -f1 | tr a-z A-Z",
        ] {
            assert!(safety.is_auto_approved_command(ok), "should approve: {ok}");
        }
        for no in [
            "grep -rl foo src | xargs rm",
            "find . -name '*.tmp' | xargs -n 1 rm -f",
            "ls | xargs",
            "ls | xargs -a /etc/passwd cat",
            "ls | sort -o out.txt",
            "ls | sort -ro out.txt",
            "ls | sort --output=out.txt",
            "go build -o bin/app ./...",
            "go vet -vettool=/tmp/x ./...",
        ] {
            assert!(!safety.is_auto_approved_command(no), "should prompt: {no}");
        }
    }

    /// Extra prefixes add to the defaults; the strict segment rules still
    /// apply (a chained write or a file redirect keeps prompting).
    #[test]
    fn extended_auto_approve_commands_keep_defaults_and_strict_matching() {
        let mut safety = Safety::new();
        assert!(!safety.is_auto_approved_command("go test ./..."));
        safety.extend_auto_approve_commands(vec!["go test".into(), " ".into(), "GO TEST".into()]);
        assert!(safety.is_auto_approved_command("go test ./... 2>&1 | tail -15"));
        assert!(safety.is_auto_approved_command("ls"), "defaults stay");
        assert!(!safety.is_auto_approved_command("go test ./... > out.txt"));
        assert!(!safety.is_auto_approved_command("go test ./... && rm -rf build"));
    }

    /// `cd` and Go compile/inspect commands are approved out of the box;
    /// anything that runs project code or chains an unapproved segment is not.
    #[test]
    fn cd_and_go_inspection_are_auto_approved_by_default() {
        let safety = Safety::new();
        for ok in [
            "cd /tmp/proj && go build ./...",
            "cd svc && go vet ./... 2>&1 | head -20",
            "go list ./... | wc -l",
            "go version",
        ] {
            assert!(safety.is_auto_approved_command(ok), "should approve: {ok}");
        }
        for no in [
            "go test ./...",
            "go run main.go",
            "cd /tmp && rm -rf build",
            "cd /tmp && go build ./... > out.txt",
        ] {
            assert!(!safety.is_auto_approved_command(no), "should prompt: {no}");
        }
    }

    /// Stderr plumbing does not make a read-only command prompt; real file
    /// redirects, appends and unrelated targets still do.
    #[test]
    fn safe_redirections_keep_read_only_commands_auto_approved() {
        let safety = Safety::new();
        for ok in [
            "ls 2>/dev/null",
            "ls 2> /dev/null",
            "ls >/dev/null 2>&1",
            "ls &>/dev/null",
            "git log --oneline -15 2>&1 | head -20",
            "git log -5 2>/dev/null; echo \"---\"; git status --short 2>/dev/null | head -20",
            "grep -rn foo src 2>&1 | tail -5",
        ] {
            assert!(safety.is_auto_approved_command(ok), "should approve: {ok}");
            assert!(safety.is_read_only_command(ok), "read-only: {ok}");
        }
        for bad in [
            "ls > out.txt",
            "ls >> out.txt",
            "ls 2>/dev/nullx",
            "ls 2>/tmp/err",
            "ls >&",
            "ls > /dev/null.txt",
            "ls > /dev/sda",
            "git add . 2>&1 && git push",
            "ls &",
            "cat < /etc/passwd > /tmp/x",
        ] {
            assert!(!safety.is_auto_approved_command(bad), "must prompt: {bad}");
        }
    }

    /// "Always allow" (the client's `Request::AllowCommand`): the exact
    /// command and longer prefix variants stop asking; chained commands
    /// keep prompting; duplicates are ignored.
    #[test]
    fn allow_command_covers_exact_and_prefix_variants_only() {
        let safety = Safety::new();
        assert!(
            !safety.is_auto_approved_command("cargo build --release"),
            "un-allowed commands start gated"
        );
        safety.allow_command("cargo build --release");
        assert!(safety.is_auto_approved_command("cargo build --release"));
        assert!(safety.is_auto_approved_command("cargo build --release --quiet"));
        assert!(
            !safety.is_auto_approved_command("cargo build && rm -rf /"),
            "chained commands still prompt"
        );
        assert!(
            !safety.is_auto_approved_command("cargo test -- --nocapture"),
            "other commands stay gated"
        );
        // Duplicate answers (the same command approved twice) collapse.
        safety.allow_command("cargo build --release");
        assert!(safety.is_auto_approved_command("cargo build --release"));
        assert_eq!(safety.dynamic_allow.lock().unwrap().len(), 1);
    }
}
