//! Persistent task store with resume support.
//!
//! Each task lives in its own `<id>.json` file under the store root. Files are
//! written atomically (temp file + rename, mode 0600) and the root directory is
//! kept at 0700. Reads are bounded to [`MAX_TASK_FILE_BYTES`] (128 KiB);
//! corrupt or oversized files encountered while listing are skipped and
//! reported via [`TaskStore::list_report`].

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700, read_file_capped};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum number of stored tasks.
pub const MAX_TASKS: usize = 500;
/// Maximum byte length of a task id.
pub const MAX_ID_BYTES: usize = 64;
/// Maximum byte length of a task title.
pub const MAX_TITLE_BYTES: usize = 256;
/// Maximum number of steps per task.
pub const MAX_STEPS: usize = 64;
/// Maximum byte length of a step label.
pub const MAX_STEP_LABEL_BYTES: usize = 256;
/// Maximum byte length of a task checkpoint (64 KiB).
pub const MAX_CHECKPOINT_BYTES: usize = 64 * 1024;
/// Maximum size of a serialized task file accepted on load (128 KiB).
pub const MAX_TASK_FILE_BYTES: usize = 128 * 1024;
/// Current on-disk task format version. Files without a `version` field are
/// version 1 (the pre-checkpoint format) and stay readable.
pub const TASK_FORMAT_VERSION: u32 = 2;
/// Maximum number of retained step-checkpoint records per task. Older
/// terminal records are compacted away when this cap is reached.
pub const MAX_STEP_CHECKPOINTS: usize = 128;
/// Maximum byte length of a step input/result/idempotency reference.
pub const MAX_STEP_REF_BYTES: usize = 256;
/// Maximum byte length of a task's last error summary.
pub const MAX_ERROR_BYTES: usize = 1024;
/// Base retry backoff in seconds.
pub const BACKOFF_BASE_SECS: u64 = 5;
/// Maximum retry backoff in seconds.
pub const BACKOFF_MAX_SECS: u64 = 300;

/// Lifecycle state of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskStatus {
    Pending,
    Running,
    Paused,
    Done,
    Failed,
    Interrupted,
    /// Stopped on an uncertain side effect, retry exhaustion or policy block;
    /// requires reconciliation or owner intervention before resuming.
    Blocked,
}

/// Last-known state of one durable step checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepState {
    Pending,
    InFlight,
    Succeeded,
    Failed,
    /// The process died (or the tool reported an ambiguous result) while a
    /// non-idempotent side effect may have been applied.
    Uncertain,
    Skipped,
}

/// Whether a checkpointed side effect needs owner reconciliation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReconciliationStatus {
    #[default]
    NotNeeded,
    Pending,
    Reconciled,
    Rejected,
}

/// A versioned durable step checkpoint written before and after tool
/// dispatch. References are bounded strings (never full session state).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCheckpoint {
    /// Monotonic checkpoint index within the task.
    pub step_index: usize,
    pub label: String,
    pub state: StepState,
    pub attempts: u32,
    #[serde(default)]
    pub input_ref: Option<String>,
    #[serde(default)]
    pub result_ref: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub reconciliation: ReconciliationStatus,
    /// Read-only/transient steps may be retried automatically; side-effecting
    /// steps may not be replayed blindly after a crash.
    #[serde(default)]
    pub safe_to_retry: bool,
    pub updated_at: u64,
}

fn default_task_format_version() -> u32 {
    1
}

/// Exponentially bounded retry backoff for attempt `attempts` (1-based).
pub fn backoff_secs(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(16);
    let delay = BACKOFF_BASE_SECS.saturating_mul(1u64 << shift);
    delay.min(BACKOFF_MAX_SECS)
}

/// One step in a task's checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStep {
    pub label: String,
    pub done: bool,
}

/// A persisted task with optional checkpoint and attempt counter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub status: TaskStatus,
    pub steps: Vec<TaskStep>,
    pub checkpoint: Option<String>,
    pub attempts: u32,
    pub created_at: u64,
    pub updated_at: u64,
    /// On-disk format version (`1` legacy, `2` checkpoints/deadlines).
    #[serde(default = "default_task_format_version")]
    pub version: u32,
    /// Bounded append-only step checkpoints, compacted periodically.
    #[serde(default)]
    pub step_checkpoints: Vec<StepCheckpoint>,
    /// Optional absolute deadline (Unix seconds) after which the task stops.
    #[serde(default)]
    pub deadline_at: Option<u64>,
    /// Earliest time (Unix seconds) of the next automatic retry.
    #[serde(default)]
    pub next_attempt_at: Option<u64>,
    /// Last bounded error/failure summary.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Durable final result text (bounded like the checkpoint).
    #[serde(default)]
    pub result: Option<String>,
    /// Notification origin chat (set when submitted as a background task).
    #[serde(default)]
    pub notify_chat_id: Option<i64>,
    /// Whether the terminal status notification was already enqueued.
    #[serde(default)]
    pub notified: bool,
    /// Whether the explicit restart/interruption notice was already enqueued.
    #[serde(default)]
    pub restart_notified: bool,
}

