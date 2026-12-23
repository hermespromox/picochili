//! Durable, non-blocking child agent-run registry (PC-09).
//!
//! The registry stores one small JSON record per run under
//! `<data_dir>/agents/<id>.json` (0600, root 0700). Large or lazy outputs are
//! kept in `<data_dir>/agents/results/<id>.txt` and referenced from the
//! record, so listing and status queries stay compact. All operations are
//! session-owner scoped and paginated; retention removes the oldest terminal
//! records once the configured cap is reached.
//!
//! Spawning returns promptly with a stable child ID. The child runs on a
//! dedicated worker thread with its own current-thread Tokio runtime inside the
//! injected [`AgentRunBackend`], so there is no runtime or polling loop for an
//! idle agent. Completion is signalled to waiters through a condition variable.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pico_agent::subagent::{
    SteerMailbox, SteerMessage, SubAgentCheckpoint, SubAgentResult, SubAgentSpec, SubAgentStop,
    MAX_CHECKPOINT_BYTES, MAX_STEER_MESSAGES, MAX_STEER_MESSAGE_BYTES,
};
use pico_agent::{CancelToken, ToolOutcome, ToolSpec};
use pico_gateway::AgentsCommand;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Config;
use crate::paths::RuntimePaths;

/// Directory name under `data_dir` holding agent-run records.
pub const AGENTS_DIR_NAME: &str = "agents";
/// Maximum number of retained agent runs (active runs are never pruned).
pub const MAX_AGENT_RUNS: usize = 64;
/// Maximum byte length of a run id.
pub const MAX_RUN_ID_BYTES: usize = 64;
/// Maximum byte length of a stored task brief.
pub const MAX_TASK_BRIEF_BYTES: usize = 2048;
/// Maximum byte length of an agent name.
pub const MAX_AGENT_NAME_BYTES: usize = 64;
/// Maximum byte length of an idempotency request id.
pub const MAX_REQUEST_ID_BYTES: usize = 64;
/// Maximum size of a serialized record file accepted on load (32 KiB).
pub const MAX_RUN_FILE_BYTES: usize = 32 * 1024;
/// Maximum size of a separately stored partial/final result (8 KiB).
pub const MAX_RESULT_BYTES: usize = 8192;
/// Maximum entries returned in one list page.
pub const MAX_LIST_PAGE: usize = 20;
/// Default entries returned in one list page.
pub const DEFAULT_LIST_PAGE: usize = 20;
/// Maximum synchronous `wait` duration.
pub const MAX_WAIT_SECS: u64 = 180;
/// Default synchronous `wait` duration.
pub const DEFAULT_WAIT_SECS: u64 = 30;
/// Maximum byte length of one compact status line.
pub const MAX_AGENT_SUMMARY_BYTES: usize = 240;
/// Maximum byte length of one bounded task-brief line in `/agents show`.
pub const MAX_AGENT_BRIEF_LINE_BYTES: usize = 240;

/// Lifecycle state of a child agent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentRunStatus {
    Queued,
    Running,
    Blocked,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl AgentRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

impl fmt::Display for AgentRunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Durable metadata for one child agent run. Large outputs are referenced via
/// `result_ref` and stored separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunRecord {
    pub id: String,
    pub parent_id: Option<String>,
    pub session: String,
    pub owner: String,
    pub name: String,
    pub task_brief: String,
    pub status: AgentRunStatus,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub updated_at: u64,
    pub finished_at: Option<u64>,
    pub turns: u32,
    pub tool_calls: u32,
    pub last_tool: Option<String>,
    pub terminal_reason: Option<String>,
    pub result_ref: Option<String>,
    pub result_bytes: usize,
    pub attempts: u32,
    #[serde(default)]
    pub request_id: Option<String>,
    /// Steering messages persisted before delivery at a safe boundary.
    #[serde(default)]
    pub pending_steer: Vec<SteerMessage>,
    /// Highest steering sequence assigned to this run.
    #[serde(default)]
    pub last_steer_seq: u64,
    /// Reference to the separately stored last safe checkpoint.
    #[serde(default)]
    pub checkpoint_ref: Option<String>,
    /// Number of continuations from a checkpoint.
    #[serde(default)]
    pub resumed: u32,
    /// Spec used for the initial run, reused on continuation.
    #[serde(default)]
    pub spec: Option<SubAgentSpec>,
}

impl AgentRunRecord {
    /// Elapsed wall-clock seconds, frozen at `finished_at` for terminal runs.
    pub fn elapsed_secs(&self, now: u64) -> u64 {
        let end = self.finished_at.unwrap_or(now);
        end.saturating_sub(self.started_at.unwrap_or(self.created_at))
    }
}

/// Filter/pagination for [`AgentRunManager::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentListQuery {
    pub owner: String,
    pub session: Option<String>,
    pub offset: usize,
    pub limit: usize,
}

impl AgentListQuery {
    pub fn new(owner: impl Into<String>, session: Option<String>) -> Self {
        Self {
            owner: owner.into(),
            session,
            offset: 0,
            limit: DEFAULT_LIST_PAGE,
        }
    }
}

/// Request to start a child agent run.
#[derive(Debug, Clone)]
pub struct SpawnRequest {
    pub name: String,
    pub task: String,
    pub session: String,
    pub owner: String,
    pub parent_id: Option<String>,
    pub request_id: Option<String>,
    pub spec: SubAgentSpec,
}

/// Progress snapshot reported by a backend at safe boundaries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentProgress {
    pub turns: u32,
    pub tool_calls: u32,
    pub last_tool: Option<String>,
    pub blocked: bool,
}

/// Synchronous job handed to an [`AgentRunBackend`] on its worker thread.
pub struct AgentRunJob {
    pub run_id: String,
    pub name: String,
    pub task: String,
    pub spec: SubAgentSpec,
    pub cancel: CancelToken,
    pub steer: SteerMailbox,
    /// Explicit last safe checkpoint for continuation; the backend starts
    /// from this state with a fresh bounded budget.
    pub resume: Option<SubAgentCheckpoint>,
    /// Per-run wall-clock deadline in seconds.
    pub timeout_secs: u64,
    pub progress: Arc<dyn Fn(AgentProgress) + Send + Sync>,
    /// Called at every safe checkpoint boundary; must persist the checkpoint.
    pub on_checkpoint: Arc<dyn Fn(SubAgentCheckpoint) + Send + Sync>,
    /// Called once a steering message has been applied at a safe boundary.
    pub on_steer_applied: Arc<dyn Fn(u64) + Send + Sync>,
}

/// Terminal outcome returned by an [`AgentRunBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunOutcome {
    pub status: AgentRunStatus,
    pub summary: String,
    pub turns: u32,
    pub tool_calls: u32,
    pub last_tool: Option<String>,
    pub terminal_reason: Option<String>,
}

impl AgentRunOutcome {
    pub fn from_subagent(result: SubAgentResult) -> Self {
        let (status, reason) = match &result.stopped {
            SubAgentStop::Completed => (AgentRunStatus::Completed, None),
            SubAgentStop::Cancelled => (AgentRunStatus::Cancelled, Some("cancelled".to_string())),
            SubAgentStop::MaxTurns => (AgentRunStatus::Failed, Some("max_turns".to_string())),
            SubAgentStop::BudgetExhausted => {
                (AgentRunStatus::Failed, Some("budget_exhausted".to_string()))
            }
            SubAgentStop::Error(message) => (AgentRunStatus::Failed, Some(message.clone())),
        };
        Self {
            status,
            summary: result.summary,
            turns: result.turns,
            tool_calls: result.tool_calls,
            last_tool: None,
            terminal_reason: reason,
        }
    }
}

/// Pluggable child execution backend. Implementations must stay bounded,
/// honour `job.cancel`, and never expand permissions.
pub trait AgentRunBackend: Send + Sync {
    fn run(&self, job: AgentRunJob) -> AgentRunOutcome;
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn bound_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Directory containing agent-run state for `data_dir`.
pub fn agents_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(AGENTS_DIR_NAME)
}

/// Persistent store of agent-run records rooted at a directory.
#[derive(Debug, Clone)]
pub struct AgentRunStore {
    root: PathBuf,
    max_runs: usize,
}

impl AgentRunStore {
    /// Open (creating if needed) the agent-run store under `data_dir`.
    pub fn new(data_dir: &Path) -> Result<Self, String> {
        Self::with_max_runs(data_dir, MAX_AGENT_RUNS)
    }

    /// Open a store with an explicit retention cap (used by tests).
    pub fn with_max_runs(data_dir: &Path, max_runs: usize) -> Result<Self, String> {
        let root = agents_dir(data_dir);
        pico_store::fsutil::ensure_dir_700(&root).map_err(|e| format!("agents dir: {e}"))?;
        pico_store::fsutil::ensure_dir_700(&root.join("results"))
            .map_err(|e| format!("agents results dir: {e}"))?;
        pico_store::fsutil::ensure_dir_700(&root.join("checkpoints"))
            .map_err(|e| format!("agents checkpoints dir: {e}"))?;
        Ok(Self {
            root,
            max_runs: max_runs.max(1),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn max_runs(&self) -> usize {
        self.max_runs
    }

    /// Validate a run id: `[A-Za-z0-9._-]{1,64}`, not `.` or `..`.
    pub fn validate_id(id: &str) -> Result<(), String> {
        if id.is_empty() || id.len() > MAX_RUN_ID_BYTES || id == "." || id == ".." {
            return Err(format!("invalid agent run id: {id:?}"));
        }
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(format!("invalid agent run id: {id:?}"));
        }
        Ok(())
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn result_path(&self, id: &str) -> PathBuf {
        self.root.join("results").join(format!("{id}.txt"))
    }

    fn checkpoint_path(&self, id: &str) -> PathBuf {
        self.root.join("checkpoints").join(format!("{id}.json"))
    }

    fn validate_record(record: &AgentRunRecord) -> Result<(), String> {
        Self::validate_id(&record.id)?;
        if record.name.trim().is_empty() {
            return Err("agent run name must not be empty".to_string());
        }
        if record.name.len() > MAX_AGENT_NAME_BYTES {
            return Err(format!(
                "agent run name exceeds {MAX_AGENT_NAME_BYTES} bytes"
            ));
        }
        if record.task_brief.len() > MAX_TASK_BRIEF_BYTES {
            return Err(format!(
                "agent run task brief exceeds {MAX_TASK_BRIEF_BYTES} bytes"
            ));
        }
        if record.owner.trim().is_empty() {
            return Err("agent run owner must not be empty".to_string());
        }
        if record.session.trim().is_empty() {
            return Err("agent run session must not be empty".to_string());
        }
        if let Some(request_id) = &record.request_id {
            if request_id.len() > MAX_REQUEST_ID_BYTES {
                return Err(format!(
                    "agent run request id exceeds {MAX_REQUEST_ID_BYTES} bytes"
                ));
            }
        }
        if let Some(reason) = &record.terminal_reason {
            if reason.len() > 512 {
                return Err("agent run terminal reason exceeds 512 bytes".to_string());
            }
        }
        if record.pending_steer.len() > MAX_STEER_MESSAGES {
            return Err(format!(
                "agent run has too many pending steer messages (max {MAX_STEER_MESSAGES})"
            ));
        }
        for message in &record.pending_steer {
            if message.text.is_empty() || message.text.len() > MAX_STEER_MESSAGE_BYTES {
                return Err("agent run pending steer message is invalid".to_string());
            }
        }
        if record.updated_at < record.created_at {
            return Err("agent run timestamps are decreasing".to_string());
        }
        Ok(())
    }

    fn read_record(&self, id: &str) -> Result<AgentRunRecord, String> {
        Self::validate_id(id)?;
        let path = self.record_path(id);
        let bytes = pico_store::fsutil::read_file_capped(&path, MAX_RUN_FILE_BYTES + 1)
            .map_err(|e| format!("agent run {id:?}: {e}"))?;
        if bytes.len() > MAX_RUN_FILE_BYTES {
            return Err(format!(
                "agent run file exceeds {MAX_RUN_FILE_BYTES} bytes: {id:?}"
            ));
        }
        let record: AgentRunRecord = serde_json::from_slice(&bytes)
            .map_err(|e| format!("agent run {id:?} is not valid JSON: {e}"))?;
        Self::validate_record(&record)?;
        if record.id != id {
            return Err(format!(
                "agent run file {id:?} contains mismatched id {:?}",
                record.id
            ));
        }
        Ok(record)
    }

    fn record_files(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut ids: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    return None;
                }
                let stem = path.file_stem().and_then(|s| s.to_str())?.to_string();
                Self::validate_id(&stem).ok().map(|_| stem)
            })
            .collect();
        ids.sort();
        ids
    }

