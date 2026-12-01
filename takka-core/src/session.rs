//! Agent session checkpointing (P1-3).
//!
//! Memory persistence stores *messages*; an `AgentSession` stores the
//! whole recoverable run: identity, lifecycle state, model, message
//! history, and reserved slots for plan/task state. The
//! [`SessionStore`] persists them as JSON Lines — one file per session,
//! a `session` header line followed by one `message` line per message —
//! so a crashed run can be inspected and resumed on a fresh orchestrator,
//! and tools can stream, `grep` or `jq` a session without parsing it whole.
//!
//! Contract:
//! - `save` is atomic (temp file + rename): a crash mid-write never
//!   corrupts the previous checkpoint. Each save rewrites the file: history
//!   is edited in place by compaction, so an append-only log would not
//!   match what the orchestrator resumes from.
//! - Legacy `<id>.json` documents (format v1/v2) still load; the first
//!   save of such a session writes `<id>.jsonl` and removes the old file.
//! - Session ids are validated before touching the filesystem.
//! - Format version lives in the document so future migrations can
//!   branch on it.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::memory::Message;
use crate::AgenticError;

/// Bump when the on-disk format changes.
/// v2 adds `session_cost_usd` (P-07); v1 documents load with it at 0.0
/// via `#[serde(default)]`. v3 is JSON Lines (`<id>.jsonl`): a header line
/// plus one line per message; assistant messages also carry per-call token
/// usage and reasoning in their metadata.
pub const SESSION_FORMAT_VERSION: u32 = 3;

/// A recoverable snapshot of one agent session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSession {
    /// On-disk format version.
    pub version: u32,
    pub session_id: String,
    /// Wire name of the orchestrator state at checkpoint time
    /// (`OrchestratorState::as_str`) — e.g. `executing_tools`,
    /// `completed`, `failed`.
    pub state: String,
    /// Model the session was running with.
    pub model: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Full conversation history (user/assistant/tool turns).
    pub messages: Vec<Message>,
    /// Skill active for the session, if any.
    #[serde(default)]
    pub active_skill: Option<String>,
    /// Plan snapshot (P2 wiring), when a planner produced one.
    #[serde(default)]
    pub plan: Option<serde_json::Value>,
    /// Task-state snapshot — todowrite items (P2 wiring).
    #[serde(default)]
    pub task_state: Option<serde_json::Value>,
    /// How many checkpoints have been written for this session.
    pub checkpoint_count: u32,
    /// Accumulated session spend in USD (P-07). v2 field; v1 documents
    /// load with 0.0 (the ceiling progress starts over, visibly).
    #[serde(default)]
    pub session_cost_usd: f64,
}

impl AgentSession {
    /// Start a fresh session snapshot for the given model.
    pub fn new(session_id: impl Into<String>, model: impl Into<String>) -> Self {
        let now = Utc::now();
        Self {
            version: SESSION_FORMAT_VERSION,
            session_id: session_id.into(),
            state: "created".to_string(),
            model: model.into(),
            created_at: now,
            updated_at: now,
            messages: Vec::new(),
            active_skill: None,
            plan: None,
            task_state: None,
            checkpoint_count: 0,
            session_cost_usd: 0.0,
        }
    }

    /// Record a checkpoint: refresh state + history, bump the counter.
    pub fn checkpoint(&mut self, state: &str, messages: Vec<Message>) {
        self.state = state.to_string();
        self.messages = messages;
        self.updated_at = Utc::now();
        self.checkpoint_count += 1;
    }
}

/// Lightweight listing entry — no message payloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub state: String,
    pub model: String,
    pub message_count: usize,
    pub checkpoint_count: u32,
    pub updated_at: DateTime<Utc>,
}

/// First line of a `.jsonl` session: everything but the messages.
#[derive(Debug, Serialize, Deserialize)]
struct SessionHeader {
    version: u32,
    session_id: String,
    state: String,
    model: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    #[serde(default)]
    active_skill: Option<String>,
    #[serde(default)]
    plan: Option<serde_json::Value>,
    #[serde(default)]
    task_state: Option<serde_json::Value>,
    checkpoint_count: u32,
    #[serde(default)]
    session_cost_usd: f64,
    /// Lets `list` report the size without reading the messages.
    #[serde(default)]
    message_count: usize,
}

/// One line of a `.jsonl` session.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SessionLine {
    Session(SessionHeader),
    Message { message: Message },
}