impl Task {
    /// Create a new task in the current on-disk format.
    pub fn new(id: impl Into<String>, title: impl Into<String>, now: u64) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            status: TaskStatus::Pending,
            steps: Vec::new(),
            checkpoint: None,
            attempts: 0,
            created_at: now,
            updated_at: now,
            version: TASK_FORMAT_VERSION,
            step_checkpoints: Vec::new(),
            deadline_at: None,
            next_attempt_at: None,
            last_error: None,
            result: None,
            notify_chat_id: None,
            notified: false,
            restart_notified: false,
        }
    }
}

/// A file that could not be loaded while listing tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedTask {
    pub file: String,
    pub reason: String,
}

/// Summary of a task-store format migration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub migrated: usize,
    pub backed_up: usize,
    pub skipped: usize,
}

impl Task {
    /// Whether any checkpoint still needs owner reconciliation.
    pub fn has_pending_reconciliation(&self) -> bool {
        self.step_checkpoints
            .iter()
            .any(|cp| cp.reconciliation == ReconciliationStatus::Pending)
    }

    /// Append an in-flight checkpoint *before* dispatching a tool call.
    /// Returns the checkpoint's `step_index`.
    pub fn begin_step_dispatch(
        &mut self,
        label: &str,
        input_ref: Option<&str>,
        idempotency_key: Option<&str>,
        safe_to_retry: bool,
        now: u64,
    ) -> Result<usize, StoreError> {
        let step_index = self
            .step_checkpoints
            .iter()
            .map(|cp| cp.step_index)
            .max()
            .map_or(1, |max| max.saturating_add(1));
        let attempts = self
            .step_checkpoints
            .iter()
            .rev()
            .find(|cp| cp.step_index == step_index)
            .map_or(1, |cp| cp.attempts.saturating_add(1));
        let cp = StepCheckpoint {
            step_index,
            label: label.to_string(),
            state: StepState::InFlight,
            attempts,
            input_ref: input_ref.map(str::to_string),
            result_ref: None,
            idempotency_key: idempotency_key.map(str::to_string),
            reconciliation: ReconciliationStatus::NotNeeded,
            safe_to_retry,
            updated_at: now,
        };
        TaskStore::append_step_checkpoint(self, cp)?;
        self.updated_at = self.updated_at.max(now);
        Ok(step_index)
    }

    /// Append the durable result checkpoint *after* a tool call completes.
    pub fn finish_step_dispatch(
        &mut self,
        step_index: usize,
        ok: bool,
        result_ref: Option<&str>,
        error: Option<&str>,
        now: u64,
    ) -> Result<(), StoreError> {
        let Some(previous) = TaskStore::latest_step(self, step_index).cloned() else {
            return Err(StoreError::invalid(format!(
                "no step checkpoint with index {step_index} to finish"
            )));
        };
        let cp = StepCheckpoint {
            state: if ok {
                StepState::Succeeded
            } else {
                StepState::Failed
            },
            attempts: previous.attempts.max(1),
            label: previous.label,
            step_index,
            input_ref: previous.input_ref,
            result_ref: result_ref
                .or(previous.result_ref.as_deref())
                .map(str::to_string),
            idempotency_key: previous.idempotency_key,
            reconciliation: ReconciliationStatus::NotNeeded,
            safe_to_retry: previous.safe_to_retry,
            updated_at: now,
        };
        TaskStore::append_step_checkpoint(self, cp)?;
        if let Some(error) = error {
            self.last_error = Some(error.chars().take(MAX_ERROR_BYTES).collect());
        }
        self.updated_at = self.updated_at.max(now);
        Ok(())
    }

    /// Resolve pending uncertain side effects after an owner decision.
    /// Approving treats the side effect as done and leaves the task paused
    /// (resumable); rejecting fails it. Returns the number of records resolved.
    pub fn reconcile_pending(
        &mut self,
        approve: bool,
        note: Option<&str>,
        now: u64,
    ) -> Result<usize, StoreError> {
        let mut resolved = 0;
        for cp in self.step_checkpoints.iter_mut() {
            if cp.reconciliation != ReconciliationStatus::Pending {
                continue;
            }
            cp.reconciliation = if approve {
                ReconciliationStatus::Reconciled
            } else {
                ReconciliationStatus::Rejected
            };
            cp.state = if approve {
                StepState::Succeeded
            } else {
                StepState::Failed
            };
            cp.result_ref = note
                .map(|n| {
                    format!(
                        "reconcile: {}",
                        n.chars().take(MAX_STEP_REF_BYTES).collect::<String>()
                    )
                })
                .or(cp.result_ref.take());
            cp.updated_at = now;
            resolved += 1;
        }
        if resolved == 0 {
            return Err(StoreError::invalid("task has no pending reconciliation"));
        }
        if approve {
            self.status = TaskStatus::Paused;
            self.next_attempt_at = None;
            self.last_error = None;
        } else {
            self.status = TaskStatus::Failed;
            self.next_attempt_at = None;
            self.last_error = Some("reconciliation rejected by owner".to_string());
        }
        self.updated_at = self.updated_at.max(now);
        Ok(resolved)
    }
}