    /// Persist a record atomically. Refuses new ids once the retention cap is
    /// reached; updates to existing ids are always allowed.
    pub fn put(&self, record: &AgentRunRecord) -> Result<(), String> {
        Self::validate_record(record)?;
        let path = self.record_path(&record.id);
        if !path.exists() && self.record_files().len() >= self.max_runs {
            return Err(format!(
                "agent run store is full: max {} runs",
                self.max_runs
            ));
        }
        let bytes = serde_json::to_vec(record).map_err(|e| format!("agent run encode: {e}"))?;
        if bytes.len() > MAX_RUN_FILE_BYTES {
            return Err(format!(
                "agent run record serializes to {} bytes, exceeding {MAX_RUN_FILE_BYTES}",
                bytes.len()
            ));
        }
        pico_store::fsutil::atomic_write(&path, &bytes).map_err(|e| format!("agent run write: {e}"))
    }

    pub fn get(&self, id: &str) -> Result<AgentRunRecord, String> {
        self.read_record(id)
    }

    /// List all valid records sorted by `updated_at` descending, then id.
    /// Corrupt or oversized files are skipped.
    pub fn list(&self) -> Vec<AgentRunRecord> {
        let mut records: Vec<AgentRunRecord> = self
            .record_files()
            .into_iter()
            .filter_map(|id| self.read_record(&id).ok())
            .collect();
        records.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        records
    }

    pub fn count(&self) -> usize {
        self.record_files().len()
    }

    /// Write a bounded result payload separately from the record.
    pub fn save_result(&self, id: &str, text: &str) -> Result<usize, String> {
        Self::validate_id(id)?;
        let bounded = pico_agent::turn::bound_tool_output(text, MAX_RESULT_BYTES);
        let bytes = bounded.as_bytes();
        pico_store::fsutil::atomic_write(&self.result_path(id), bytes)
            .map_err(|e| format!("agent run result write: {e}"))?;
        Ok(bytes.len())
    }