/// Directory-backed checkpoint store: `<root>/<session_id>.jsonl`
/// (legacy `<session_id>.json` documents are still read).
#[derive(Clone)]
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Session ids must be plain identifiers (uuid-shaped): letters,
    /// digits, and dashes only — never path separators.
    fn validate_id(id: &str) -> Result<(), AgenticError> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(AgenticError::Config(format!("invalid session id: {id:?}")));
        }
        Ok(())
    }

    fn path_for(&self, id: &str) -> Result<PathBuf, AgenticError> {
        Self::validate_id(id)?;
        Ok(self.root.join(format!("{id}.jsonl")))
    }

    fn legacy_path_for(&self, id: &str) -> Result<PathBuf, AgenticError> {
        Self::validate_id(id)?;
        Ok(self.root.join(format!("{id}.json")))
    }

    /// Persist a session atomically: write `<id>.jsonl.tmp`, rename it over
    /// the previous checkpoint, then drop a legacy `<id>.json` if present.
    pub fn save(&self, session: &AgentSession) -> Result<PathBuf, AgenticError> {
        use std::io::Write;

        std::fs::create_dir_all(&self.root)?;
        let path = self.path_for(&session.session_id)?;
        let tmp = path.with_extension("jsonl.tmp");

        let header = SessionLine::Session(SessionHeader {
            version: SESSION_FORMAT_VERSION,
            session_id: session.session_id.clone(),
            state: session.state.clone(),
            model: session.model.clone(),
            created_at: session.created_at,
            updated_at: session.updated_at,
            active_skill: session.active_skill.clone(),
            plan: session.plan.clone(),
            task_state: session.task_state.clone(),
            checkpoint_count: session.checkpoint_count,
            session_cost_usd: session.session_cost_usd,
            message_count: session.messages.len(),
        });
        {
            let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            serde_json::to_writer(&mut out, &header)?;
            out.write_all(b"\n")?;
            for message in &session.messages {
                // Borrowing twin of `SessionLine::Message` (no clone).
                #[derive(Serialize)]
                struct Line<'a> {
                    r#type: &'static str,
                    message: &'a Message,
                }
                serde_json::to_writer(
                    &mut out,
                    &Line {
                        r#type: "message",
                        message,
                    },
                )?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
        std::fs::rename(&tmp, &path)?;
        // The new file is authoritative; a stale legacy copy must not
        // resurface if the JSONL one is ever deleted by hand.
        if let Ok(legacy) = self.legacy_path_for(&session.session_id) {
            let _ = std::fs::remove_file(legacy);
        }
        Ok(path)
    }

    /// Whether a checkpoint exists for `id` in either format (invalid ids:
    /// `false`).
    pub fn exists(&self, id: &str) -> bool {
        let new = self.path_for(id).map(|p| p.exists()).unwrap_or(false);
        let old = self
            .legacy_path_for(id)
            .map(|p| p.exists())
            .unwrap_or(false);
        new || old
    }

    fn check_version(id: &str, version: u32) -> Result<(), AgenticError> {
        if version > SESSION_FORMAT_VERSION {
            return Err(AgenticError::Config(format!(
                "session {id} was written by a newer format (v{version} > v{SESSION_FORMAT_VERSION})"
            )));
        }
        Ok(())
    }

    /// Parse a `.jsonl` session. Messages are skipped when `with_messages`
    /// is false (listing only needs the header).
    fn read_jsonl(path: &Path, with_messages: bool) -> Result<AgentSession, AgenticError> {
        use std::io::BufRead;

        let reader = std::io::BufReader::new(std::fs::File::open(path)?);
        let mut lines = reader.lines();
        let first = lines
            .next()
            .ok_or_else(|| AgenticError::Config(format!("empty session file: {path:?}")))??;
        let SessionLine::Session(header) = serde_json::from_str(&first)? else {
            return Err(AgenticError::Config(format!(
                "session file does not start with a header: {path:?}"
            )));
        };
        Self::check_version(&header.session_id, header.version)?;
        let mut messages = Vec::new();
        if with_messages {
            for line in lines {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                if let SessionLine::Message { message } = serde_json::from_str(&line)? {
                    messages.push(message);
                }
            }
        }
        Ok(AgentSession {
            version: header.version,
            session_id: header.session_id,
            state: header.state,
            model: header.model,
            created_at: header.created_at,
            updated_at: header.updated_at,
            messages,
            active_skill: header.active_skill,
            plan: header.plan,
            task_state: header.task_state,
            checkpoint_count: header.checkpoint_count,
            session_cost_usd: header.session_cost_usd,
        })
    }

    /// Load a session by id. Unknown ids are a `Config` error.
    pub fn load(&self, id: &str) -> Result<AgentSession, AgenticError> {
        let path = self.path_for(id)?;
        if path.exists() {
            return Self::read_jsonl(&path, true);
        }
        let legacy = self.legacy_path_for(id)?;
        if !legacy.exists() {
            return Err(AgenticError::Config(format!("session not found: {id}")));
        }
        let raw = std::fs::read_to_string(&legacy)?;
        let session: AgentSession = serde_json::from_str(&raw)?;
        Self::check_version(id, session.version)?;
        Ok(session)
    }

    /// List all stored sessions, newest first. Corrupt files are skipped.
    pub fn list(&self) -> Result<Vec<SessionSummary>, AgenticError> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let mut by_id: std::collections::HashMap<String, SessionSummary> =
            std::collections::HashMap::new();
        for entry in std::fs::read_dir(&self.root)? {
            let path = entry?.path();
            let ext = path.extension().and_then(|e| e.to_str());
            let summary = match ext {
                Some("jsonl") => {
                    let Some(header) = Self::read_header(&path) else {
                        continue;
                    };
                    SessionSummary {
                        session_id: header.session_id,
                        state: header.state,
                        model: header.model,
                        message_count: header.message_count,
                        checkpoint_count: header.checkpoint_count,
                        updated_at: header.updated_at,
                    }
                }
                Some("json") => {
                    let Ok(raw) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    let Ok(session) = serde_json::from_str::<AgentSession>(&raw) else {
                        continue;
                    };
                    SessionSummary {
                        session_id: session.session_id,
                        state: session.state,
                        model: session.model,
                        message_count: session.messages.len(),
                        checkpoint_count: session.checkpoint_count,
                        updated_at: session.updated_at,
                    }
                }
                _ => continue,
            };
            // A session present in both formats: the JSONL copy wins.
            let is_jsonl = ext == Some("jsonl");
            match by_id.get(&summary.session_id) {
                Some(_) if !is_jsonl => {}
                _ => {
                    by_id.insert(summary.session_id.clone(), summary);
                }
            }
        }
        let mut out: Vec<SessionSummary> = by_id.into_values().collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        Ok(out)
    }

    fn read_header(path: &Path) -> Option<SessionHeader> {
        use std::io::BufRead;
        let reader = std::io::BufReader::new(std::fs::File::open(path).ok()?);
        let first = reader.lines().next()?.ok()?;
        match serde_json::from_str(&first).ok()? {
            SessionLine::Session(header) => Some(header),
            SessionLine::Message { .. } => None,
        }
    }

    /// Delete a session in either format. Returns whether anything was
    /// removed.
    pub fn delete(&self, id: &str) -> Result<bool, AgenticError> {
        let mut removed = false;
        for path in [self.path_for(id)?, self.legacy_path_for(id)?] {
            if path.exists() {
                std::fs::remove_file(&path)?;
                removed = true;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(id: &str) -> AgentSession {
        let mut s = AgentSession::new(id, "test-model");
        s.checkpoint(
            "executing_tools",
            vec![Message::user("hello"), Message::assistant("hi")],
        );
        s
    }

    #[test]
    fn save_load_roundtrip_preserves_fields() {
        let dir = std::env::temp_dir().join(format!("sess_rt_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);

        let session = sample_session("roundtrip-1");
        store.save(&session).unwrap();

        let loaded = store.load("roundtrip-1").unwrap();
        assert_eq!(loaded.version, SESSION_FORMAT_VERSION);
        assert_eq!(loaded.session_id, "roundtrip-1");
        assert_eq!(loaded.state, "executing_tools");
        assert_eq!(loaded.model, "test-model");
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0].content, "hello");
        assert_eq!(loaded.checkpoint_count, 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checkpoint_bumps_counter_and_updates_state() {
        let mut s = AgentSession::new("s", "m");
        assert_eq!(s.checkpoint_count, 0);
        s.checkpoint("waiting_for_model", vec![]);
        assert_eq!(s.checkpoint_count, 1);
        assert_eq!(s.state, "waiting_for_model");
        s.checkpoint("completed", vec![Message::user("x")]);
        assert_eq!(s.checkpoint_count, 2);
        assert_eq!(s.state, "completed");
        assert_eq!(s.messages.len(), 1);
    }

    #[test]
    fn list_is_newest_first_and_skips_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("sess_ls_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);

        let mut older = sample_session("older");
        older.updated_at -= chrono::Duration::seconds(30);
        store.save(&older).unwrap();
        store.save(&sample_session("newer")).unwrap();

        // Corrupt + foreign files are ignored.
        std::fs::write(dir.join("broken.json"), "{not json").unwrap();
        std::fs::write(dir.join("broken2.jsonl"), "{not json").unwrap();
        std::fs::write(dir.join("notes.txt"), "unrelated").unwrap();

        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].session_id, "newer");
        assert_eq!(list[1].session_id, "older");
        assert_eq!(list[0].message_count, 2);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delete_removes_and_reports_missing() {
        let dir = std::env::temp_dir().join(format!("sess_dl_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);
        store.save(&sample_session("gone")).unwrap();

        assert!(store.delete("gone").unwrap());
        assert!(!store.delete("gone").unwrap());
        assert!(store.load("gone").is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_missing_is_config_error() {
        let dir = std::env::temp_dir().join(format!("sess_ms_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);
        let err = store.load("nope").unwrap_err();
        assert!(err.to_string().contains("not found"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_traversal_is_rejected() {
        let dir = std::env::temp_dir().join(format!("sess_pt_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);
        assert!(store.load("../escape").is_err());
        assert!(store.load("a/b").is_err());
        assert!(store.load("").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P-07: a v1 document (no `session_cost_usd`) loads cleanly with
    /// the accumulator at 0.0 — the old format migrates on read.
    #[test]
    fn v1_session_without_session_cost_loads_with_zero() {
        let dir = std::env::temp_dir().join(format!("sess_v1_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("old.json"),
            r#"{
              "version": 1,
              "session_id": "old",
              "state": "completed",
              "model": "m",
              "created_at": "2026-01-01T00:00:00Z",
              "updated_at": "2026-01-01T00:00:00Z",
              "messages": [],
              "checkpoint_count": 3
            }"#,
        )
        .unwrap();
        let loaded = store.load("old").expect("v1 document loads");
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.session_cost_usd, 0.0);

        // New sessions use the current format with the accumulator field.
        let fresh = AgentSession::new("fresh", "m");
        assert_eq!(fresh.version, SESSION_FORMAT_VERSION);
        assert_eq!(fresh.version, 3);
        assert_eq!(fresh.session_cost_usd, 0.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_save_leaves_no_tmp_files() {
        let dir = std::env::temp_dir().join(format!("sess_tm_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);
        store.save(&sample_session("atomic")).unwrap();
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["atomic.jsonl".to_string()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saved_file_is_json_lines_with_header_then_messages() {
        let dir = std::env::temp_dir().join(format!("sess_jl_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);
        let path = store.save(&sample_session("lines")).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).expect("every line is JSON"))
            .collect();
        assert_eq!(lines.len(), 3, "header + 2 messages");
        assert_eq!(lines[0]["type"], "session");
        assert_eq!(lines[0]["message_count"], 2);
        assert_eq!(lines[1]["type"], "message");
        assert_eq!(lines[1]["message"]["content"], "hello");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_json_loads_lists_and_migrates_on_save() {
        let dir = std::env::temp_dir().join(format!("sess_mg_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::new(&dir);
        let session = sample_session("legacy-1");
        std::fs::write(
            dir.join("legacy-1.json"),
            serde_json::to_string_pretty(&session).unwrap(),
        )
        .unwrap();

        assert!(store.exists("legacy-1"));
        assert_eq!(store.load("legacy-1").unwrap().messages.len(), 2);
        assert_eq!(store.list().unwrap().len(), 1);

        store.save(&session).unwrap();
        assert!(dir.join("legacy-1.jsonl").exists());
        assert!(!dir.join("legacy-1.json").exists(), "legacy copy removed");
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(store.load("legacy-1").unwrap().messages.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn usage_and_reasoning_survive_a_roundtrip() {
        let dir = std::env::temp_dir().join(format!("sess_us_{}", uuid::Uuid::new_v4()));
        let store = SessionStore::new(&dir);
        let mut assistant = Message::assistant("done");
        assistant.metadata.usage = Some(crate::providers::ChatUsage {
            prompt_tokens: 100,
            completion_tokens: 40,
            total_tokens: 140,
            cache_read_input_tokens: Some(900),
            cache_creation_input_tokens: None,
            reasoning_tokens: Some(25),
        });
        assistant.metadata.reasoning = Some("thought about it".into());
        let mut s = AgentSession::new("usage-1", "m");
        s.checkpoint("completed", vec![Message::user("q"), assistant]);
        store.save(&s).unwrap();

        let loaded = store.load("usage-1").unwrap();
        let meta = &loaded.messages[1].metadata;
        let usage = meta.usage.as_ref().expect("usage kept");
        assert_eq!(usage.cache_read_input_tokens, Some(900));
        assert_eq!(usage.reasoning_tokens, Some(25));
        assert_eq!(meta.reasoning.as_deref(), Some("thought about it"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