/// Result of a full listing: valid tasks plus skipped corrupt/oversized files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskList {
    pub tasks: Vec<Task>,
    pub skipped: Vec<SkippedTask>,
}

/// Persistent store of tasks rooted at a directory.
#[derive(Debug, Clone)]
pub struct TaskStore {
    root: PathBuf,
}

impl TaskStore {
    /// Create a store rooted at `dir`, creating it (0700) if needed.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = dir.into();
        ensure_dir_700(&root)?;
        Ok(Self { root })
    }

    /// Root directory of the store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn task_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    /// Validate a task id: matches `[A-Za-z0-9._-]{1,64}` and is not `.`/`..`.
    pub fn validate_id(id: &str) -> Result<(), StoreError> {
        if id.is_empty() || id.len() > MAX_ID_BYTES || id == "." || id == ".." {
            return Err(StoreError::invalid(format!("invalid task id: {id:?}")));
        }
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(StoreError::invalid(format!("invalid task id: {id:?}")));
        }
        Ok(())
    }

    /// Validate every field and cap of a task.
    pub fn validate_task(task: &Task) -> Result<(), StoreError> {
        Self::validate_id(&task.id)?;
        if task.title.trim().is_empty() {
            return Err(StoreError::invalid("task title is empty"));
        }
        if task.title.len() > MAX_TITLE_BYTES {
            return Err(StoreError::invalid(format!(
                "task title exceeds {MAX_TITLE_BYTES} bytes: {}",
                task.title.len()
            )));
        }
        if task.steps.len() > MAX_STEPS {
            return Err(StoreError::invalid(format!(
                "task has too many steps: {} (max {MAX_STEPS})",
                task.steps.len()
            )));
        }
        for (idx, step) in task.steps.iter().enumerate() {
            if step.label.trim().is_empty() {
                return Err(StoreError::invalid(format!("step {idx} label is empty")));
            }
            if step.label.len() > MAX_STEP_LABEL_BYTES {
                return Err(StoreError::invalid(format!(
                    "step {idx} label exceeds {MAX_STEP_LABEL_BYTES} bytes: {}",
                    step.label.len()
                )));
            }
        }
        if let Some(checkpoint) = &task.checkpoint {
            if checkpoint.len() > MAX_CHECKPOINT_BYTES {
                return Err(StoreError::invalid(format!(
                    "task checkpoint exceeds {MAX_CHECKPOINT_BYTES} bytes: {}",
                    checkpoint.len()
                )));
            }
        }
        if task.updated_at < task.created_at {
            return Err(StoreError::invalid(format!(
                "task timestamps are decreasing: created_at={} updated_at={}",
                task.created_at, task.updated_at
            )));
        }
        if task.version == 0 || task.version > TASK_FORMAT_VERSION {
            return Err(StoreError::invalid(format!(
                "unsupported task format version {} (current {TASK_FORMAT_VERSION})",
                task.version
            )));
        }
        if task.step_checkpoints.len() > MAX_STEP_CHECKPOINTS {
            return Err(StoreError::invalid(format!(
                "task has too many step checkpoints: {} (max {MAX_STEP_CHECKPOINTS})",
                task.step_checkpoints.len()
            )));
        }
        for (idx, cp) in task.step_checkpoints.iter().enumerate() {
            if cp.label.trim().is_empty() || cp.label.len() > MAX_STEP_LABEL_BYTES {
                return Err(StoreError::invalid(format!(
                    "step checkpoint {idx} has an invalid label"
                )));
            }
            for (name, value) in [
                ("input_ref", cp.input_ref.as_deref()),
                ("result_ref", cp.result_ref.as_deref()),
                ("idempotency_key", cp.idempotency_key.as_deref()),
            ] {
                if let Some(value) = value {
                    if value.len() > MAX_STEP_REF_BYTES {
                        return Err(StoreError::invalid(format!(
                            "step checkpoint {idx} {name} exceeds {MAX_STEP_REF_BYTES} bytes"
                        )));
                    }
                }
            }
        }
        if let Some(err) = &task.last_error {
            if err.len() > MAX_ERROR_BYTES {
                return Err(StoreError::invalid(format!(
                    "task last_error exceeds {MAX_ERROR_BYTES} bytes"
                )));
            }
        }
        if let Some(result) = &task.result {
            if result.len() > MAX_CHECKPOINT_BYTES {
                return Err(StoreError::invalid(format!(
                    "task result exceeds {MAX_CHECKPOINT_BYTES} bytes: {}",
                    result.len()
                )));
            }
        }
        Ok(())
    }

    fn read_task_file(&self, id: &str) -> Result<Task, StoreError> {
        let path = self.task_path(id);
        let meta = fs::metadata(&path)?;
        if meta.len() > MAX_TASK_FILE_BYTES as u64 {
            return Err(StoreError::invalid(format!(
                "task file exceeds {MAX_TASK_FILE_BYTES} bytes: {}",
                meta.len()
            )));
        }
        let bytes = read_file_capped(&path, MAX_TASK_FILE_BYTES + 1)?;
        if bytes.len() > MAX_TASK_FILE_BYTES {
            return Err(StoreError::invalid(format!(
                "task file exceeds {MAX_TASK_FILE_BYTES} bytes"
            )));
        }
        let task: Task = serde_json::from_slice(&bytes)
            .map_err(|e| StoreError::corruption(format!("task {id:?} is not valid JSON: {e}")))?;
        Self::validate_task(&task)
            .map_err(|e| StoreError::corruption(format!("task {id:?} failed validation: {e}")))?;
        if task.id != id {
            return Err(StoreError::corruption(format!(
                "task file {id:?} contains mismatched id {:?}",
                task.id
            )));
        }
        Ok(task)
    }

    fn stored_task_count(&self) -> usize {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|entry| {
                let path = entry.path();
                path.extension().and_then(|e| e.to_str()) == Some("json")
                    && path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|stem| Self::validate_id(stem).is_ok())
            })
            .count()
    }

    /// Persist a task, creating or replacing `<id>.json` atomically (0600).
    ///
    /// Refuses invalid tasks and refuses new ids once [`MAX_TASKS`] tasks are
    /// stored.
    pub fn put(&self, task: &Task) -> Result<(), StoreError> {
        Self::validate_task(task)?;
        let path = self.task_path(&task.id);
        if !path.exists() && self.stored_task_count() >= MAX_TASKS {
            return Err(StoreError::invalid(format!(
                "task store is full: max {MAX_TASKS} tasks"
            )));
        }
        let bytes = serde_json::to_vec(task)?;
        if bytes.len() > MAX_TASK_FILE_BYTES {
            return Err(StoreError::invalid(format!(
                "task serializes to {} bytes, exceeding {MAX_TASK_FILE_BYTES}",
                bytes.len()
            )));
        }
        ensure_dir_700(&self.root)?;
        atomic_write(&path, &bytes)
    }

    /// Load a task by id.
    pub fn get(&self, id: &str) -> Result<Task, StoreError> {
        Self::validate_id(id)?;
        self.read_task_file(id)
    }

    /// List all valid tasks sorted by `updated_at` descending (ties by id
    /// ascending), capped at [`MAX_TASKS`]. Corrupt/oversized files are skipped.
    pub fn list(&self) -> Vec<Task> {
        self.list_report().tasks
    }

    /// Like [`TaskStore::list`], but also reports files that were skipped
    /// because they were corrupt, oversized, invalid, or had a mismatched id.
    pub fn list_report(&self) -> TaskList {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(_) => return TaskList::default(),
        };
        let mut ids: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if Self::validate_id(stem).is_ok() {
                    ids.push(stem.to_owned());
                }
            }
        }
        ids.sort();
        let mut report = TaskList::default();
        for id in ids {
            match self.read_task_file(&id) {
                Ok(task) => report.tasks.push(task),
                Err(err) => {
                    let file = format!("{id}.json");
                    // A file that vanished between read_dir and read is not
                    // worth reporting as corruption.
                    if matches!(&err, StoreError::Io(e) if e.kind() == std::io::ErrorKind::NotFound)
                    {
                        continue;
                    }
                    report.skipped.push(SkippedTask {
                        file,
                        reason: err.to_string(),
                    });
                }
            }
        }
        report.tasks.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        report.tasks.truncate(MAX_TASKS);
        report
    }

    /// Load a task, apply `f`, validate the result and persist it. Nothing is
    /// written if the closure produces an invalid task.
    pub fn update<F>(&self, id: &str, f: F) -> Result<Task, StoreError>
    where
        F: FnOnce(&mut Task),
    {
        let mut task = self.get(id)?;
        f(&mut task);
        if task.id != id {
            return Err(StoreError::invalid(format!(
                "task update cannot change id from {id:?} to {:?}",
                task.id
            )));
        }
        task.version = TASK_FORMAT_VERSION;
        self.put(&task)?;
        Ok(task)
    }

    /// Remove a task by id. Removing a missing task is a no-op.
    pub fn remove(&self, id: &str) -> Result<(), StoreError> {
        Self::validate_id(id)?;
        match fs::remove_file(self.task_path(id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Transition every `running` task to `interrupted` and increment its
    /// attempt counter. Corrupt/oversized files are skipped. Returns the tasks
    /// that were recovered, sorted by id.
    ///
    /// In-flight step checkpoints left by the crash are inspected: safe
    /// (read-only/transient) steps become retryable failures; side-effecting
    /// steps become `uncertain` with pending reconciliation and the task is
    /// `blocked` instead of being replayed blindly.
    pub fn recover_interrupted(&self) -> Result<Vec<Task>, StoreError> {
        let mut recovered = Vec::new();
        for book in self.list_report().tasks {
            if book.status != TaskStatus::Running {
                continue;
            }
            let mut task = book;
            task.status = TaskStatus::Interrupted;
            task.attempts = task.attempts.saturating_add(1);
            let mut uncertain = false;
            for cp in task.step_checkpoints.iter_mut() {
                if cp.state != StepState::InFlight {
                    continue;
                }
                if cp.safe_to_retry {
                    cp.state = StepState::Failed;
                    cp.reconciliation = ReconciliationStatus::NotNeeded;
                } else {
                    cp.state = StepState::Uncertain;
                    cp.reconciliation = ReconciliationStatus::Pending;
                    uncertain = true;
                }
            }
            if uncertain {
                task.status = TaskStatus::Blocked;
                task.last_error = Some(
                    "restart during an uncertain side effect; reconciliation required".to_string(),
                );
            }
            self.put(&task)?;
            recovered.push(task);
        }
        recovered.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(recovered)
    }

    /// Latest checkpoint record for a given checkpoint index.
    pub fn latest_step(task: &Task, step_index: usize) -> Option<&StepCheckpoint> {
        task.step_checkpoints
            .iter()
            .rev()
            .find(|cp| cp.step_index == step_index)
    }

    fn validate_checkpoint(cp: &StepCheckpoint) -> Result<(), StoreError> {
        if cp.label.trim().is_empty() || cp.label.len() > MAX_STEP_LABEL_BYTES {
            return Err(StoreError::invalid("step checkpoint has an invalid label"));
        }
        for (name, value) in [
            ("input_ref", cp.input_ref.as_deref()),
            ("result_ref", cp.result_ref.as_deref()),
            ("idempotency_key", cp.idempotency_key.as_deref()),
        ] {
            if let Some(value) = value {
                if value.len() > MAX_STEP_REF_BYTES {
                    return Err(StoreError::invalid(format!(
                        "step checkpoint {name} exceeds {MAX_STEP_REF_BYTES} bytes"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Append one checkpoint record, compacting older terminal history when
    /// the per-task cap is reached. Pending-reconciliation records are never
    /// dropped, and the latest record per `step_index` is always retained.
    pub fn append_step_checkpoint(task: &mut Task, cp: StepCheckpoint) -> Result<(), StoreError> {
        Self::validate_checkpoint(&cp)?;
        if task.step_checkpoints.len() >= MAX_STEP_CHECKPOINTS {
            let mut excess = task.step_checkpoints.len() + 1 - MAX_STEP_CHECKPOINTS;
            // Pass 1: drop superseded terminal history.
            let mut idx = 0;
            while excess > 0 && idx < task.step_checkpoints.len() {
                let step_index = task.step_checkpoints[idx].step_index;
                let newest = task
                    .step_checkpoints
                    .iter()
                    .rposition(|c| c.step_index == step_index)
                    == Some(idx);
                let locked = newest
                    || task.step_checkpoints[idx].reconciliation == ReconciliationStatus::Pending;
                if locked {
                    idx += 1;
                } else {
                    task.step_checkpoints.remove(idx);
                    excess -= 1;
                }
            }
            // Pass 2: drop the oldest terminal records even when each belongs
            // to a distinct step (pending reconciliation is never dropped).
            let mut idx = 0;
            while excess > 0 && idx < task.step_checkpoints.len() {
                let cp = &task.step_checkpoints[idx];
                let terminal = matches!(
                    cp.state,
                    StepState::Succeeded | StepState::Failed | StepState::Skipped
                );
                if terminal && cp.reconciliation != ReconciliationStatus::Pending {
                    task.step_checkpoints.remove(idx);
                    excess -= 1;
                } else {
                    idx += 1;
                }
            }
            if task.step_checkpoints.len() >= MAX_STEP_CHECKPOINTS {
                return Err(StoreError::invalid(format!(
                    "task {} step checkpoints at cap {MAX_STEP_CHECKPOINTS}",
                    task.step_checkpoints.len()
                )));
            }
        }
        task.step_checkpoints.push(cp);
        Ok(())
    }

    /// Persist the migration backup directory used for rollback.
    fn legacy_backup_dir(&self) -> PathBuf {
        self.root.join("legacy")
    }

    /// Migrate v1 task files to the current format after copying the original
    /// JSON into `<root>/legacy/<id>.v<old>.json`. Corrupt files are skipped
    /// and counted, never deleted.
    pub fn migrate_to_current(&self) -> Result<MigrationReport, StoreError> {
        let mut report = MigrationReport::default();
        for entry in self.list_report().tasks {
            if entry.version >= TASK_FORMAT_VERSION {
                continue;
            }
            let path = self.task_path(&entry.id);
            let raw = read_file_capped(&path, MAX_TASK_FILE_BYTES + 1)?;
            let backup_dir = self.legacy_backup_dir();
            ensure_dir_700(&backup_dir)?;
            let backup = backup_dir.join(format!("{}.v{}.json", entry.id, entry.version));
            atomic_write(&backup, &raw)?;
            report.backed_up += 1;
            let mut migrated = entry;
            migrated.version = TASK_FORMAT_VERSION;
            self.put(&migrated)?;
            report.migrated += 1;
        }
        let report_all = self.list_report();
        report.skipped = report_all.skipped.len();
        Ok(report)
    }

    /// Restore task files from migration backups, returning how many were
    /// rolled back. Backups are removed after a successful restore.
    pub fn rollback_migration(&self) -> Result<usize, StoreError> {
        let backup_dir = self.legacy_backup_dir();
        let entries = match fs::read_dir(&backup_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err.into()),
        };
        let mut restored = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            let Some((id, _version)) = stem.rsplit_once(".v") else {
                continue;
            };
            if Self::validate_id(id).is_err() {
                continue;
            }
            let raw = read_file_capped(&path, MAX_TASK_FILE_BYTES + 1)?;
            let mut task: Task = serde_json::from_slice(&raw)
                .map_err(|e| StoreError::corruption(format!("backup {name} is invalid: {e}")))?;
            task.id = id.to_string();
            Self::validate_task(&task)?;
            ensure_dir_700(&self.root)?;
            atomic_write(&self.task_path(id), &raw)?;
            fs::remove_file(&path)?;
            restored += 1;
        }
        Ok(restored)
    }

    /// Current wall-clock-independent eligibility for automatic resume:
    /// interrupted or paused, below the attempt ceiling, past any retry
    /// backoff, before any deadline, and with no pending reconciliation.
    pub fn resume_eligible(task: &Task, now: u64, max_attempts: u32) -> bool {
        matches!(task.status, TaskStatus::Interrupted | TaskStatus::Paused)
            && task.attempts < max_attempts
            && task.next_attempt_at.is_none_or(|at| now >= at)
            && task.deadline_at.is_none_or(|at| now < at)
            && !task.has_pending_reconciliation()
    }

    /// Index of the first step that is not yet done.
    pub fn next_step(task: &Task) -> Option<usize> {
        task.steps.iter().position(|step| !step.done)
    }

    /// Mark step `idx` as done. Returns an error if `idx` is out of range.
    pub fn complete_step(task: &mut Task, idx: usize) -> Result<(), StoreError> {
        let Some(step) = task.steps.get_mut(idx) else {
            return Err(StoreError::invalid(format!(
                "step index {idx} out of range for task {:?} with {} steps",
                task.id,
                task.steps.len()
            )));
        };
        step.done = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, TaskStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = TaskStore::new(dir.path().join("tasks")).expect("store");
        (dir, store)
    }

    fn task(id: &str) -> Task {
        let mut task = Task::new(id, format!("Task {id}"), 100);
        task.steps = vec![
            TaskStep {
                label: "first".to_owned(),
                done: false,
            },
            TaskStep {
                label: "second".to_owned(),
                done: false,
            },
        ];
        task.checkpoint = Some("cp-0".to_owned());
        task
    }

    #[test]
    fn round_trip_put_get_list_remove() {
        let (_dir, store) = store();
        let mut t = task("alpha-1");
        t.status = TaskStatus::Running;
        t.attempts = 2;
        t.checkpoint = Some("line one\nline two".to_owned());
        store.put(&t).expect("put");

        assert_eq!(store.get("alpha-1").expect("get"), t);
        let listed = store.list();
        assert_eq!(listed, vec![t.clone()]);

        // Status serializes kebab-case on disk.
        let raw = fs::read_to_string(store.task_path("alpha-1")).expect("raw");
        assert!(raw.contains("\"status\":\"running\""));

        store.remove("alpha-1").expect("remove");
        assert!(store.list().is_empty());
        assert!(store.get("alpha-1").is_err());
        // Removing again is a no-op.
        store.remove("alpha-1").expect("remove again");
    }

    #[test]
    fn list_sorted_by_updated_at_desc_then_id() {
        let (_dir, store) = store();
        let mut t1 = task("b");
        t1.updated_at = 200;
        let mut t2 = task("a");
        t2.updated_at = 200;
        let mut t3 = task("c");
        t3.updated_at = 300;
        let mut t4 = task("d");
        t4.updated_at = 150;
        for t in [&t1, &t2, &t3, &t4] {
            store.put(t).expect("put");
        }
        let ids: Vec<String> = store.list().into_iter().map(|t| t.id).collect();
        assert_eq!(ids, vec!["c", "a", "b", "d"]);
    }

    #[test]
    fn rejects_invalid_ids() {
        let (_dir, store) = store();
        let long = "a".repeat(MAX_ID_BYTES + 1);
        for bad in [
            "",
            ".",
            "..",
            "has space",
            "slash/name",
            "back\\slash",
            "colon:",
            "unicodé",
            long.as_str(),
        ] {
            let mut t = task("ok");
            t.id = bad.to_owned();
            assert!(
                matches!(store.put(&t), Err(StoreError::InvalidInput(_))),
                "put accepted id {bad:?}"
            );
            assert!(store.get(bad).is_err(), "get accepted id {bad:?}");
            assert!(store.remove(bad).is_err(), "remove accepted id {bad:?}");
        }
        // Exact max length is accepted.
        let mut ok = task("ok");
        ok.id = "a".repeat(MAX_ID_BYTES);
        store.put(&ok).expect("max id length accepted");
    }

    #[test]
    fn rejects_title_and_step_caps_and_counts() {
        let (_dir, store) = store();
        let mut t = task("t");
        t.title = "x".repeat(MAX_TITLE_BYTES + 1);
        assert!(matches!(store.put(&t), Err(StoreError::InvalidInput(_))));

        let mut t = task("t");
        t.title = "x".repeat(MAX_TITLE_BYTES);
        store.put(&t).expect("max title accepted");

        let mut t = task("t2");
        t.steps = vec![
            TaskStep {
                label: "s".to_owned(),
                done: false,
            };
            MAX_STEPS + 1
        ];
        assert!(matches!(store.put(&t), Err(StoreError::InvalidInput(_))));

        let mut t = task("t3");
        t.steps = vec![
            TaskStep {
                label: "s".to_owned(),
                done: false,
            };
            MAX_STEPS
        ];
        store.put(&t).expect("max steps accepted");

        let mut t = task("t4");
        t.steps[0].label = "x".repeat(MAX_STEP_LABEL_BYTES + 1);
        assert!(matches!(store.put(&t), Err(StoreError::InvalidInput(_))));

        let mut t = task("t5");
        t.steps[0].label = "x".repeat(MAX_STEP_LABEL_BYTES);
        store.put(&t).expect("max label accepted");
    }

    #[test]
    fn rejects_oversized_checkpoint_and_accepts_exact_cap() {
        let (_dir, store) = store();
        let mut t = task("cp");
        t.checkpoint = Some("x".repeat(MAX_CHECKPOINT_BYTES + 1));
        assert!(matches!(store.put(&t), Err(StoreError::InvalidInput(_))));
        assert!(store.list().is_empty());

        let mut t = task("cp");
        t.checkpoint = Some("x".repeat(MAX_CHECKPOINT_BYTES));
        store.put(&t).expect("exact checkpoint cap accepted");
        assert_eq!(
            store.get("cp").expect("get").checkpoint.unwrap().len(),
            MAX_CHECKPOINT_BYTES
        );
    }

    #[test]
    fn rejects_decreasing_timestamps() {
        let (_dir, store) = store();
        let mut t = task("ts");
        t.created_at = 200;
        t.updated_at = 199;
        assert!(matches!(store.put(&t), Err(StoreError::InvalidInput(_))));
        assert!(store.get("ts").is_err());

        t.updated_at = 200;
        store.put(&t).expect("equal timestamps accepted");
    }

    #[test]
    fn update_applies_and_rejects_invalid_results() {
        let (_dir, store) = store();
        store.put(&task("u")).expect("put");
        let updated = store
            .update("u", |t| {
                t.status = TaskStatus::Paused;
                t.updated_at = 150;
            })
            .expect("update");
        assert_eq!(updated.status, TaskStatus::Paused);
        assert_eq!(store.get("u").expect("get").updated_at, 150);

        // Invalid mutation is not persisted.
        let err = store.update("u", |t| {
            t.updated_at = 50;
        });
        assert!(matches!(err, Err(StoreError::InvalidInput(_))));
        assert_eq!(store.get("u").expect("get").updated_at, 150);

        // Changing the id via update is refused.
        let err = store.update("u", |t| t.id = "other".to_owned());
        assert!(matches!(err, Err(StoreError::InvalidInput(_))));
        assert_eq!(store.get("u").expect("get").id, "u");
    }

    #[test]
    fn recover_interrupted_marks_running_and_increments_attempts() {
        let (_dir, store) = store();
        let mut running = task("run");
        running.status = TaskStatus::Running;
        running.attempts = 1;
        let pending = task("pend");
        let mut done = task("done");
        done.status = TaskStatus::Done;
        store.put(&running).expect("run");
        store.put(&pending).expect("pend");
        store.put(&done).expect("done");

        let recovered = store.recover_interrupted().expect("recover");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, "run");
        assert_eq!(recovered[0].status, TaskStatus::Interrupted);
        assert_eq!(recovered[0].attempts, 2);

        let stored = store.get("run").expect("get");
        assert_eq!(stored.status, TaskStatus::Interrupted);
        assert_eq!(stored.attempts, 2);
        assert_eq!(store.get("pend").expect("get").status, TaskStatus::Pending);
        assert_eq!(store.get("done").expect("get").status, TaskStatus::Done);

        // Second recovery is a no-op.
        assert!(store
            .recover_interrupted()
            .expect("recover again")
            .is_empty());
        assert_eq!(store.get("run").expect("get").attempts, 2);
    }

    #[test]
    fn step_progression() {
        let mut t = task("steps");
        assert_eq!(TaskStore::next_step(&t), Some(0));
        TaskStore::complete_step(&mut t, 0).expect("step 0");
        assert_eq!(TaskStore::next_step(&t), Some(1));
        // Completing again is idempotent.
        TaskStore::complete_step(&mut t, 0).expect("step 0 again");
        TaskStore::complete_step(&mut t, 1).expect("step 1");
        assert_eq!(TaskStore::next_step(&t), None);
        assert!(matches!(
            TaskStore::complete_step(&mut t, 2),
            Err(StoreError::InvalidInput(_))
        ));

        let empty = Task {
            steps: Vec::new(),
            ..task("empty")
        };
        assert_eq!(TaskStore::next_step(&empty), None);
    }

    #[test]
    fn corrupt_and_oversized_files_are_skipped_and_reported() {
        let (_dir, store) = store();
        store.put(&task("good")).expect("put");

        let corrupt_path = store.task_path("corrupt");
        fs::write(&corrupt_path, b"{not json").expect("write corrupt");
        let oversized_path = store.task_path("oversized");
        let f = fs::File::create(&oversized_path).expect("create");
        f.set_len(MAX_TASK_FILE_BYTES as u64 + 1).expect("sparse");
        drop(f);
        // Valid JSON with a mismatched id is also skipped.
        let mut wrong = task("other");
        fs::write(
            store.task_path("mismatch"),
            serde_json::to_vec(&wrong).expect("json"),
        )
        .expect("write mismatch");
        wrong.id = "mismatch".to_owned();
        // Invalid task content (decreasing timestamps).
        let mut bad = task("badts");
        bad.created_at = 10;
        bad.updated_at = 5;
        fs::write(
            store.task_path("badts"),
            serde_json::to_vec(&bad).expect("json"),
        )
        .expect("write badts");

        let report = store.list_report();
        assert_eq!(report.tasks.len(), 1);
        assert_eq!(report.tasks[0].id, "good");
        let skipped: Vec<&str> = report.skipped.iter().map(|s| s.file.as_str()).collect();
        assert_eq!(
            skipped,
            vec![
                "badts.json",
                "corrupt.json",
                "mismatch.json",
                "oversized.json"
            ]
        );
        assert!(store.list().len() == 1);
        assert!(store.get("corrupt").is_err());
        assert!(store.get("oversized").is_err());
    }

    #[test]
    fn enforces_max_tasks_but_allows_updates() {
        let (_dir, store) = store();
        for i in 0..MAX_TASKS {
            let mut t = task(&format!("task-{i:03}"));
            t.updated_at = 100 + i as u64;
            store.put(&t).expect("put within cap");
        }
        let extra = task("task-over");
        let err = store.put(&extra);
        assert!(matches!(err, Err(StoreError::InvalidInput(_))));
        assert_eq!(store.list().len(), MAX_TASKS);

        // Updating an existing task does not count as a new slot.
        store
            .update("task-000", |t| {
                t.updated_at = 999;
            })
            .expect("update at cap");
        assert_eq!(store.list().len(), MAX_TASKS);
        assert_eq!(store.list()[0].id, "task-000");

        // Removing frees a slot.
        store.remove("task-001").expect("remove");
        store.put(&extra).expect("put after remove");
        assert_eq!(store.list().len(), MAX_TASKS);
    }

    #[test]
    fn migrates_previous_v1_fixture_with_backup_and_rollback() {
        let (_dir, store) = store();
        let legacy: &str = include_str!("../tests/fixtures/task-v1.json");
        fs::write(store.task_path("legacy-1"), legacy).expect("write legacy");
        let loaded = store.get("legacy-1").expect("legacy readable");
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.attempts, 2);
        assert!(loaded.step_checkpoints.is_empty());

        let report = store.migrate_to_current().expect("migrate");
        assert_eq!(report.migrated, 1);
        assert_eq!(report.backed_up, 1);
        let migrated = store.get("legacy-1").expect("migrated");
        assert_eq!(migrated.version, TASK_FORMAT_VERSION);
        assert_eq!(migrated.title, "Legacy v1 task");
        let backup = store.legacy_backup_dir().join("legacy-1.v1.json");
        assert!(backup.exists());

        // Migration is idempotent.
        assert_eq!(store.migrate_to_current().expect("again").migrated, 0);

        // Rollback restores the original version-1 bytes.
        assert_eq!(store.rollback_migration().expect("rollback"), 1);
        let restored = fs::read_to_string(store.task_path("legacy-1")).expect("restored");
        assert_eq!(restored, legacy);
        assert_eq!(store.get("legacy-1").expect("get").version, 1);
        assert!(!backup.exists());
    }

    #[test]
    fn corrupt_checkpoint_is_isolated_from_other_tasks() {
        let (_dir, store) = store();
        store.put(&task("good")).expect("good");
        let mut bad = task("badcp");
        bad.step_checkpoints = vec![StepCheckpoint {
            step_index: 1,
            label: "x".repeat(MAX_STEP_LABEL_BYTES + 1),
            state: StepState::InFlight,
            attempts: 1,
            input_ref: None,
            result_ref: None,
            idempotency_key: None,
            reconciliation: ReconciliationStatus::NotNeeded,
            safe_to_retry: false,
            updated_at: 100,
        }];
        fs::write(
            store.task_path("badcp"),
            serde_json::to_vec(&bad).expect("json"),
        )
        .expect("write badcp");
        let report = store.list_report();
        assert_eq!(report.tasks.len(), 1);
        assert_eq!(report.tasks[0].id, "good");
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].file, "badcp.json");
    }

    #[cfg(unix)]
    #[test]
    fn files_have_0600_permissions_and_dir_0700() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, store) = store();
        store.put(&task("perm")).expect("put");
        let mode = fs::metadata(store.task_path("perm"))
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(store.root())
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }
}