    /// Read a stored result, bounded to [`MAX_RESULT_BYTES`].
    pub fn load_result(&self, id: &str) -> Result<Option<String>, String> {
        Self::validate_id(id)?;
        let path = self.result_path(id);
        match pico_store::fsutil::read_file_capped(&path, MAX_RESULT_BYTES + 1) {
            Ok(bytes) => {
                let bytes = if bytes.len() > MAX_RESULT_BYTES {
                    bytes[..MAX_RESULT_BYTES].to_vec()
                } else {
                    bytes
                };
                String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|_| format!("agent run result {id:?} is not UTF-8"))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("agent run result {id:?}: {err}")),
        }
    }

    /// Write a bounded continuation checkpoint separately from the record.
    pub fn save_checkpoint(
        &self,
        id: &str,
        checkpoint: &SubAgentCheckpoint,
    ) -> Result<usize, String> {
        Self::validate_id(id)?;
        let bytes =
            serde_json::to_vec(checkpoint).map_err(|e| format!("agent checkpoint encode: {e}"))?;
        if bytes.len() > MAX_CHECKPOINT_BYTES {
            return Err(format!(
                "agent checkpoint serializes to {} bytes, exceeding {MAX_CHECKPOINT_BYTES}",
                bytes.len()
            ));
        }
        pico_store::fsutil::atomic_write(&self.checkpoint_path(id), &bytes)
            .map_err(|e| format!("agent checkpoint write: {e}"))?;
        Ok(bytes.len())
    }

    /// Load the last safe checkpoint, bounded to [`MAX_CHECKPOINT_BYTES`].
    pub fn load_checkpoint(&self, id: &str) -> Result<Option<SubAgentCheckpoint>, String> {
        Self::validate_id(id)?;
        match pico_store::fsutil::read_file_capped(
            &self.checkpoint_path(id),
            MAX_CHECKPOINT_BYTES + 1,
        ) {
            Ok(bytes) => {
                if bytes.len() > MAX_CHECKPOINT_BYTES {
                    return Err(format!(
                        "agent checkpoint exceeds {MAX_CHECKPOINT_BYTES} bytes: {id:?}"
                    ));
                }
                let checkpoint: SubAgentCheckpoint = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("agent checkpoint {id:?} is not valid JSON: {e}"))?;
                Ok(Some(checkpoint))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("agent checkpoint {id:?}: {err}")),
        }
    }

    /// Remove a record, its result file and its checkpoint.
    pub fn remove(&self, id: &str) -> Result<(), String> {
        Self::validate_id(id)?;
        for path in [
            self.record_path(id),
            self.result_path(id),
            self.checkpoint_path(id),
        ] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(format!("agent run remove {id:?}: {err}")),
            }
        }
        Ok(())
    }

    /// Delete the oldest terminal records until at most `target` remain or
    /// no terminal records are left. Active runs are never removed.
    pub fn prune_terminal(&self, target: usize) -> Result<usize, String> {
        let records = self.list();
        if records.len() <= target {
            return Ok(0);
        }
        let mut terminal: Vec<(u64, String)> = records
            .iter()
            .filter(|record| record.status.is_terminal())
            .map(|record| (record.updated_at, record.id.clone()))
            .collect();
        terminal.sort();
        let remove_count = records.len() - target;
        let mut removed = 0usize;
        for (_, id) in terminal.into_iter().take(remove_count) {
            self.remove(&id)?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Transition every non-terminal record to `interrupted` (restart
    /// recovery). A crashed process can never report false completion.
    pub fn recover_interrupted(&self) -> Result<Vec<AgentRunRecord>, String> {
        let now = now_unix();
        let mut recovered = Vec::new();
        for mut record in self.list() {
            if record.status.is_terminal() {
                continue;
            }
            record.status = AgentRunStatus::Interrupted;
            record.terminal_reason = Some("interrupted by restart".to_string());
            record.finished_at = Some(now.max(record.created_at));
            record.updated_at = now.max(record.created_at);
            record.attempts = record.attempts.saturating_add(1);
            self.put(&record)?;
            recovered.push(record);
        }
        recovered.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(recovered)
    }
}

struct ActiveRun {
    cancel: CancelToken,
    steer: SteerMailbox,
    done: Mutex<bool>,
    ready: Condvar,
}

impl ActiveRun {
    fn new() -> Self {
        Self {
            cancel: CancelToken::new(),
            steer: SteerMailbox::new(),
            done: Mutex::new(false),
            ready: Condvar::new(),
        }
    }

    fn finish(&self) {
        if let Ok(mut done) = self.done.lock() {
            *done = true;
            self.ready.notify_all();
        }
    }

    fn wait(&self, timeout: Duration) -> bool {
        let Ok(done) = self.done.lock() else {
            return true;
        };
        if *done {
            return true;
        }
        match self.ready.wait_timeout(done, timeout) {
            Ok((guard, result)) => *guard || !result.timed_out(),
            Err(_) => true,
        }
    }
}

/// Non-blocking status observer callback for durable run transitions.
pub type AgentObserver = Arc<dyn Fn(&AgentRunRecord) + Send + Sync>;

/// Runtime manager for child agent runs. Cloning is not supported; share it
/// through `Arc`.
pub struct AgentRunManager {
    store: AgentRunStore,
    backend: Arc<dyn AgentRunBackend>,
    active: Mutex<HashMap<String, Arc<ActiveRun>>>,
    transitions: Mutex<()>,
    spawn_lock: Mutex<()>,
    counter: AtomicU64,
    timeout_secs: u64,
    observer: Mutex<Option<AgentObserver>>,
}

impl AgentRunManager {
    /// Build a manager over `store` and an injected backend.
    pub fn new(store: AgentRunStore, backend: Arc<dyn AgentRunBackend>) -> Self {
        Self {
            store,
            backend,
            active: Mutex::new(HashMap::new()),
            transitions: Mutex::new(()),
            spawn_lock: Mutex::new(()),
            counter: AtomicU64::new(0),
            timeout_secs: pico_agent::subagent::DEFAULT_SUBAGENT_MAX_TURNS as u64 * 45,
            observer: Mutex::new(None),
        }
    }

    /// Attach a non-blocking status observer (for example a coalescing
    /// Telegram outbox). It is called after durable state changes only.
    pub fn with_observer(mut self, observer: AgentObserver) -> Self {
        self.observer = Mutex::new(Some(observer));
        self
    }

    fn notify(&self, record: &AgentRunRecord) {
        let observer = self
            .observer
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().cloned());
        if let Some(observer) = observer {
            observer(record);
        }
    }

    /// Override the per-run wall-clock deadline in seconds.
    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs.max(1);
        self
    }

    /// Build a manager using the real sub-agent backend for `config`.
    pub fn open(config: &Config, paths: &RuntimePaths) -> Result<Self, String> {
        let store = AgentRunStore::new(&config.data_dir)?;
        let backend = Arc::new(crate::subagent_tool::RealAgentRunBackend::new(
            config.clone(),
            paths.clone(),
        ));
        Ok(Self::new(store, backend).with_timeout_secs(config.limits.turn_timeout_secs))
    }

    pub fn store(&self) -> &AgentRunStore {
        &self.store
    }

    /// Recover runs left non-terminal by a previous process.
    pub fn recover_on_start(&self) -> Result<usize, String> {
        let recovered = self.store.recover_interrupted()?;
        Ok(recovered.len())
    }

    fn new_id(&self) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("run-{:x}-{:x}-{:x}", now.as_secs(), now.subsec_nanos(), seq)
    }

    fn lock_active(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, HashMap<String, Arc<ActiveRun>>>, String> {
        self.active
            .lock()
            .map_err(|_| "agent run active table lock poisoned".to_string())
    }

    fn transition<F>(&self, id: &str, f: F) -> Result<AgentRunRecord, String>
    where
        F: FnOnce(&mut AgentRunRecord),
    {
        let _guard = self
            .transitions
            .lock()
            .map_err(|_| "agent run transition lock poisoned".to_string())?;
        let mut record = self.store.get(id)?;
        let before = record.status;
        f(&mut record);
        if record.status != before {
            record.updated_at = now_unix().max(record.created_at);
        }
        self.store.put(&record)?;
        Ok(record)
    }

    /// Spawn a child agent. Returns promptly with a `queued` record; the
    /// worker thread transitions it to `running` and then a terminal state.
    /// A duplicate `request_id` in the same owner/session returns the existing
    /// run without starting a second child.
    pub fn spawn(self: &Arc<Self>, request: SpawnRequest) -> Result<AgentRunRecord, String> {
        let name = request.name.trim();
        if name.is_empty() {
            return Err("agent name must not be empty".to_string());
        }
        let task = request.task.trim();
        if task.is_empty() {
            return Err("agent task must not be empty".to_string());
        }
        if task.len() > pico_agent::context::MAX_USER_INPUT_BYTES {
            return Err("agent task exceeds the user input limit".to_string());
        }
        if request.owner.trim().is_empty() || request.session.trim().is_empty() {
            return Err("agent run requires an owner and session".to_string());
        }
        let _spawn_guard = self
            .spawn_lock
            .lock()
            .map_err(|_| "agent run spawn lock poisoned".to_string())?;
        if let Some(request_id) = &request.request_id {
            if request_id.len() > MAX_REQUEST_ID_BYTES {
                return Err(format!("request id exceeds {MAX_REQUEST_ID_BYTES} bytes"));
            }
            if let Some(existing) = self.store.list().into_iter().find(|record| {
                record.owner == request.owner
                    && record.session == request.session
                    && record.request_id.as_deref() == Some(request_id.as_str())
            }) {
                return Ok(existing);
            }
        }
        if let Some(parent_id) = &request.parent_id {
            let parent = self
                .store
                .get(parent_id)
                .map_err(|_| format!("parent agent run {parent_id:?} not found"))?;
            if parent.owner != request.owner || parent.session != request.session {
                return Err("parent agent run is outside this owner/session scope".to_string());
            }
        }
        // Enforce retention by pruning oldest terminal records first.
        if self.store.count() >= self.store.max_runs() {
            self.store
                .prune_terminal(self.store.max_runs().saturating_sub(1))?;
        }
        let id = self.new_id();
        AgentRunStore::validate_id(&id)?;
        let now = now_unix();
        let record = AgentRunRecord {
            id: id.clone(),
            parent_id: request.parent_id.clone(),
            session: request.session.clone(),
            owner: request.owner.clone(),
            name: bound_utf8(name, MAX_AGENT_NAME_BYTES),
            task_brief: bound_utf8(task, MAX_TASK_BRIEF_BYTES),
            status: AgentRunStatus::Queued,
            created_at: now,
            started_at: None,
            updated_at: now,
            finished_at: None,
            turns: 0,
            tool_calls: 0,
            last_tool: None,
            terminal_reason: None,
            result_ref: None,
            result_bytes: 0,
            attempts: 0,
            request_id: request.request_id.clone(),
            pending_steer: Vec::new(),
            last_steer_seq: 0,
            checkpoint_ref: None,
            resumed: 0,
            spec: Some(request.spec.clone()),
        };
        self.store.put(&record)?;
        self.notify(&record);
        self.launch(&record, task.to_string(), request.spec, None, &[])?;
        Ok(record)
    }

    fn launch(
        self: &Arc<Self>,
        record: &AgentRunRecord,
        task: String,
        spec: SubAgentSpec,
        resume: Option<SubAgentCheckpoint>,
        seed_steer: &[SteerMessage],
    ) -> Result<(), String> {
        let id = record.id.clone();
        let active = Arc::new(ActiveRun::new());
        for message in seed_steer {
            let _ = active.steer.push(message.seq, &message.text);
        }
        {
            let mut map = self.lock_active()?;
            map.insert(id.clone(), Arc::clone(&active));
        }
        let manager = Arc::clone(self);
        let thread_id = id.clone();
        let job = AgentRunJob {
            run_id: id.clone(),
            name: record.name.clone(),
            task,
            spec,
            cancel: active.cancel.clone(),
            steer: active.steer.clone(),
            resume,
            timeout_secs: self.timeout_secs,
            progress: {
                let manager = Arc::clone(self);
                let id = id.clone();
                Arc::new(move |progress: AgentProgress| {
                    let _ = manager.record_progress(&id, progress);
                })
            },
            on_checkpoint: {
                let manager = Arc::clone(self);
                let id = id.clone();
                Arc::new(move |checkpoint: SubAgentCheckpoint| {
                    let _ = manager.record_checkpoint(&id, &checkpoint);
                })
            },
            on_steer_applied: {
                let manager = Arc::clone(self);
                let id = id.clone();
                Arc::new(move |seq: u64| {
                    let _ = manager.record_steer_applied(&id, seq);
                })
            },
        };
        let thread_name: String = format!("picochili-agent-{thread_id}")
            .chars()
            .take(32)
            .collect();
        let spawned = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || manager.run_worker_thread(&thread_id, job, active));
        if let Err(err) = spawned {
            let _ = self.lock_active().map(|mut map| map.remove(&id));
            let _ = self.transition(&id, |r| {
                r.status = AgentRunStatus::Failed;
                r.terminal_reason = Some(format!("cannot spawn agent thread: {err}"));
                r.finished_at = Some(now_unix());
            });
            return Err(format!("cannot spawn agent thread: {err}"));
        }
        Ok(())
    }

    fn record_progress(&self, id: &str, progress: AgentProgress) -> Result<(), String> {
        let _guard = self
            .transitions
            .lock()
            .map_err(|_| "agent run transition lock poisoned".to_string())?;
        let mut record = self.store.get(id)?;
        if record.status.is_terminal() || record.status == AgentRunStatus::Queued {
            return Ok(());
        }
        let before_turns = record.turns;
        let before_tool_calls = record.tool_calls;
        record.turns = record.turns.max(progress.turns);
        record.tool_calls = record.tool_calls.max(progress.tool_calls);
        // A delayed duplicate event never regresses counters, tool activity
        // or a terminal status.
        if progress.last_tool.is_some()
            && progress.turns >= before_turns
            && progress.tool_calls >= before_tool_calls
        {
            record.last_tool = progress.last_tool;
        }
        record.status = if progress.blocked {
            AgentRunStatus::Blocked
        } else {
            AgentRunStatus::Running
        };
        record.updated_at = now_unix().max(record.created_at);
        self.store.put(&record)?;
        self.notify(&record);
        Ok(())
    }

    fn record_checkpoint(&self, id: &str, checkpoint: &SubAgentCheckpoint) -> Result<(), String> {
        let _guard = self
            .transitions
            .lock()
            .map_err(|_| "agent run transition lock poisoned".to_string())?;
        let mut record = self.store.get(id)?;
        self.store.save_checkpoint(id, checkpoint)?;
        record.checkpoint_ref = Some(format!("checkpoints/{id}.json"));
        record.turns = record.turns.max(checkpoint.turns);
        record.tool_calls = record.tool_calls.max(checkpoint.tool_calls);
        if checkpoint.last_tool.is_some() {
            record.last_tool = checkpoint.last_tool.clone();
        }
        if !record.status.is_terminal() {
            record.updated_at = now_unix().max(record.created_at);
        }
        self.store.put(&record)?;
        self.notify(&record);
        Ok(())
    }

    fn record_steer_applied(&self, id: &str, seq: u64) -> Result<(), String> {
        let _guard = self
            .transitions
            .lock()
            .map_err(|_| "agent run transition lock poisoned".to_string())?;
        let mut record = self.store.get(id)?;
        let before = record.pending_steer.len();
        record.pending_steer.retain(|message| message.seq != seq);
        if record.pending_steer.len() != before {
            if !record.status.is_terminal() {
                record.updated_at = now_unix().max(record.created_at);
            }
            self.store.put(&record)?;
            self.notify(&record);
        }
        Ok(())
    }

    /// Stop a run and every child descendant owned in the same session.
    /// Cancellation is propagated through each active run's cancel token;
    /// unrelated sessions/siblings are never touched.
    pub fn stop(&self, id: &str, owner: &str, session: &str) -> Result<AgentRunRecord, String> {
        let _guard = self
            .transitions
            .lock()
            .map_err(|_| "agent run transition lock poisoned".to_string())?;
        let target = self.get_scoped(id, owner, session)?;
        if target.status == AgentRunStatus::Cancelled {
            return Ok(target);
        }
        if target.status.is_terminal() {
            return Err(format!(
                "agent run {id:?} is already {} and cannot be stopped",
                target.status
            ));
        }
        // Collect the target plus transitive children in the same scope.
        let all = self.store.list();
        let mut ids = vec![id.to_string()];
        let mut index = 0usize;
        while index < ids.len() {
            let current = ids[index].clone();
            index += 1;
            for record in &all {
                if record.owner == owner
                    && record.session == session
                    && record.parent_id.as_deref() == Some(current.as_str())
                    && !ids.contains(&record.id)
                {
                    ids.push(record.id.clone());
                }
            }
        }
        let now = now_unix();
        let mut updated = target.clone();
        for run_id in &ids {
            let mut record = self.store.get(run_id)?;
            if record.status.is_terminal() {
                continue;
            }
            record.status = AgentRunStatus::Cancelled;
            record.terminal_reason = Some(if run_id == id {
                "stopped".to_string()
            } else {
                "cancelled by parent stop".to_string()
            });
            record.finished_at = Some(now.max(record.created_at));
            record.updated_at = now.max(record.created_at);
            self.store.put(&record)?;
            self.notify(&record);
            if run_id == id {
                updated = record;
            }
        }
        // Wake waiters and signal cancellation to owned active workers.
        let handles: Vec<(String, Arc<ActiveRun>)> = {
            let map = self.lock_active()?;
            ids.iter()
                .filter_map(|run_id| map.get(run_id).map(|h| (run_id.clone(), Arc::clone(h))))
                .collect()
        };
        for (run_id, active) in handles {
            active.cancel.cancel();
            if ids.first() == Some(&run_id) {
                // The target wakes immediately; descendants wake when their
                // worker observes cancellation and finalizes.
                active.finish();
            }
        }
        Ok(updated)
    }

    /// Persist a steering message once, then enqueue it for the next safe
    /// iteration of the active child. Steering is plain user content and can
    /// never grant extra tools or permissions.
    pub fn steer(
        &self,
        id: &str,
        owner: &str,
        session: &str,
        text: &str,
    ) -> Result<AgentRunRecord, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("steer message must not be empty".to_string());
        }
        if text.len() > MAX_STEER_MESSAGE_BYTES {
            return Err(format!(
                "steer message exceeds {MAX_STEER_MESSAGE_BYTES} bytes"
            ));
        }
        let _guard = self
            .transitions
            .lock()
            .map_err(|_| "agent run transition lock poisoned".to_string())?;
        let mut record = self.store.get(id)?;
        if record.owner != owner || record.session != session {
            return Err(format!("agent run {id:?} not found in this session"));
        }
        if record.status.is_terminal() {
            return Err(format!(
                "agent run {id:?} is {} and cannot be steered",
                record.status
            ));
        }
        if record.pending_steer.len() >= MAX_STEER_MESSAGES {
            return Err(format!(
                "steer queue is full (max {MAX_STEER_MESSAGES} pending messages)"
            ));
        }
        let seq = record.last_steer_seq.saturating_add(1);
        let message = SteerMessage {
            seq,
            text: text.to_string(),
        };
        record.pending_steer.push(message.clone());
        record.last_steer_seq = seq;
        record.updated_at = now_unix().max(record.created_at);
        self.store.put(&record)?;
        self.notify(&record);
        drop(_guard);
        let active = self.lock_active()?.get(id).cloned();
        if let Some(active) = active {
            let _ = active.steer.push(message.seq, &message.text);
        }
        Ok(record)
    }

    /// Resume an eligible terminal (or blocked) run from its explicit last
    /// safe checkpoint with a fresh bounded budget. Already completed tool
    /// calls in the checkpoint are never replayed; pending calls are marked
    /// as interrupted instead of being executed again.
    pub fn resume(
        self: &Arc<Self>,
        id: &str,
        owner: &str,
        session: &str,
    ) -> Result<AgentRunRecord, String> {
        let _spawn_guard = self
            .spawn_lock
            .lock()
            .map_err(|_| "agent run spawn lock poisoned".to_string())?;
        let checkpoint = {
            let _guard = self
                .transitions
                .lock()
                .map_err(|_| "agent run transition lock poisoned".to_string())?;
            let mut record = self.store.get(id)?;
            if record.owner != owner || record.session != session {
                return Err(format!("agent run {id:?} not found in this session"));
            }
            match record.status {
                AgentRunStatus::Queued | AgentRunStatus::Running => {
                    return Err(format!("agent run {id:?} is still {}", record.status))
                }
                AgentRunStatus::Completed => {
                    return Err(format!("agent run {id:?} is already completed"))
                }
                AgentRunStatus::Cancelled
                | AgentRunStatus::Failed
                | AgentRunStatus::Interrupted
                | AgentRunStatus::Blocked => {}
            }
            let Some(checkpoint) = self.store.load_checkpoint(id)? else {
                return Err(format!("agent run {id:?} has no checkpoint to resume from"));
            };
            let now = now_unix().max(record.created_at);
            record.status = AgentRunStatus::Queued;
            record.started_at = None;
            record.finished_at = None;
            record.terminal_reason = None;
            record.result_ref = None;
            record.result_bytes = 0;
            record.resumed = record.resumed.saturating_add(1);
            record.updated_at = now;
            self.store.put(&record)?;
            self.notify(&record);
            checkpoint
        };
        let record = self.store.get(id)?;
        let spec = record.spec.clone().unwrap_or_else(|| {
            SubAgentSpec::new(record.name.clone(), String::new())
                .with_max_turns(pico_agent::subagent::DEFAULT_SUBAGENT_MAX_TURNS)
        });
        let seed_steer = record.pending_steer.clone();
        if let Err(err) = self.launch(
            &record,
            record.task_brief.clone(),
            spec,
            Some(checkpoint),
            &seed_steer,
        ) {
            let _ = self.transition(id, |r| {
                r.status = AgentRunStatus::Failed;
                r.terminal_reason = Some(err.clone());
                r.finished_at = Some(now_unix());
            });
            return Err(err);
        }
        Ok(record)
    }

    fn run_worker_thread(&self, id: &str, job: AgentRunJob, active: Arc<ActiveRun>) {
        // A stop requested while queued wins before any backend work begins.
        let start = match self.store.get(id) {
            Ok(record) => record,
            Err(_) => {
                active.finish();
                return;
            }
        };
        if start.status.is_terminal() || job.cancel.is_cancelled() {
            let _ = self.finalize(
                id,
                AgentRunOutcome {
                    status: AgentRunStatus::Cancelled,
                    summary: String::new(),
                    turns: start.turns,
                    tool_calls: start.tool_calls,
                    last_tool: start.last_tool.clone(),
                    terminal_reason: Some("cancelled".to_string()),
                },
            );
            self.finish_active(id, &active);
            return;
        }
        if let Ok(record) = self.transition(id, |r| {
            if r.status == AgentRunStatus::Queued {
                r.status = AgentRunStatus::Running;
                r.started_at = Some(now_unix().max(r.created_at));
            }
        }) {
            if record.status == AgentRunStatus::Running {
                self.notify(&record);
            }
        }
        let backend = Arc::clone(&self.backend);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| backend.run(job)))
            .unwrap_or_else(|_| AgentRunOutcome {
                status: AgentRunStatus::Failed,
                summary: String::new(),
                turns: 0,
                tool_calls: 0,
                last_tool: None,
                terminal_reason: Some("agent worker panicked".to_string()),
            });
        let _ = self.finalize(id, outcome);
        self.finish_active(id, &active);
    }

    fn finish_active(&self, id: &str, active: &Arc<ActiveRun>) {
        if let Ok(mut map) = self.lock_active() {
            map.remove(id);
        }
        active.finish();
    }

    fn finalize(&self, id: &str, outcome: AgentRunOutcome) -> Result<(), String> {
        let _guard = self
            .transitions
            .lock()
            .map_err(|_| "agent run transition lock poisoned".to_string())?;
        let mut record = self.store.get(id)?;
        // A terminal record (for example stopped by the user) is never
        // overwritten by a late or duplicate completion event.
        if record.status.is_terminal() {
            return Ok(());
        }
        let status = if outcome.status.is_terminal() {
            outcome.status
        } else {
            AgentRunStatus::Failed
        };
        let mut result_ref = None;
        let mut result_bytes = 0usize;
        if !outcome.summary.is_empty() {
            result_bytes = self.store.save_result(id, &outcome.summary)?;
            result_ref = Some(format!("results/{id}.txt"));
        }
        let now = now_unix().max(record.created_at);
        record.status = status;
        record.turns = record.turns.max(outcome.turns);
        record.tool_calls = record.tool_calls.max(outcome.tool_calls);
        if outcome.last_tool.is_some() {
            record.last_tool = outcome.last_tool;
        }
        record.terminal_reason = outcome.terminal_reason;
        record.result_ref = result_ref;
        record.result_bytes = result_bytes;
        record.finished_at = Some(now);
        record.updated_at = now;
        record.attempts = record.attempts.saturating_add(1);
        self.store.put(&record)?;
        self.notify(&record);
        Ok(())
    }

    /// List runs filtered by owner (required) and optional session, paginated.
    pub fn list(&self, query: &AgentListQuery) -> Result<Vec<AgentRunRecord>, String> {
        if query.owner.trim().is_empty() {
            return Err("agent list requires an owner".to_string());
        }
        let limit = query.limit.clamp(1, MAX_LIST_PAGE);
        let records = self
            .store
            .list()
            .into_iter()
            .filter(|record| record.owner == query.owner)
            .filter(|record| {
                query
                    .session
                    .as_deref()
                    .is_none_or(|session| record.session == session)
            })
            .skip(query.offset)
            .take(limit)
            .collect();
        Ok(records)
    }

    /// Fetch a run by id without scope filtering (backend service use).
    pub fn get(&self, id: &str) -> Result<AgentRunRecord, String> {
        self.store.get(id)
    }

    /// Fetch a run only when it belongs to the caller's owner/session scope.
    pub fn get_scoped(
        &self,
        id: &str,
        owner: &str,
        session: &str,
    ) -> Result<AgentRunRecord, String> {
        let record = self.store.get(id)?;
        if record.owner != owner || record.session != session {
            return Err(format!("agent run {id:?} not found in this session"));
        }
        Ok(record)
    }

    /// Fetch a run only when it belongs to the caller's owner (used by the
    /// Web UI, which has no single session selector).
    pub fn get_owned(&self, id: &str, owner: &str) -> Result<AgentRunRecord, String> {
        let record = self.store.get(id)?;
        if record.owner != owner {
            return Err(format!("agent run {id:?} not found for this owner"));
        }
        Ok(record)
    }

    /// Read the bounded, separately stored result for a scoped run.
    pub fn result_scoped(&self, id: &str, owner: &str, session: &str) -> Result<String, String> {
        let record = self.get_scoped(id, owner, session)?;
        if record.result_ref.is_none() {
            return match record.status {
                AgentRunStatus::Completed => Ok(String::new()),
                _ => Err(format!(
                    "agent run {id:?} has no result (status {})",
                    record.status
                )),
            };
        }
        self.store
            .load_result(id)?
            .ok_or_else(|| format!("agent run {id:?} result is missing"))
    }

    /// Block without busy polling until `id` reaches a terminal state or
    /// `timeout` elapses.
    pub fn wait(&self, id: &str, timeout: Duration) -> Result<AgentRunRecord, String> {
        let active = self.lock_active()?.get(id).cloned();
        if let Some(active) = active {
            if !active.wait(timeout) {
                return Err(format!("timed out waiting for agent run {id}"));
            }
        } else {
            let record = self.store.get(id)?;
            if !record.status.is_terminal() {
                return Err(format!("agent run {id} is not active in this process"));
            }
            return Ok(record);
        }
        self.store.get(id)
    }
}

/// Compact one-line status for a child run (bounded, no transcript).
pub fn format_agent_summary(record: &AgentRunRecord, now: u64) -> String {
    let mut line = format!(
        "{} {} status={} elapsed={}s turns={} tools={}",
        record.id,
        record.name,
        record.status,
        record.elapsed_secs(now),
        record.turns,
        record.tool_calls
    );
    if let Some(parent) = &record.parent_id {
        line.push_str(&format!(" parent={}", bound_utf8(parent, 64)));
    }
    if let Some(tool) = &record.last_tool {
        line.push_str(&format!(" last={}", bound_utf8(tool, 32)));
    }
    if let Some(reason) = &record.terminal_reason {
        line.push_str(&format!(" reason={}", bound_utf8(reason, 120)));
    }
    if let Some(result_ref) = &record.result_ref {
        line.push_str(&format!(
            " result={} ({}B)",
            bound_utf8(result_ref, 64),
            record.result_bytes
        ));
    }
    bound_utf8(&line, MAX_AGENT_SUMMARY_BYTES)
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Detailed compact view for `/agents show`: metadata and artifact
/// references only, never raw reasoning or a full transcript.
pub fn format_agent_detail(record: &AgentRunRecord, now: u64) -> String {
    let task = bound_utf8(&single_line(&record.task_brief), MAX_AGENT_BRIEF_LINE_BYTES);
    let mut lines = vec![
        format!("id: {}", record.id),
        format!("name: {}", record.name),
        format!("status: {}", record.status),
        format!("session: {}", record.session),
        format!("owner: {}", record.owner),
        format!(
            "elapsed: {}s turns={} tools={}",
            record.elapsed_secs(now),
            record.turns,
            record.tool_calls
        ),
        format!("task: {task}"),
    ];
    if let Some(parent) = &record.parent_id {
        lines.push(format!("parent: {parent}"));
    }
    if let Some(tool) = &record.last_tool {
        lines.push(format!("last_tool: {}", bound_utf8(tool, 64)));
    }
    if let Some(reason) = &record.terminal_reason {
        lines.push(format!("terminal_reason: {}", bound_utf8(reason, 240)));
    }
    if let Some(result_ref) = &record.result_ref {
        lines.push(format!(
            "result_ref: {} ({} bytes)",
            result_ref, record.result_bytes
        ));
    }
    if let Some(checkpoint_ref) = &record.checkpoint_ref {
        lines.push(format!(
            "checkpoint_ref: {} (resumed={})",
            checkpoint_ref, record.resumed
        ));
    }
    lines.push(format!(
        "pending_steer: {} attempts={} updated_at={}",
        record.pending_steer.len(),
        record.attempts,
        record.updated_at
    ));
    lines.join("\n")
}

/// Backend-agnostic text control used by Telegram `/agents`, the TUI and any
/// other chat surface. Every operation is scoped to `owner` + `session`.
pub fn handle_agents_command_text(
    manager: &Arc<AgentRunManager>,
    owner: &str,
    session: &str,
    command: &AgentsCommand,
) -> String {
    let now = now_unix();
    match command {
        AgentsCommand::List { offset } => {
            let query = AgentListQuery {
                owner: owner.to_string(),
                session: Some(session.to_string()),
                offset: *offset,
                limit: DEFAULT_LIST_PAGE,
            };
            match manager.list(&query) {
                Ok(records) if records.is_empty() => "no child agents in this session".to_string(),
                Ok(records) => {
                    let mut lines = vec![format!(
                        "agents ({} shown, offset {}):",
                        records.len(),
                        offset
                    )];
                    for record in records {
                        lines.push(format_agent_summary(&record, now));
                    }
                    lines.join("\n")
                }
                Err(err) => format!("agents error: {err}"),
            }
        }
        AgentsCommand::Show { id } => match manager.get_scoped(id, owner, session) {
            Ok(record) => format_agent_detail(&record, now),
            Err(err) => format!("agents error: {err}"),
        },
        AgentsCommand::Stop { id } => match manager.stop(id, owner, session) {
            Ok(record) => format!(
                "stop requested for {}\n{}",
                record.id,
                format_agent_summary(&record, now)
            ),
            Err(err) => format!("agents error: {err}"),
        },
        AgentsCommand::Steer { id, message } => match manager.steer(id, owner, session, message) {
            Ok(record) => format!(
                "steer queued for {} (pending={})\n{}",
                record.id,
                record.pending_steer.len(),
                format_agent_summary(&record, now)
            ),
            Err(err) => format!("agents error: {err}"),
        },
        AgentsCommand::Resume { id } => match manager.resume(id, owner, session) {
            Ok(record) => format!(
                "resume started for {}\n{}",
                record.id,
                format_agent_summary(&record, now)
            ),
            Err(err) => format!("agents error: {err}"),
        },
        AgentsCommand::Help => {
            "usage: /agents [list [offset]|show ID|stop ID|steer ID message|resume ID]".to_string()
        }
        AgentsCommand::Invalid { reason } => reason.clone(),
    }
}

/// Tool specification for the lifecycle `agents` tool.
pub fn agents_tool_spec() -> ToolSpec {
    ToolSpec::new(
        "agents",
        "Manage non-blocking child agent runs by ID: spawn, list, status, wait, result, stop, steer or resume.",
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "spawn",
                        "list",
                        "status",
                        "wait",
                        "result",
                        "stop",
                        "steer",
                        "resume",
                        "continue"
                    ],
                    "description": "Lifecycle operation"
                },
                "task": {"type": "string", "description": "Task brief (spawn)"},
                "name": {"type": "string", "description": "Optional child name (spawn)"},
                "request_id": {"type": "string", "description": "Optional idempotency key (spawn)"},
                "id": {"type": "string", "description": "Child run id"},
                "message": {"type": "string", "description": "Steering message (steer)"},
                "offset": {"type": "integer", "minimum": 0, "description": "List page offset"},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIST_PAGE, "description": "List page size"},
                "timeout_secs": {"type": "integer", "minimum": 1, "maximum": MAX_WAIT_SECS, "description": "Wait timeout"}
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentsArgs {
    action: String,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

fn now_for_record() -> u64 {
    now_unix()
}

fn record_json(record: &AgentRunRecord, now: u64) -> Value {
    json!({
        "id": record.id,
        "parent_id": record.parent_id,
        "session": record.session,
        "owner": record.owner,
        "name": record.name,
        "task_brief": record.task_brief,
        "status": record.status.as_str(),
        "created_at": record.created_at,
        "started_at": record.started_at,
        "updated_at": record.updated_at,
        "finished_at": record.finished_at,
        "elapsed_secs": record.elapsed_secs(now),
        "turns": record.turns,
        "tool_calls": record.tool_calls,
        "last_tool": record.last_tool,
        "terminal_reason": record.terminal_reason,
        "result_ref": record.result_ref,
        "result_bytes": record.result_bytes,
        "attempts": record.attempts,
        "resumed": record.resumed,
        "checkpoint_ref": record.checkpoint_ref,
        "pending_steer": record.pending_steer.len(),
    })
}

/// Execute the model-facing `agents` tool against `manager`, scoped to the
/// caller's owner and session.
pub fn execute_agents_tool(
    manager: &Arc<AgentRunManager>,
    owner: &str,
    session: &str,
    spec: &SubAgentSpec,
    arguments_json: &str,
) -> ToolOutcome {
    if arguments_json.len() > pico_tools::schema::MAX_ARGS_BYTES {
        return ToolOutcome::Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            arguments_json.len(),
            pico_tools::schema::MAX_ARGS_BYTES
        ));
    }
    let args: AgentsArgs = match serde_json::from_str(arguments_json) {
        Ok(args) => args,
        Err(err) => return ToolOutcome::Err(format!("invalid agents arguments: {err}")),
    };
    let now = now_for_record();
    match args.action.as_str() {
        "spawn" => {
            let Some(task) = args.task else {
                return ToolOutcome::Err("agents spawn requires `task`".to_string());
            };
            let name = args.name.unwrap_or_else(|| "subagent".to_string());
            let mut child_spec = spec.clone();
            child_spec.name = name.clone();
            let request = SpawnRequest {
                name,
                task,
                session: session.to_string(),
                owner: owner.to_string(),
                parent_id: None,
                request_id: args.request_id,
                spec: child_spec,
            };
            match manager.spawn(request) {
                Ok(record) => ToolOutcome::Ok(record_json(&record, now).to_string()),
                Err(message) => ToolOutcome::Err(message),
            }
        }
        "list" => {
            let query = AgentListQuery {
                owner: owner.to_string(),
                session: Some(session.to_string()),
                offset: args.offset.unwrap_or(0),
                limit: args.limit.unwrap_or(DEFAULT_LIST_PAGE),
            };
            match manager.list(&query) {
                Ok(records) => {
                    let agents: Vec<Value> = records
                        .iter()
                        .map(|record| record_json(record, now))
                        .collect();
                    ToolOutcome::Ok(json!({"agents": agents, "count": agents.len()}).to_string())
                }
                Err(message) => ToolOutcome::Err(message),
            }
        }
        "status" | "wait" | "result" => {
            let Some(id) = args.id else {
                return ToolOutcome::Err(format!("agents {} requires `id`", args.action));
            };
            match args.action.as_str() {
                "status" => match manager.get_scoped(&id, owner, session) {
                    Ok(record) => ToolOutcome::Ok(record_json(&record, now).to_string()),
                    Err(message) => ToolOutcome::Err(message),
                },
                "wait" => {
                    let secs = args
                        .timeout_secs
                        .unwrap_or(DEFAULT_WAIT_SECS)
                        .clamp(1, MAX_WAIT_SECS);
                    match manager.wait(&id, Duration::from_secs(secs)) {
                        Ok(record) => {
                            if record.owner != owner || record.session != session {
                                return ToolOutcome::Err(format!(
                                    "agent run {id:?} not found in this session"
                                ));
                            }
                            ToolOutcome::Ok(record_json(&record, now).to_string())
                        }
                        Err(message) => ToolOutcome::Err(message),
                    }
                }
                _ => match manager.result_scoped(&id, owner, session) {
                    Ok(result) => {
                        let status = manager
                            .get_scoped(&id, owner, session)
                            .map(|record| record.status.as_str())
                            .unwrap_or("unknown");
                        ToolOutcome::Ok(
                            json!({
                                "id": id,
                                "status": status,
                                "result": result,
                            })
                            .to_string(),
                        )
                    }
                    Err(message) => ToolOutcome::Err(message),
                },
            }
        }
        "stop" | "steer" | "resume" | "continue" => {
            let Some(id) = args.id else {
                return ToolOutcome::Err(format!("agents {} requires `id`", args.action));
            };
            match args.action.as_str() {
                "stop" => match manager.stop(&id, owner, session) {
                    Ok(record) => ToolOutcome::Ok(record_json(&record, now).to_string()),
                    Err(message) => ToolOutcome::Err(message),
                },
                "steer" => {
                    let Some(message) = args.message else {
                        return ToolOutcome::Err("agents steer requires `message`".to_string());
                    };
                    match manager.steer(&id, owner, session, &message) {
                        Ok(record) => ToolOutcome::Ok(record_json(&record, now).to_string()),
                        Err(message) => ToolOutcome::Err(message),
                    }
                }
                _ => match manager.resume(&id, owner, session) {
                    Ok(record) => ToolOutcome::Ok(record_json(&record, now).to_string()),
                    Err(message) => ToolOutcome::Err(message),
                },
            }
        }
        other => ToolOutcome::Err(format!("unknown agents action: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    struct GateBackend {
        release: Mutex<Option<Arc<Barrier>>>,
        runs: AtomicUsize,
        last_job: Mutex<Option<String>>,
    }

    impl GateBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                release: Mutex::new(None),
                runs: AtomicUsize::new(0),
                last_job: Mutex::new(None),
            })
        }

        fn with_barrier(barrier: Arc<Barrier>) -> Arc<Self> {
            Arc::new(Self {
                release: Mutex::new(Some(barrier)),
                runs: AtomicUsize::new(0),
                last_job: Mutex::new(None),
            })
        }
    }

    impl AgentRunBackend for GateBackend {
        fn run(&self, job: AgentRunJob) -> AgentRunOutcome {
            self.runs.fetch_add(1, Ordering::SeqCst);
            *self.last_job.lock().unwrap() = Some(job.run_id.clone());
            (job.progress)(AgentProgress {
                turns: 1,
                tool_calls: 2,
                last_tool: Some("read_file".to_string()),
                blocked: false,
            });
            if let Some(barrier) = self.release.lock().unwrap().clone() {
                barrier.wait();
            } else if job.cancel.is_cancelled() {
                return AgentRunOutcome {
                    status: AgentRunStatus::Cancelled,
                    summary: "partial".to_string(),
                    turns: 1,
                    tool_calls: 2,
                    last_tool: None,
                    terminal_reason: Some("cancelled".to_string()),
                };
            }
            AgentRunOutcome {
                status: AgentRunStatus::Completed,
                summary: format!("done:{}", job.name),
                turns: 1,
                tool_calls: 2,
                last_tool: Some("read_file".to_string()),
                terminal_reason: None,
            }
        }
    }

    fn manager(root: &Path, backend: Arc<dyn AgentRunBackend>) -> Arc<AgentRunManager> {
        let store = AgentRunStore::new(root).unwrap();
        Arc::new(AgentRunManager::new(store, backend))
    }

    fn spec(name: &str) -> SubAgentSpec {
        SubAgentSpec::new(name, "system")
    }

    fn request(name: &str) -> SpawnRequest {
        SpawnRequest {
            name: name.to_string(),
            task: format!("task for {name}"),
            session: "sessions/a".to_string(),
            owner: "owner-1".to_string(),
            parent_id: None,
            request_id: None,
            spec: spec(name),
        }
    }

    #[test]
    fn spawn_returns_promptly_and_status_is_queryable() {
        let tmp = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let backend = GateBackend::with_barrier(barrier.clone());
        let manager = manager(tmp.path(), backend.clone());

        let record = manager.spawn(request("slow")).unwrap();
        assert!(record.id.starts_with("run-"));
        assert_eq!(record.status, AgentRunStatus::Queued);

        // Record is durable before the child finishes.
        let stored = manager
            .get_scoped(&record.id, "owner-1", "sessions/a")
            .unwrap();
        assert!(!stored.status.is_terminal());

        barrier.wait();
        let done = manager.wait(&record.id, Duration::from_secs(5)).unwrap();
        assert_eq!(done.status, AgentRunStatus::Completed);
        assert_eq!(done.turns, 1);
        assert_eq!(done.tool_calls, 2);
        assert_eq!(done.last_tool.as_deref(), Some("read_file"));
        assert_eq!(done.attempts, 1);
        assert!(done.result_ref.is_some());
        assert!(done.result_bytes > 0);
        assert_eq!(
            manager
                .result_scoped(&record.id, "owner-1", "sessions/a")
                .unwrap(),
            "done:slow"
        );
        // Results are stored separately from the record.
        let record_path = tmp
            .path()
            .join(AGENTS_DIR_NAME)
            .join(format!("{}.json", record.id));
        let raw = std::fs::read_to_string(&record_path).unwrap();
        assert!(!raw.contains("done:slow"));
        assert!(raw.contains("\"result_ref\":\"results/"));
        let result_path = tmp
            .path()
            .join(AGENTS_DIR_NAME)
            .join("results")
            .join(format!("{}.txt", record.id));
        assert_eq!(std::fs::read_to_string(&result_path).unwrap(), "done:slow");
        assert_eq!(
            manager
                .list(&AgentListQuery::new("owner-1", None))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn wait_before_completion_blocks_until_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let backend = GateBackend::with_barrier(barrier.clone());
        let manager = manager(tmp.path(), backend);
        let record = manager.spawn(request("wait")).unwrap();
        let waiter = {
            let manager = Arc::clone(&manager);
            let id = record.id.clone();
            std::thread::spawn(move || manager.wait(&id, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(30));
        assert!(!waiter.is_finished());
        barrier.wait();
        let done = waiter.join().unwrap().unwrap();
        assert_eq!(done.status, AgentRunStatus::Completed);
    }

    #[test]
    fn restart_turns_in_flight_into_interrupted_never_completed() {
        let tmp = tempfile::tempdir().unwrap();
        let now = now_unix();
        let store = AgentRunStore::new(tmp.path()).unwrap();
        for (id, status, parent) in [
            ("run-a", AgentRunStatus::Queued, None),
            ("run-b", AgentRunStatus::Running, None),
            ("run-c", AgentRunStatus::Blocked, None),
            ("run-d", AgentRunStatus::Completed, None),
            ("run-child", AgentRunStatus::Running, Some("run-b")),
        ] {
            store
                .put(&AgentRunRecord {
                    id: id.to_string(),
                    parent_id: parent.map(str::to_string),
                    session: "sessions/a".to_string(),
                    owner: "owner-1".to_string(),
                    name: "worker".to_string(),
                    task_brief: "task".to_string(),
                    status,
                    created_at: now,
                    started_at: Some(now),
                    updated_at: now,
                    finished_at: if status.is_terminal() {
                        Some(now)
                    } else {
                        None
                    },
                    turns: 0,
                    tool_calls: 0,
                    last_tool: None,
                    terminal_reason: None,
                    result_ref: None,
                    result_bytes: 0,
                    attempts: 0,
                    request_id: None,
                    pending_steer: Vec::new(),
                    last_steer_seq: 0,
                    checkpoint_ref: None,
                    resumed: 0,
                    spec: None,
                })
                .unwrap();
        }
        let manager = manager(tmp.path(), GateBackend::new());
        assert_eq!(manager.recover_on_start().unwrap(), 4);
        for id in ["run-a", "run-b", "run-c", "run-child"] {
            let record = manager.get(id).unwrap();
            assert_eq!(record.status, AgentRunStatus::Interrupted, "{id}");
            assert_eq!(record.attempts, 1, "{id}");
            assert!(record.result_ref.is_none(), "{id}");
            assert!(record.finished_at.is_some(), "{id}");
        }
        assert_eq!(
            manager.get("run-d").unwrap().status,
            AgentRunStatus::Completed
        );
        assert_eq!(manager.recover_on_start().unwrap(), 0);
        assert_eq!(
            manager
                .list(&AgentListQuery::new("owner-1", None))
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn duplicate_request_id_returns_existing_run_and_runs_once() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = GateBackend::new();
        let manager = manager(tmp.path(), backend.clone());
        let mut req = request("dup");
        req.request_id = Some("req-1".to_string());
        let first = manager.spawn(req.clone()).unwrap();
        // Wait for the first run to complete, then repeat the same request.
        let done = manager.wait(&first.id, Duration::from_secs(5)).unwrap();
        assert_eq!(done.status, AgentRunStatus::Completed);
        let second = manager.spawn(req).unwrap();
        assert_eq!(second.id, first.id);
        assert_eq!(backend.runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn concurrent_duplicate_spawns_are_serialized() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = GateBackend::new();
        let manager = manager(tmp.path(), backend.clone());
        let threads = 4;
        let start = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for _ in 0..threads {
            let manager = Arc::clone(&manager);
            let start = Arc::clone(&start);
            handles.push(std::thread::spawn(move || {
                let mut req = request("concurrent");
                req.request_id = Some("same".to_string());
                start.wait();
                manager.spawn(req).unwrap()
            }));
        }
        let ids: Vec<String> = handles.into_iter().map(|h| h.join().unwrap().id).collect();
        assert!(ids.windows(2).all(|pair| pair[0] == pair[1]));
        let _ = manager.wait(&ids[0], Duration::from_secs(5)).unwrap();
        assert_eq!(backend.runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn scoped_listing_pagination_and_owner_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = GateBackend::new();
        let manager = manager(tmp.path(), backend);
        for (index, session, owner) in [
            (0, "sessions/a", "owner-1"),
            (1, "sessions/a", "owner-1"),
            (2, "sessions/b", "owner-1"),
            (3, "sessions/a", "owner-2"),
        ] {
            let mut req = request(&format!("w{index}"));
            req.session = session.to_string();
            req.owner = owner.to_string();
            let record = manager.spawn(req).unwrap();
            manager.wait(&record.id, Duration::from_secs(5)).unwrap();
        }
        let all_a = manager
            .list(&AgentListQuery {
                owner: "owner-1".to_string(),
                session: Some("sessions/a".to_string()),
                offset: 0,
                limit: MAX_LIST_PAGE,
            })
            .unwrap();
        assert_eq!(all_a.len(), 2);
        assert!(all_a
            .iter()
            .all(|r| r.owner == "owner-1" && r.session == "sessions/a"));

        let page = manager
            .list(&AgentListQuery {
                owner: "owner-1".to_string(),
                session: Some("sessions/a".to_string()),
                offset: 1,
                limit: 1,
            })
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, all_a[1].id);

        let clamped = manager
            .list(&AgentListQuery {
                owner: "owner-1".to_string(),
                session: None,
                offset: 0,
                limit: 100,
            })
            .unwrap();
        assert_eq!(clamped.len(), 3);
        assert!(clamped.iter().all(|r| r.owner == "owner-1"));

        // Cross-scope access is refused.
        assert!(manager
            .get_scoped(&all_a[0].id, "owner-2", "sessions/a")
            .is_err());
        assert!(manager
            .get_scoped(&all_a[0].id, "owner-1", "sessions/b")
            .is_err());
        assert!(manager
            .result_scoped(&all_a[0].id, "owner-1", "sessions/b")
            .is_err());
        // Bad ids are rejected without touching the filesystem.
        assert!(manager
            .get_scoped("../escape", "owner-1", "sessions/a")
            .is_err());
    }

    #[test]
    fn retention_prunes_oldest_terminal_runs_and_results() {
        let tmp = tempfile::tempdir().unwrap();
        let store = AgentRunStore::with_max_runs(tmp.path(), 3).unwrap();
        let now = now_unix();
        for (index, id) in ["run-old-1", "run-old-2", "run-newer"].iter().enumerate() {
            let mut record = AgentRunRecord {
                id: (*id).to_string(),
                parent_id: None,
                session: "sessions/a".to_string(),
                owner: "owner-1".to_string(),
                name: "worker".to_string(),
                task_brief: "task".to_string(),
                status: AgentRunStatus::Completed,
                created_at: now,
                started_at: Some(now),
                updated_at: now + index as u64 + 1,
                finished_at: Some(now + index as u64 + 1),
                turns: 0,
                tool_calls: 0,
                last_tool: None,
                terminal_reason: None,
                result_ref: None,
                result_bytes: 0,
                attempts: 1,
                request_id: None,
                pending_steer: Vec::new(),
                last_steer_seq: 0,
                checkpoint_ref: None,
                resumed: 0,
                spec: None,
            };
            if record.id == "run-newer" {
                record.updated_at = now + 1;
                record.finished_at = Some(now + 1);
            }
            record.created_at = now;
            store.put(&record).unwrap();
            if record.id == "run-old-1" {
                store.save_result(&record.id, "old result").unwrap();
            }
        }
        // Store straightforward: oldest terminal records are removed.
        let manager = Arc::new(AgentRunManager::new(store, GateBackend::new()));
        let mut recent_updated = manager.get("run-newer").unwrap();
        recent_updated.updated_at = now + 10;
        recent_updated.finished_at = Some(now + 10);
        manager.store().put(&recent_updated).unwrap();
        let record = manager.spawn(request("fresh")).unwrap();
        manager.wait(&record.id, Duration::from_secs(5)).unwrap();
        assert_eq!(manager.store().count(), 3);
        assert!(manager.get("run-old-1").is_err());
        assert!(manager.store().load_result("run-old-1").unwrap().is_none());
        assert!(manager.get("run-old-2").is_ok());
        assert!(manager.get("run-newer").is_ok());
        assert!(manager.get(&record.id).is_ok());
    }

    #[test]
    fn results_are_bounded_and_stored_separately() {
        let tmp = tempfile::tempdir().unwrap();
        let store = AgentRunStore::new(tmp.path()).unwrap();
        let big = "é".repeat(MAX_RESULT_BYTES);
        let bytes = store.save_result("run-big", &big).unwrap();
        assert!(bytes <= MAX_RESULT_BYTES);
        let read = store.load_result("run-big").unwrap().unwrap();
        assert!(read.len() <= MAX_RESULT_BYTES);
        assert!(read.contains("[truncated:"));
        assert!(!read.ends_with('é') || read.len() <= MAX_RESULT_BYTES);
        // Missing result is not an error at the store layer.
        assert!(store.load_result("run-missing").unwrap().is_none());
        // Invalid ids are refused.
        assert!(store.save_result("../x", "data").is_err());
        assert!(store.load_result("bad/id").is_err());
    }

    #[test]
    fn wait_times_out_without_polling_forever() {
        let tmp = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let backend = GateBackend::with_barrier(barrier.clone());
        let manager = manager(tmp.path(), backend);
        let record = manager.spawn(request("hang")).unwrap();
        let err = manager
            .wait(&record.id, Duration::from_millis(20))
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        // Release the worker so the test does not leak a blocked thread.
        barrier.wait();
        let done = manager.wait(&record.id, Duration::from_secs(5)).unwrap();
        assert_eq!(done.status, AgentRunStatus::Completed);
    }

    #[test]
    fn completed_subagent_maps_to_terminal_statuses() {
        let base = SubAgentResult {
            name: "w".to_string(),
            summary: "s".to_string(),
            turns: 2,
            tool_calls: 3,
            stopped: SubAgentStop::Completed,
        };
        let out = AgentRunOutcome::from_subagent(base.clone());
        assert_eq!(out.status, AgentRunStatus::Completed);
        assert!(out.terminal_reason.is_none());

        for (stop, expected, reason) in [
            (
                SubAgentStop::Cancelled,
                AgentRunStatus::Cancelled,
                Some("cancelled"),
            ),
            (
                SubAgentStop::MaxTurns,
                AgentRunStatus::Failed,
                Some("max_turns"),
            ),
            (
                SubAgentStop::BudgetExhausted,
                AgentRunStatus::Failed,
                Some("budget_exhausted"),
            ),
            (
                SubAgentStop::Error("boom".to_string()),
                AgentRunStatus::Failed,
                Some("boom"),
            ),
        ] {
            let out = AgentRunOutcome::from_subagent(SubAgentResult {
                stopped: stop,
                ..base.clone()
            });
            assert_eq!(out.status, expected);
            assert_eq!(out.terminal_reason.as_deref(), reason);
        }
    }

    #[test]
    fn agents_tool_spawn_list_status_wait_result_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = GateBackend::new();
        let manager = manager(tmp.path(), backend);
        let spec = spec("worker");
        let spawn = execute_agents_tool(
            &manager,
            "owner-1",
            "sessions/a",
            &spec,
            r#"{"action":"spawn","name":"researcher","task":"read docs","request_id":"tool-1"}"#,
        );
        let ToolOutcome::Ok(text) = spawn else {
            panic!("spawn failed: {spawn:?}");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        let id = value["id"].as_str().unwrap().to_string();
        assert_eq!(value["name"], "researcher");
        assert_eq!(value["status"], "queued");

        let wait = execute_agents_tool(
            &manager,
            "owner-1",
            "sessions/a",
            &spec,
            &json!({"action":"wait","id":id,"timeout_secs":5}).to_string(),
        );
        let ToolOutcome::Ok(text) = wait else {
            panic!("wait failed: {wait:?}");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["status"], "completed");
        assert_eq!(value["turns"], 1);
        assert_eq!(value["tool_calls"], 2);

        let status = execute_agents_tool(
            &manager,
            "owner-1",
            "sessions/a",
            &spec,
            &json!({"action":"status","id":id}).to_string(),
        );
        let ToolOutcome::Ok(text) = status else {
            panic!("status failed: {status:?}");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["name"], "researcher");
        assert_eq!(value["status"], "completed");
        assert!(value.get("summary").is_none());

        let result = execute_agents_tool(
            &manager,
            "owner-1",
            "sessions/a",
            &spec,
            &json!({"action":"result","id":id}).to_string(),
        );
        let ToolOutcome::Ok(text) = result else {
            panic!("result failed: {result:?}");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["result"], "done:researcher");

        let list = execute_agents_tool(
            &manager,
            "owner-1",
            "sessions/a",
            &spec,
            r#"{"action":"list","limit":5}"#,
        );
        let ToolOutcome::Ok(text) = list else {
            panic!("list failed: {list:?}");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["count"], 1);
        assert_eq!(value["agents"][0]["id"], id);

        // Duplicate request id returns the same child.
        let dup = execute_agents_tool(
            &manager,
            "owner-1",
            "sessions/a",
            &spec,
            r#"{"action":"spawn","name":"researcher","task":"read docs","request_id":"tool-1"}"#,
        );
        let ToolOutcome::Ok(text) = dup else {
            panic!("duplicate spawn failed: {dup:?}");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["id"], id);

        // Other sessions/owners cannot see or fetch the child.
        assert!(matches!(
            execute_agents_tool(
                &manager,
                "owner-2",
                "sessions/a",
                &spec,
                &json!({"action":"status","id":id}).to_string()
            ),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_agents_tool(
                &manager,
                "owner-1",
                "sessions/a",
                &spec,
                r#"{"action":"spawn"}"#
            ),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_agents_tool(
                &manager,
                "owner-1",
                "sessions/a",
                &spec,
                r#"{"action":"nope"}"#
            ),
            ToolOutcome::Err(_)
        ));
    }

    fn wait_cancelled(token: &CancelToken, timeout: Duration) -> bool {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(timeout, token.cancelled())
                .await
                .is_ok()
        })
    }

    /// Fake backend whose behavior is selected by the child name.
    struct ControlBackend {
        timeouts: Mutex<Vec<u64>>,
        seen_resume: Mutex<Option<SubAgentCheckpoint>>,
        runs: AtomicUsize,
    }

    impl ControlBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                timeouts: Mutex::new(Vec::new()),
                seen_resume: Mutex::new(None),
                runs: AtomicUsize::new(0),
            })
        }
    }

    impl AgentRunBackend for ControlBackend {
        fn run(&self, job: AgentRunJob) -> AgentRunOutcome {
            self.runs.fetch_add(1, Ordering::SeqCst);
            self.timeouts.lock().unwrap().push(job.timeout_secs);
            if let Some(checkpoint) = job.resume.clone() {
                *self.seen_resume.lock().unwrap() = Some(checkpoint);
            }
            match job.name.as_str() {
                "observe" | "observe-child" => {
                    let cancelled = wait_cancelled(&job.cancel, Duration::from_secs(5));
                    AgentRunOutcome {
                        status: if cancelled {
                            AgentRunStatus::Cancelled
                        } else {
                            AgentRunStatus::Completed
                        },
                        summary: if cancelled {
                            "observed cancel".to_string()
                        } else {
                            "not cancelled".to_string()
                        },
                        turns: 0,
                        tool_calls: 0,
                        last_tool: None,
                        terminal_reason: cancelled.then(|| "cancelled".to_string()),
                    }
                }
                "late" => {
                    let _ = wait_cancelled(&job.cancel, Duration::from_secs(5));
                    std::thread::sleep(Duration::from_millis(40));
                    AgentRunOutcome {
                        status: AgentRunStatus::Completed,
                        summary: "late completion".to_string(),
                        turns: 1,
                        tool_calls: 0,
                        last_tool: None,
                        terminal_reason: None,
                    }
                }
                "steer-wait" => {
                    // Wait for a steering message to arrive, then deliver it
                    // like the real runner does at a safe boundary.
                    let deadline = std::time::Instant::now() + Duration::from_secs(2);
                    let mut messages = Vec::new();
                    while messages.is_empty() && std::time::Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                        messages = job.steer.drain();
                    }
                    for message in &messages {
                        (job.on_steer_applied)(message.seq);
                    }
                    let text: Vec<String> = messages.iter().map(|m| m.text.clone()).collect();
                    AgentRunOutcome {
                        status: AgentRunStatus::Completed,
                        summary: format!("steered:{}", text.join("|")),
                        turns: 1,
                        tool_calls: 0,
                        last_tool: None,
                        terminal_reason: None,
                    }
                }
                "checkpoint" => {
                    let checkpoint = SubAgentCheckpoint {
                        messages: vec![
                            json!({"role": "system", "content": "sys"}),
                            json!({"role": "user", "content": "task"}),
                        ],
                        turns: 1,
                        tool_calls: 0,
                        pending_calls: Vec::new(),
                        delivered_steer_seq: 0,
                        resumed: 0,
                        last_tool: None,
                    };
                    (job.on_checkpoint)(checkpoint);
                    AgentRunOutcome {
                        status: AgentRunStatus::Completed,
                        summary: "checkpointed".to_string(),
                        turns: 1,
                        tool_calls: 0,
                        last_tool: None,
                        terminal_reason: None,
                    }
                }
                "resume" => AgentRunOutcome {
                    status: AgentRunStatus::Completed,
                    summary: format!(
                        "resumed:{}",
                        job.resume.as_ref().map(|cp| cp.messages.len()).unwrap_or(0)
                    ),
                    turns: job.resume.as_ref().map(|cp| cp.turns).unwrap_or(0) + 1,
                    tool_calls: 0,
                    last_tool: None,
                    terminal_reason: None,
                },
                "fail" => AgentRunOutcome {
                    status: AgentRunStatus::Failed,
                    summary: "partial result".to_string(),
                    turns: 1,
                    tool_calls: 1,
                    last_tool: Some("read_file".to_string()),
                    terminal_reason: Some("provider error: boom".to_string()),
                },
                _ => AgentRunOutcome {
                    status: AgentRunStatus::Completed,
                    summary: format!("done:{}", job.name),
                    turns: 1,
                    tool_calls: 0,
                    last_tool: None,
                    terminal_reason: None,
                },
            }
        }
    }

    fn control_manager(root: &Path) -> (Arc<AgentRunManager>, Arc<ControlBackend>) {
        let backend = ControlBackend::new();
        let store = AgentRunStore::new(root).unwrap();
        let manager = Arc::new(AgentRunManager::new(store, backend.clone()));
        (manager, backend)
    }

    fn named_request(name: &str, session: &str, owner: &str) -> SpawnRequest {
        let mut req = request(name);
        req.session = session.to_string();
        req.owner = owner.to_string();
        req
    }

    #[test]
    fn stop_propagates_parent_to_children_without_touching_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let (manager, _) = control_manager(tmp.path());
        let parent = manager
            .spawn(named_request("observe", "sessions/a", "owner-1"))
            .unwrap();
        let mut child_req = named_request("observe-child", "sessions/a", "owner-1");
        child_req.parent_id = Some(parent.id.clone());
        let child = manager.spawn(child_req).unwrap();
        let sibling = manager
            .spawn(named_request("fast", "sessions/a", "owner-1"))
            .unwrap();
        let other_session = manager
            .spawn(named_request("fast", "sessions/b", "owner-1"))
            .unwrap();
        // Let children start.
        std::thread::sleep(Duration::from_millis(30));

        let stopped = manager.stop(&parent.id, "owner-1", "sessions/a").unwrap();
        assert_eq!(stopped.status, AgentRunStatus::Cancelled);
        assert_eq!(stopped.terminal_reason.as_deref(), Some("stopped"));

        let child_done = manager.wait(&child.id, Duration::from_secs(5)).unwrap();
        assert_eq!(child_done.status, AgentRunStatus::Cancelled);
        assert_eq!(
            child_done.terminal_reason.as_deref(),
            Some("cancelled by parent stop")
        );
        // Duplicate stop is idempotent.
        let again = manager.stop(&parent.id, "owner-1", "sessions/a").unwrap();
        assert_eq!(again.status, AgentRunStatus::Cancelled);

        let sibling_done = manager.wait(&sibling.id, Duration::from_secs(5)).unwrap();
        assert_eq!(sibling_done.status, AgentRunStatus::Completed);
        let other_done = manager
            .wait(&other_session.id, Duration::from_secs(5))
            .unwrap();
        assert_eq!(other_done.status, AgentRunStatus::Completed);

        // Scope checks: another owner/session cannot stop a run.
        assert!(manager.stop(&parent.id, "owner-2", "sessions/a").is_err());
        assert!(manager.stop(&parent.id, "owner-1", "sessions/b").is_err());
    }

    #[test]
    fn stop_terminal_run_is_rejected_and_late_completion_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let (manager, _) = control_manager(tmp.path());
        let completed = manager
            .spawn(named_request("fast", "sessions/a", "owner-1"))
            .unwrap();
        manager.wait(&completed.id, Duration::from_secs(5)).unwrap();
        assert!(manager
            .stop(&completed.id, "owner-1", "sessions/a")
            .is_err());

        let late = manager
            .spawn(named_request("late", "sessions/a", "owner-1"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let stopped = manager.stop(&late.id, "owner-1", "sessions/a").unwrap();
        assert_eq!(stopped.status, AgentRunStatus::Cancelled);
        // Wait for the backend to return its late Completed outcome.
        std::thread::sleep(Duration::from_millis(120));
        let record = manager.get(&late.id).unwrap();
        assert_eq!(
            record.status,
            AgentRunStatus::Cancelled,
            "late completion must not overwrite cancellation"
        );
        assert!(record.result_ref.is_none());
    }

    #[test]
    fn steer_is_persisted_once_delivered_and_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let (manager, _) = control_manager(tmp.path());
        let run = manager
            .spawn(named_request("steer-wait", "sessions/a", "owner-1"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let steered = manager
            .steer(&run.id, "owner-1", "sessions/a", "  check the logs  ")
            .unwrap();
        assert_eq!(steered.pending_steer.len(), 1);
        assert_eq!(steered.pending_steer[0].text, "check the logs");
        assert_eq!(steered.last_steer_seq, 1);
        let done = manager.wait(&run.id, Duration::from_secs(5)).unwrap();
        assert_eq!(done.status, AgentRunStatus::Completed);
        assert_eq!(
            manager
                .result_scoped(&run.id, "owner-1", "sessions/a")
                .unwrap(),
            "steered:check the logs"
        );
        assert!(
            done.pending_steer.is_empty(),
            "steer must be acknowledged once"
        );
        // Steering a terminal run or with wrong scope/message is rejected.
        assert!(manager
            .steer(&run.id, "owner-1", "sessions/a", "too late")
            .is_err());
        assert!(manager
            .steer(&run.id, "owner-1", "sessions/b", "wrong scope")
            .is_err());
        let active = manager
            .spawn(named_request("observe", "sessions/a", "owner-1"))
            .unwrap();
        assert!(manager
            .steer(&active.id, "owner-1", "sessions/a", "   ")
            .is_err());
        assert!(manager
            .steer(
                &active.id,
                "owner-1",
                "sessions/a",
                &"x".repeat(MAX_STEER_MESSAGE_BYTES + 1)
            )
            .is_err());
        let _ = manager.stop(&active.id, "owner-1", "sessions/a");
        let _ = manager.wait(&active.id, Duration::from_secs(5));
    }

    #[test]
    fn resume_requires_checkpoint_and_runs_with_fresh_backend_job() {
        let tmp = tempfile::tempdir().unwrap();
        let now = now_unix();
        let store = AgentRunStore::new(tmp.path()).unwrap();
        let checkpoint = SubAgentCheckpoint {
            messages: vec![
                json!({"role": "system", "content": "sys"}),
                json!({"role": "user", "content": "task"}),
                json!({"role": "assistant", "content": "partial"}),
            ],
            turns: 2,
            tool_calls: 1,
            pending_calls: Vec::new(),
            delivered_steer_seq: 0,
            resumed: 0,
            last_tool: Some("read_file".to_string()),
        };
        store.save_checkpoint("run-cp", &checkpoint).unwrap();
        store
            .put(&AgentRunRecord {
                id: "run-cp".to_string(),
                parent_id: None,
                session: "sessions/a".to_string(),
                owner: "owner-1".to_string(),
                name: "resume".to_string(),
                task_brief: "task".to_string(),
                status: AgentRunStatus::Cancelled,
                created_at: now,
                started_at: Some(now),
                updated_at: now,
                finished_at: Some(now),
                turns: 2,
                tool_calls: 1,
                last_tool: Some("read_file".to_string()),
                terminal_reason: Some("stopped".to_string()),
                result_ref: None,
                result_bytes: 0,
                attempts: 1,
                request_id: None,
                pending_steer: Vec::new(),
                last_steer_seq: 0,
                checkpoint_ref: Some("checkpoints/run-cp.json".to_string()),
                resumed: 0,
                spec: Some(spec("resume")),
            })
            .unwrap();
        // A run without a checkpoint cannot be resumed.
        store
            .put(&AgentRunRecord {
                id: "run-nocp".to_string(),
                parent_id: None,
                session: "sessions/a".to_string(),
                owner: "owner-1".to_string(),
                name: "resume".to_string(),
                task_brief: "task".to_string(),
                status: AgentRunStatus::Cancelled,
                created_at: now,
                started_at: Some(now),
                updated_at: now,
                finished_at: Some(now),
                turns: 0,
                tool_calls: 0,
                last_tool: None,
                terminal_reason: Some("stopped".to_string()),
                result_ref: None,
                result_bytes: 0,
                attempts: 1,
                request_id: None,
                pending_steer: Vec::new(),
                last_steer_seq: 0,
                checkpoint_ref: None,
                resumed: 0,
                spec: Some(spec("resume")),
            })
            .unwrap();
        let backend = ControlBackend::new();
        let manager = Arc::new(AgentRunManager::new(store, backend.clone()));

        assert!(manager.resume("run-cp", "owner-2", "sessions/a").is_err());
        assert!(manager.resume("run-cp", "owner-1", "sessions/b").is_err());
        assert!(manager.resume("run-nocp", "owner-1", "sessions/a").is_err());
        let resumed = manager.resume("run-cp", "owner-1", "sessions/a").unwrap();
        assert_eq!(resumed.status, AgentRunStatus::Queued);
        assert_eq!(resumed.resumed, 1);
        let done = manager.wait("run-cp", Duration::from_secs(5)).unwrap();
        assert_eq!(done.status, AgentRunStatus::Completed);
        assert_eq!(done.resumed, 1);
        assert_eq!(
            manager
                .result_scoped("run-cp", "owner-1", "sessions/a")
                .unwrap(),
            "resumed:3"
        );
        let seen = backend.seen_resume.lock().unwrap().clone().unwrap();
        assert_eq!(seen.turns, 2);
        assert_eq!(seen.messages.len(), 3);
        assert_eq!(backend.runs.load(Ordering::SeqCst), 1);
        // Completed runs cannot be resumed again.
        assert!(manager.resume("run-cp", "owner-1", "sessions/a").is_err());

        // Manager timeout is forwarded to the backend job.
        let manager2 = Arc::new(
            AgentRunManager::new(AgentRunStore::new(tmp.path()).unwrap(), backend.clone())
                .with_timeout_secs(7),
        );
        let fast = manager2
            .spawn(named_request("fast", "sessions/a", "owner-1"))
            .unwrap();
        manager2.wait(&fast.id, Duration::from_secs(5)).unwrap();
        assert_eq!(*backend.timeouts.lock().unwrap().last().unwrap(), 7);
    }

    #[test]
    fn three_children_show_completed_failed_cancelled_and_no_transcript_leak() {
        let tmp = tempfile::tempdir().unwrap();
        let (manager, _) = control_manager(tmp.path());
        let done = manager
            .spawn(named_request("fast", "sessions/a", "owner-1"))
            .unwrap();
        let failed = manager
            .spawn(named_request("fail", "sessions/a", "owner-1"))
            .unwrap();
        let cancelled = manager
            .spawn(named_request("observe", "sessions/a", "owner-1"))
            .unwrap();
        let other = manager
            .spawn(named_request("fast", "sessions/b", "owner-1"))
            .unwrap();
        manager.wait(&done.id, Duration::from_secs(5)).unwrap();
        manager.wait(&failed.id, Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        manager
            .stop(&cancelled.id, "owner-1", "sessions/a")
            .unwrap();
        manager.wait(&cancelled.id, Duration::from_secs(5)).unwrap();
        manager.wait(&other.id, Duration::from_secs(5)).unwrap();

        let text = handle_agents_command_text(
            &manager,
            "owner-1",
            "sessions/a",
            &AgentsCommand::List { offset: 0 },
        );
        assert!(text.contains(&done.id), "{text}");
        assert!(text.contains(&failed.id), "{text}");
        assert!(text.contains(&cancelled.id), "{text}");
        assert!(
            !text.contains(&other.id),
            "other session must be hidden: {text}"
        );
        assert!(text.contains("status=completed"), "{text}");
        assert!(text.contains("status=failed"), "{text}");
        assert!(text.contains("status=cancelled"), "{text}");
        assert!(text.contains("reason=provider error: boom"), "{text}");

        let show = handle_agents_command_text(
            &manager,
            "owner-1",
            "sessions/a",
            &AgentsCommand::Show {
                id: done.id.clone(),
            },
        );
        assert!(show.contains("result_ref: results/"), "{show}");
        // The compact view never contains the full result/transcript body.
        assert!(!show.contains("done:fast"), "{show}");
        assert!(!show.contains("partial result"), "{show}");
        // Cross-session show is refused.
        let denied = handle_agents_command_text(
            &manager,
            "owner-1",
            "sessions/a",
            &AgentsCommand::Show {
                id: other.id.clone(),
            },
        );
        assert!(denied.contains("agents error"), "{denied}");
        assert!(!denied.contains("done:fast"), "{denied}");
        // Help and invalid usage are bounded static text.
        assert!(handle_agents_command_text(
            &manager,
            "owner-1",
            "sessions/a",
            &AgentsCommand::Help
        )
        .contains("/agents"));
        assert_eq!(
            handle_agents_command_text(
                &manager,
                "owner-1",
                "sessions/a",
                &AgentsCommand::Invalid {
                    reason: "usage: /agents stop <run-id>".to_string()
                }
            ),
            "usage: /agents stop <run-id>"
        );
    }

    #[test]
    fn delayed_and_duplicate_updates_are_idempotent_and_observer_coalesces() {
        let tmp = tempfile::tempdir().unwrap();
        let observed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&observed);
        let backend = ControlBackend::new();
        let manager = Arc::new(
            AgentRunManager::new(AgentRunStore::new(tmp.path()).unwrap(), backend).with_observer(
                Arc::new(move |record: &AgentRunRecord| {
                    seen.lock()
                        .unwrap()
                        .push(format!("{}:{}", record.id, record.status));
                }),
            ),
        );
        let run = manager
            .spawn(named_request("observe", "sessions/a", "owner-1"))
            .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        manager
            .record_progress(
                &run.id,
                AgentProgress {
                    turns: 3,
                    tool_calls: 5,
                    last_tool: Some("read_file".to_string()),
                    blocked: false,
                },
            )
            .unwrap();
        // A delayed/duplicate older event must not regress counters or tool.
        manager
            .record_progress(
                &run.id,
                AgentProgress {
                    turns: 1,
                    tool_calls: 2,
                    last_tool: Some("stale".to_string()),
                    blocked: false,
                },
            )
            .unwrap();
        let record = manager.get(&run.id).unwrap();
        assert_eq!(record.turns, 3);
        assert_eq!(record.tool_calls, 5);
        assert_eq!(record.last_tool.as_deref(), Some("read_file"));

        manager.stop(&run.id, "owner-1", "sessions/a").unwrap();
        let terminal = manager.get(&run.id).unwrap();
        assert_eq!(terminal.status, AgentRunStatus::Cancelled);
        // Duplicate progress/stop after terminal are ignored or idempotent.
        manager
            .record_progress(
                &run.id,
                AgentProgress {
                    turns: 9,
                    tool_calls: 9,
                    last_tool: Some("late".to_string()),
                    blocked: false,
                },
            )
            .unwrap();
        let after = manager.get(&run.id).unwrap();
        assert_eq!(after.status, AgentRunStatus::Cancelled);
        assert_eq!(after.turns, 3);
        let again = manager.stop(&run.id, "owner-1", "sessions/a").unwrap();
        assert_eq!(again.status, AgentRunStatus::Cancelled);
        let _ = manager.wait(&run.id, Duration::from_secs(5));

        let events = observed.lock().unwrap();
        assert!(events
            .iter()
            .any(|event| event == &format!("{}:queued", run.id)));
        assert!(events
            .iter()
            .any(|event| event == &format!("{}:cancelled", run.id)));
        // Observer callbacks are per durable transition/progress boundary, not
        // per token; run finished with a small bounded event count.
        assert!(
            events.len() <= 16,
            "unexpected event count: {}",
            events.len()
        );
    }
}
