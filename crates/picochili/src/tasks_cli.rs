//! Persistent task CLI (`picochili tasks ...`) backed by
//! `pico_store::tasks::TaskStore` at `<data_dir>/tasks`.
//!
//! PC-17 extends the store with versioned step checkpoints, reconciliation of
//! uncertain side effects, deadlines and retry backoff.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pico_agent::CancelToken;
use pico_store::tasks::{
    Task, TaskStatus, TaskStore, MAX_CHECKPOINT_BYTES, MAX_ID_BYTES, MAX_TITLE_BYTES,
};
use pico_store::StoreError;

use crate::approvals::WriteGate;
use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::run::{execute_turn_streaming, RunError, ToolStepHooks, TurnExtras};

const MAX_LIST_TITLE_BYTES: usize = 120;

static TASK_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Error returned by `tasks run` / daemon auto-resume.
#[derive(Debug)]
pub enum TaskRunError {
    Store(StoreError),
    Invalid(String),
    Turn(RunError),
}

impl fmt::Display for TaskRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TaskRunError::Store(err) => write!(f, "{err}"),
            TaskRunError::Invalid(message) => write!(f, "{message}"),
            TaskRunError::Turn(err) => write!(f, "{}: {}", err.kind, err.message),
        }
    }
}

impl From<StoreError> for TaskRunError {
    fn from(err: StoreError) -> Self {
        TaskRunError::Store(err)
    }
}

impl From<RunError> for TaskRunError {
    fn from(err: RunError) -> Self {
        TaskRunError::Turn(err)
    }
}

/// Task store directory under `data_dir`.
pub fn tasks_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("tasks")
}

/// Open (creating if needed) the task store for `data_dir`.
pub fn open_store(data_dir: &Path) -> Result<TaskStore, StoreError> {
    TaskStore::new(tasks_dir(data_dir))
}

fn status_str(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Running => "running",
        TaskStatus::Paused => "paused",
        TaskStatus::Done => "done",
        TaskStatus::Failed => "failed",
        TaskStatus::Interrupted => "interrupted",
        TaskStatus::Blocked => "blocked",
    }
}

fn bound_title(title: &str) -> String {
    if title.len() <= MAX_LIST_TITLE_BYTES {
        return title.to_string();
    }
    let mut end = MAX_LIST_TITLE_BYTES;
    while end > 0 && !title.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &title[..end])
}

pub fn new_task_id(store: &TaskStore) -> Result<String, StoreError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    for attempt in 0..16u64 {
        let seq = TASK_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let id = format!(
            "task-{:x}-{:x}-{}",
            now.as_secs(),
            now.subsec_nanos(),
            seq + attempt
        );
        debug_assert!(id.len() <= MAX_ID_BYTES);
        if !store.root().join(format!("{id}.json")).exists() {
            return Ok(id);
        }
    }
    Err(StoreError::invalid("could not allocate a unique task id"))
}

/// `tasks list`: id, status, attempts, updated_at and bounded title.
pub fn list(data_dir: &Path) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let lines = store
        .list()
        .into_iter()
        .map(|task| {
            format!(
                "{}\t{}\tattempts={}\tupdated_at={}\t{}",
                task.id,
                status_str(task.status),
                task.attempts,
                task.updated_at,
                bound_title(&task.title)
            )
        })
        .collect();
    Ok(lines)
}

/// `tasks show <id>`: pretty-printed task JSON.
pub fn show(data_dir: &Path, id: &str) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let task = store.get(id)?;
    let text = serde_json::to_string_pretty(&task)
        .map_err(|err| StoreError::invalid(format!("cannot serialize task: {err}")))?;
    Ok(text.lines().map(str::to_string).collect())
}

/// `tasks add <title>`: create a Pending task.
pub fn add(data_dir: &Path, title: &str) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let title = title.trim();
    if title.is_empty() {
        return Err(StoreError::invalid("task title must not be empty"));
    }
    if title.len() > MAX_TITLE_BYTES {
        return Err(StoreError::invalid(format!(
            "task title exceeds {MAX_TITLE_BYTES} bytes"
        )));
    }
    let id = new_task_id(&store)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let task = Task::new(id.clone(), title, now);
    store.put(&task)?;
    Ok(vec![format!("added {id}")])
}

/// `tasks resume <id>`: Pending/Paused/Interrupted -> Running.
pub fn resume(data_dir: &Path, id: &str) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let task = store.get(id)?;
    match task.status {
        TaskStatus::Pending | TaskStatus::Paused | TaskStatus::Interrupted => {}
        TaskStatus::Blocked => {
            return Err(StoreError::invalid(format!(
                "task {id:?} is blocked and requires reconciliation before resume"
            )));
        }
        other => {
            return Err(StoreError::invalid(format!(
                "task {id:?} cannot be resumed from status {}",
                status_str(other)
            )));
        }
    }
    let now = now_secs().max(task.created_at);
    store.update(id, |t| {
        t.status = TaskStatus::Running;
        t.updated_at = now;
    })?;
    Ok(vec![format!("resumed {id}")])
}

/// `tasks abandon <id>`: mark Failed and record a note in the checkpoint.
pub fn abandon(data_dir: &Path, id: &str) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let task = store.get(id)?;
    let now = now_secs().max(task.created_at);
    store.update(id, |t| {
        t.status = TaskStatus::Failed;
        t.checkpoint = Some(format!("abandoned via CLI at {now}"));
        t.last_error = Some("abandoned via CLI".to_string());
        t.updated_at = now;
    })?;
    Ok(vec![format!("abandoned {id}")])
}

/// Resolve pending uncertain side effects after an owner decision.
/// `approve` marks the step done and leaves the task paused/resumable.
pub fn reconcile(
    data_dir: &Path,
    id: &str,
    approve: bool,
    note: Option<&str>,
) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let task = store.get(id)?;
    let now = now_secs().max(task.created_at);
    let resolved = store.update(id, |t| {
        let _ = t.reconcile_pending(approve, note, now);
    })?;
    let outcome = if approve { "reconciled" } else { "rejected" };
    Ok(vec![format!(
        "{} {id} ({outcome}, steps={})",
        outcome,
        resolved.step_checkpoints.len()
    )])
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Bound `text` to `max_bytes` without splitting UTF-8.
pub fn bound_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Bound a short error summary for `last_error`.
fn bound_error(text: &str) -> String {
    let mut end = text.len().min(pico_store::tasks::MAX_ERROR_BYTES);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Bound `text` to the task checkpoint cap without splitting UTF-8.
fn bound_checkpoint(text: &str) -> String {
    bound_text(text, MAX_CHECKPOINT_BYTES)
}

/// Build the prompt for a task: title plus every remaining (not done) step.
pub fn task_prompt(task: &Task) -> String {
    let mut prompt = task.title.clone();
    let remaining: Vec<&str> = task
        .steps
        .iter()
        .filter(|step| !step.done)
        .map(|step| step.label.as_str())
        .collect();
    if !remaining.is_empty() {
        prompt.push_str("\nRemaining steps:");
        for label in remaining {
            prompt.push_str("\n- ");
            prompt.push_str(label);
        }
    }
    prompt
}

/// Read-only / transient tool calls are safe to retry after a crash; anything
/// that can mutate state, spend money or call an external side effect is not.
pub fn tool_is_safe_to_retry(name: &str) -> bool {
    matches!(
        name,
        "list_dir"
            | "read_file"
            | "search_files"
            | "document_read"
            | "memory_search"
            | "skill_load"
            | "web_search"
    )
}

/// Durable step checkpoint writer used around tool dispatch.
struct TaskStepTracker {
    data_dir: PathBuf,
    task_id: String,
}

impl TaskStepTracker {
    fn digest(name: &str, arguments_json: &str) -> String {
        pico_tools::schema::sha256_hex(format!("{name}\n{arguments_json}").as_bytes())
    }

    fn update<F>(&self, f: F)
    where
        F: FnOnce(&mut Task),
    {
        let Ok(store) = open_store(&self.data_dir) else {
            return;
        };
        let _ = store.update(&self.task_id, f);
    }
}

impl ToolStepHooks for TaskStepTracker {
    fn before_tool(&mut self, name: &str, arguments_json: &str) -> Option<usize> {
        let digest = Self::digest(name, arguments_json);
        let input_ref = format!("sha256:{}", &digest[..16]);
        let idempotency_key = format!("{}:{}", name, &digest[..16]);
        let safe = tool_is_safe_to_retry(name);
        let now = now_secs();
        let store = open_store(&self.data_dir).ok()?;
        let task = store
            .update(&self.task_id, |task| {
                let _ = task.begin_step_dispatch(
                    name,
                    Some(&input_ref),
                    Some(&idempotency_key),
                    safe,
                    now,
                );
            })
            .ok()?;
        task.step_checkpoints.last().map(|cp| cp.step_index)
    }

    fn after_tool(&mut self, token: Option<usize>, name: &str, ok: bool, outcome_text: &str) {
        let Some(step_index) = token else {
            return;
        };
        let digest = pico_tools::schema::sha256_hex(outcome_text.as_bytes());
        let result_ref = format!("{}:{}:{}", name, &digest[..16], outcome_text.len());
        let error = (!ok).then(|| bound_error(outcome_text));
        let now = now_secs();
        self.update(|task| {
            let _ =
                task.finish_step_dispatch(step_index, ok, Some(&result_ref), error.as_deref(), now);
        });
    }
}

/// Execute one real agent turn for task `id` in session `task-<id>`.
///
/// Marks the task Running with `attempts += 1` before the turn, writes a
/// durable step checkpoint around every tool dispatch, and stores the final
/// result atomically at the durable result boundary. Terminal tasks
/// (Done/Failed) require `force`; tasks with pending reconciliation never run.
pub async fn run_task(
    config: &Config,
    paths: &RuntimePaths,
    id: &str,
    force: bool,
) -> Result<Vec<String>, TaskRunError> {
    run_task_with_gate(config, paths, id, force, WriteGate::Denied).await
}

/// Like [`run_task`] with an explicit write gate (daemon background tasks use
/// the owner approval broker so side effects stay approval-gated).
pub async fn run_task_with_gate(
    config: &Config,
    paths: &RuntimePaths,
    id: &str,
    force: bool,
    write_gate: WriteGate,
) -> Result<Vec<String>, TaskRunError> {
    run_task_with_cancel(config, paths, id, force, write_gate, None).await
}

/// Like [`run_task_with_gate`] with an optional cancellation token used by
/// `/task stop`.
pub async fn run_task_with_cancel(
    config: &Config,
    paths: &RuntimePaths,
    id: &str,
    force: bool,
    write_gate: WriteGate,
    cancel: Option<CancelToken>,
) -> Result<Vec<String>, TaskRunError> {
    let store = open_store(&config.data_dir)?;
    let task = store.get(id)?;
    if task.has_pending_reconciliation() {
        return Err(TaskRunError::Invalid(format!(
            "task {id:?} has an uncertain side effect and requires reconciliation"
        )));
    }
    if !force && matches!(task.status, TaskStatus::Done | TaskStatus::Failed) {
        return Err(TaskRunError::Invalid(format!(
            "task {id:?} is already {}; pass --force to run it again",
            status_str(task.status)
        )));
    }
    if task.status == TaskStatus::Blocked && !force {
        return Err(TaskRunError::Invalid(format!(
            "task {id:?} is blocked: {}",
            task.last_error
                .as_deref()
                .unwrap_or("owner intervention required")
        )));
    }
    let now = now_secs().max(task.created_at);
    if let Some(deadline) = task.deadline_at {
        if now >= deadline {
            let message = format!("deadline exceeded at {deadline}");
            store.update(id, |t| {
                t.status = TaskStatus::Failed;
                t.last_error = Some(message.clone());
                t.checkpoint = Some(message.clone());
                t.next_attempt_at = None;
                t.updated_at = now.max(t.created_at);
            })?;
            return Err(TaskRunError::Invalid(message));
        }
    }
    let prompt = task_prompt(&task);
    let session = format!("task-{id}");
    crate::paths::validate_session_id(&session)
        .map_err(|(_, _, message)| TaskRunError::Invalid(message))?;
    let started = now;
    let task = store.update(id, |t| {
        t.status = TaskStatus::Running;
        t.attempts = t.attempts.saturating_add(1);
        t.updated_at = started.max(t.created_at);
    })?;

    let hooks: Box<dyn ToolStepHooks> = Box::new(TaskStepTracker {
        data_dir: config.data_dir.clone(),
        task_id: id.to_string(),
    });
    let extras = TurnExtras {
        attachments: None,
        mcp: None,
        preconnected_mcp: true,
        channel: "task".to_string(),
        refresh: None,
        agent_runs: None,
        step_hooks: Some(hooks),
        steering: None,
        extra_system: None,
    };
    let turn_timeout = config.limits.turn_timeout_secs.max(1);
    let timeout_secs = task
        .deadline_at
        .map(|deadline| deadline.saturating_sub(now).min(turn_timeout).max(1))
        .unwrap_or(turn_timeout);
    let result = tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        execute_turn_streaming(
            config,
            paths,
            Some(&session),
            &prompt,
            cancel,
            write_gate,
            extras,
            &mut |_| {},
        ),
    )
    .await
    .unwrap_or_else(|_| {
        Err(RunError::resource(format!(
            "task turn timed out after {timeout_secs}s"
        )))
    });

    let finished = now_secs().max(task.created_at);
    match result {
        Ok(report) => {
            let result_text = bound_checkpoint(&report.final_text);
            store.update(id, |t| {
                t.status = TaskStatus::Done;
                t.checkpoint = Some(result_text.clone());
                t.result = Some(result_text.clone());
                t.last_error = None;
                t.next_attempt_at = None;
                t.updated_at = finished.max(t.created_at);
            })?;
            Ok(vec![format!("done {id}"), report.final_text])
        }
        Err(err) => {
            let error_text = bound_checkpoint(&format!("{}: {}", err.kind, err.message));
            let short_error = bound_error(&error_text);
            // An explicit owner stop (/task stop) leaves the task Paused
            // instead of being turned into a retryable failure.
            let stopped = store
                .get(id)
                .map(|t| t.status == TaskStatus::Paused)
                .unwrap_or(false);
            if stopped {
                store.update(id, |t| {
                    t.status = TaskStatus::Paused;
                    t.checkpoint = Some(error_text.clone());
                    t.last_error = Some(short_error.clone());
                    t.next_attempt_at = None;
                    t.updated_at = finished.max(t.created_at);
                })?;
                return Err(TaskRunError::Turn(err));
            }
            let retryable = config.tasks.auto_resume
                && task.attempts < config.tasks.max_attempts.max(1)
                && task.deadline_at.is_none_or(|deadline| finished < deadline);
            let mut final_err = TaskRunError::Turn(err);
            if retryable {
                let next = finished.saturating_add(pico_store::tasks::backoff_secs(task.attempts));
                store.update(id, |t| {
                    t.status = TaskStatus::Interrupted;
                    t.checkpoint = Some(error_text.clone());
                    t.last_error = Some(short_error.clone());
                    t.next_attempt_at = Some(next);
                    t.updated_at = finished.max(t.created_at);
                })?;
            } else {
                store.update(id, |t| {
                    t.status = TaskStatus::Failed;
                    t.checkpoint = Some(error_text.clone());
                    t.last_error = Some(short_error.clone());
                    t.next_attempt_at = None;
                    t.updated_at = finished.max(t.created_at);
                })?;
                if task.attempts >= config.tasks.max_attempts.max(1) {
                    final_err = TaskRunError::Invalid(format!(
                        "retry ceiling reached after {} attempt(s): {short_error}",
                        task.attempts
                    ));
                }
            }
            Err(final_err)
        }
    }
}

/// Ids of interrupted/paused tasks eligible for startup auto-resume, sorted
/// by id for deterministic sequential execution. Respects deadlines, retry
/// backoff and pending reconciliation.
pub fn auto_resume_ids(data_dir: &Path, max_attempts: u32) -> Result<Vec<String>, StoreError> {
    auto_resume_ids_at(data_dir, max_attempts, now_secs())
}

/// Deterministic variant of [`auto_resume_ids`] for tests and planning.
pub fn auto_resume_ids_at(
    data_dir: &Path,
    max_attempts: u32,
    now: u64,
) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let mut ids: Vec<String> = store
        .list()
        .into_iter()
        .filter(|task| TaskStore::resume_eligible(task, now, max_attempts))
        .map(|task| task.id)
        .collect();
    ids.sort();
    Ok(ids)
}

/// Maximum bytes of a task notification summary.
pub const MAX_NOTIFICATION_BYTES: usize = 1024;

/// One deduplicated task notification to enqueue through the durable outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNotification {
    pub task_id: String,
    pub chat_id: i64,
    pub text: String,
    pub restart: bool,
}

fn snippet(text: &str, max_bytes: usize) -> String {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    if end < text.len() {
        format!("{}…", &text[..end])
    } else {
        text[..end].to_string()
    }
}

/// Create a background task bound to the originating authorized chat.
pub fn add_background_task(
    data_dir: &Path,
    prompt: &str,
    chat_id: i64,
    now: u64,
    timeout_secs: u64,
) -> Result<Task, StoreError> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(StoreError::invalid("background prompt must not be empty"));
    }
    if prompt.len() > MAX_TITLE_BYTES {
        return Err(StoreError::invalid(format!(
            "background prompt exceeds {MAX_TITLE_BYTES} bytes"
        )));
    }
    let store = open_store(data_dir)?;
    let id = new_task_id(&store)?;
    let mut task = Task::new(id, prompt, now);
    task.notify_chat_id = Some(chat_id);
    task.deadline_at = Some(now.saturating_add(timeout_secs.max(1)));
    store.put(&task)?;
    Ok(task)
}

/// Human-readable bounded status line for `/task status`.
pub fn task_status_text(task: &Task) -> String {
    let mut text = format!(
        "task {} status={} attempts={} title={}",
        task.id,
        status_str(task.status),
        task.attempts,
        bound_title(&task.title)
    );
    if let Some(deadline) = task.deadline_at {
        text.push_str(&format!(" deadline_at={deadline}"));
    }
    if let Some(result) = &task.result {
        text.push_str(&format!(" result={}", snippet(result, 240)));
    } else if let Some(error) = &task.last_error {
        text.push_str(&format!(" error={}", snippet(error, 240)));
    }
    snippet(&text, MAX_NOTIFICATION_BYTES)
}

/// Return the terminal notification for `task` unless it was already sent.
/// Only Done/Failed/Blocked are terminal user-facing states.
pub fn pending_notification(task: &Task) -> Option<TaskNotification> {
    if task.notified {
        return None;
    }
    let chat_id = task.notify_chat_id?;
    if !matches!(
        task.status,
        TaskStatus::Done | TaskStatus::Failed | TaskStatus::Blocked
    ) {
        return None;
    }
    let detail = if task.status == TaskStatus::Done {
        task.result
            .as_deref()
            .or(task.checkpoint.as_deref())
            .or(task.last_error.as_deref())
    } else {
        task.last_error
            .as_deref()
            .or(task.checkpoint.as_deref())
            .or(task.result.as_deref())
    }
    .unwrap_or("");
    let mut text = format!(
        "task {} {}: {}",
        task.id,
        status_str(task.status),
        bound_title(&task.title)
    );
    if !detail.is_empty() {
        text.push_str(" — ");
        text.push_str(&snippet(detail, 400));
    }
    Some(TaskNotification {
        task_id: task.id.clone(),
        chat_id,
        text: snippet(&text, MAX_NOTIFICATION_BYTES),
        restart: false,
    })
}

/// Return the one-shot restart notice for a background task interrupted by a
/// process restart.
pub fn pending_restart_notice(task: &Task) -> Option<TaskNotification> {
    if task.restart_notified {
        return None;
    }
    let chat_id = task.notify_chat_id?;
    if task.status != TaskStatus::Interrupted {
        return None;
    }
    let text = format!(
        "task {} interrupted by restart: {}; use /task resume {}",
        task.id,
        bound_title(&task.title),
        task.id
    );
    Some(TaskNotification {
        task_id: task.id.clone(),
        chat_id,
        text: snippet(&text, MAX_NOTIFICATION_BYTES),
        restart: true,
    })
}

/// Record that a terminal notification (or restart notice) was enqueued.
pub fn mark_notified(data_dir: &Path, id: &str, restart: bool, now: u64) -> Result<(), StoreError> {
    let store = open_store(data_dir)?;
    let current = store.get(id)?;
    store.update(id, |t| {
        if restart {
            t.restart_notified = true;
        } else {
            t.notified = true;
        }
        t.updated_at = now.max(current.created_at).max(t.created_at);
    })?;
    Ok(())
}

/// `/task stop <id>`: mark a runnable task Paused (the daemon also cancels
/// its active turn token). Terminal tasks cannot be stopped.
pub fn stop_task(data_dir: &Path, id: &str, now: u64) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let task = store.get(id)?;
    if matches!(task.status, TaskStatus::Done | TaskStatus::Failed) {
        return Err(StoreError::invalid(format!(
            "task {id:?} is already {}",
            status_str(task.status)
        )));
    }
    store.update(id, |t| {
        t.status = TaskStatus::Paused;
        t.next_attempt_at = None;
        t.last_error = Some("stopped by owner".to_string());
        t.updated_at = now.max(t.created_at);
    })?;
    Ok(vec![format!("stopped {id}")])
}

/// `/task resume <id>`: validate eligibility and leave the task Paused so the
/// sequential background worker can pick it up. Blocked/uncertain tasks must
/// be reconciled first.
pub fn prepare_resume_task(data_dir: &Path, id: &str, now: u64) -> Result<Task, StoreError> {
    let store = open_store(data_dir)?;
    let task = store.get(id)?;
    if task.has_pending_reconciliation() {
        return Err(StoreError::invalid(format!(
            "task {id:?} has an uncertain side effect and requires reconciliation"
        )));
    }
    match task.status {
        TaskStatus::Pending | TaskStatus::Paused | TaskStatus::Interrupted => {}
        other => {
            return Err(StoreError::invalid(format!(
                "task {id:?} cannot be resumed from status {}",
                status_str(other)
            )));
        }
    }
    let updated = store.update(id, |t| {
        t.status = TaskStatus::Paused;
        t.next_attempt_at = None;
        t.updated_at = now.max(t.created_at);
    })?;
    Ok(updated)
}

/// Restore a task status after a failed background queue submission.
pub fn restore_task_status(
    data_dir: &Path,
    id: &str,
    status: TaskStatus,
    now: u64,
) -> Result<(), StoreError> {
    let store = open_store(data_dir)?;
    store.update(id, |t| {
        t.status = status;
        t.updated_at = now.max(t.created_at);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pico_store::tasks::{
        backoff_secs, ReconciliationStatus, StepCheckpoint, StepState, TaskStep,
        MAX_STEP_CHECKPOINTS,
    };

    #[test]
    fn add_list_show_resume_abandon_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();

        let added = add(data, "  Write the report  ").unwrap();
        assert!(added[0].starts_with("added task-"), "{added:?}");
        let id = added[0].split_once(' ').unwrap().1.to_string();

        let lines = list(data).unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains(&id), "{lines:?}");
        assert!(lines[0].contains("pending"), "{lines:?}");
        assert!(lines[0].contains("attempts=0"), "{lines:?}");
        assert!(lines[0].contains("Write the report"), "{lines:?}");

        let shown = show(data, &id).unwrap().join("\n");
        let parsed: serde_json::Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(parsed["status"], "pending");
        assert_eq!(parsed["title"], "Write the report");
        assert_eq!(parsed["version"], pico_store::tasks::TASK_FORMAT_VERSION);

        assert_eq!(resume(data, &id).unwrap(), vec![format!("resumed {id}")]);
        let store = open_store(data).unwrap();
        assert_eq!(store.get(&id).unwrap().status, TaskStatus::Running);
        // Running tasks cannot be resumed again.
        assert!(resume(data, &id).is_err());

        assert_eq!(abandon(data, &id).unwrap(), vec![format!("abandoned {id}")]);
        let task = store.get(&id).unwrap();
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(task
            .checkpoint
            .as_deref()
            .unwrap_or("")
            .contains("abandoned"));
        // Failed tasks cannot be resumed.
        assert!(resume(data, &id).is_err());
    }

    #[test]
    fn paused_and_interrupted_can_resume_and_bad_ids_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let store = open_store(data).unwrap();
        for (id, status) in [
            ("p", TaskStatus::Paused),
            ("i", TaskStatus::Interrupted),
            ("d", TaskStatus::Done),
            ("b", TaskStatus::Blocked),
        ] {
            let mut task = Task::new(id, "T", 100);
            task.status = status;
            task.attempts = 1;
            store.put(&task).unwrap();
        }
        assert!(resume(data, "p").is_ok());
        assert!(resume(data, "i").is_ok());
        assert!(resume(data, "d").is_err());
        assert!(resume(data, "b").is_err());
        assert!(show(data, "../escape").is_err());
        assert!(resume(data, "missing").is_err());
        assert!(add(data, "   ").is_err());
        assert!(add(data, &"x".repeat(MAX_TITLE_BYTES + 1)).is_err());
    }

    #[test]
    fn list_bounds_long_titles() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let store = open_store(data).unwrap();
        let task = Task::new("long", "é".repeat(100), 1);
        store.put(&task).unwrap();
        let lines = list(data).unwrap();
        assert!(lines[0].contains('…'), "{lines:?}");
        assert!(lines[0].len() < 300, "{}", lines[0].len());
    }

    #[test]
    fn task_prompt_includes_title_and_only_remaining_steps() {
        let mut task = Task::new("p", "Ship v17", 1);
        task.steps = vec![
            TaskStep {
                label: "write code".to_string(),
                done: true,
            },
            TaskStep {
                label: "run tests".to_string(),
                done: false,
            },
            TaskStep {
                label: "push branch".to_string(),
                done: false,
            },
        ];
        let prompt = task_prompt(&task);
        assert!(prompt.starts_with("Ship v17"), "{prompt}");
        assert!(prompt.contains("- run tests"), "{prompt}");
        assert!(prompt.contains("- push branch"), "{prompt}");
        assert!(!prompt.contains("write code"), "{prompt}");
    }

    #[test]
    fn checkpoint_cap_and_auto_resume_filtering() {
        let capped = bound_checkpoint(&"x".repeat(MAX_CHECKPOINT_BYTES + 100));
        assert_eq!(capped.len(), MAX_CHECKPOINT_BYTES);
        let unicode = bound_checkpoint(&"é".repeat(MAX_CHECKPOINT_BYTES));
        assert!(unicode.len() <= MAX_CHECKPOINT_BYTES);
        assert!(unicode.is_char_boundary(unicode.len()));

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let store = open_store(data).unwrap();
        let make = |id: &str, status: TaskStatus, attempts: u32| {
            let mut t = Task::new(id, "T", 1);
            t.status = status;
            t.attempts = attempts;
            t
        };
        store
            .put(&make("a-int", TaskStatus::Interrupted, 1))
            .unwrap();
        store.put(&make("b-paused", TaskStatus::Paused, 0)).unwrap();
        store
            .put(&make("c-exhausted", TaskStatus::Paused, 2))
            .unwrap();
        store
            .put(&make("d-pending", TaskStatus::Pending, 0))
            .unwrap();
        assert_eq!(
            auto_resume_ids(data, 2).unwrap(),
            vec!["a-int".to_string(), "b-paused".to_string()]
        );
        assert_eq!(auto_resume_ids(data, 1).unwrap(), vec!["b-paused"]);
    }

    #[test]
    fn crash_before_tool_dispatch_result_creates_uncertain_side_effect() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let store = open_store(data).unwrap();
        let mut task = Task::new("side", "Deploy", 100);
        task.status = TaskStatus::Running;
        task.attempts = 1;
        let step = task
            .begin_step_dispatch(
                "terminal",
                Some("sha256:in"),
                Some("terminal:abc"),
                false,
                101,
            )
            .unwrap();
        task.updated_at = 101;
        store.put(&task).unwrap();
        // Simulate a process kill: the checkpoint is InFlight on disk.
        drop(store);
        let store = open_store(data).unwrap();
        let recovered = store.recover_interrupted().unwrap();
        assert_eq!(recovered.len(), 1);
        let task = store.get("side").unwrap();
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(task.attempts, 2);
        let cp = TaskStore::latest_step(&task, step).unwrap();
        assert_eq!(cp.state, StepState::Uncertain);
        assert_eq!(cp.reconciliation, ReconciliationStatus::Pending);
        assert!(task.has_pending_reconciliation());
        // Not auto-resumed and refused by the runner until reconciled.
        assert!(auto_resume_ids_at(data, 5, 10_000).unwrap().is_empty());
        // Approval resolves it to paused/resumable; no side effect is replayed.
        let out = reconcile(data, "side", true, Some("owner verified deploy")).unwrap();
        assert!(out[0].contains("reconciled"), "{out:?}");
        let task = store.get("side").unwrap();
        assert_eq!(task.status, TaskStatus::Paused);
        let cp = TaskStore::latest_step(&task, step).unwrap();
        assert_eq!(cp.state, StepState::Succeeded);
        assert_eq!(cp.reconciliation, ReconciliationStatus::Reconciled);
        assert_eq!(
            auto_resume_ids_at(data, 5, 10_000).unwrap(),
            vec!["side".to_string()]
        );
    }

    #[test]
    fn crash_before_read_only_tool_dispatch_is_safely_retryable() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let store = open_store(data).unwrap();
        let mut task = Task::new("read", "Inspect", 100);
        task.status = TaskStatus::Running;
        task.attempts = 1;
        let step = task
            .begin_step_dispatch(
                "read_file",
                Some("sha256:in"),
                Some("read_file:x"),
                true,
                101,
            )
            .unwrap();
        task.updated_at = 101;
        store.put(&task).unwrap();
        let recovered = store.recover_interrupted().unwrap();
        assert_eq!(recovered.len(), 1);
        let task = store.get("read").unwrap();
        assert_eq!(task.status, TaskStatus::Interrupted);
        let cp = TaskStore::latest_step(&task, step).unwrap();
        assert_eq!(cp.state, StepState::Failed);
        assert_eq!(cp.reconciliation, ReconciliationStatus::NotNeeded);
        assert!(!task.has_pending_reconciliation());
        assert_eq!(
            auto_resume_ids_at(data, 5, 10_000).unwrap(),
            vec!["read".to_string()]
        );
    }

    #[test]
    fn durable_result_boundary_is_not_rerun_after_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let store = open_store(data).unwrap();
        let mut task = Task::new("done", "Ship", 100);
        task.status = TaskStatus::Running;
        task.updated_at = 100;
        store.put(&task).unwrap();
        // Crash before the durable result write: task recovers as interrupted.
        let recovered = store.recover_interrupted().unwrap();
        assert_eq!(recovered[0].status, TaskStatus::Interrupted);
        // Now simulate a completed turn: result boundary is atomic on disk.
        let mut completed = store.get("done").unwrap();
        completed.status = TaskStatus::Done;
        completed.result = Some("final answer".to_string());
        completed.checkpoint = Some("final answer".to_string());
        completed.updated_at = 101;
        store.put(&completed).unwrap();
        drop(store);
        let reopened = open_store(data).unwrap();
        let task = reopened.get("done").unwrap();
        assert_eq!(task.status, TaskStatus::Done);
        assert_eq!(task.result.as_deref(), Some("final answer"));
        assert!(recovered.iter().all(|t| t.status != TaskStatus::Running));
        // Done tasks are terminal and not auto-resumed.
        assert!(auto_resume_ids_at(data, 5, 10_000).unwrap().is_empty());
        // Recovery after the result boundary does not touch completed work.
        assert!(reopened.recover_interrupted().unwrap().is_empty());
    }

    #[test]
    fn deadlines_backoff_and_retry_eligibility() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let store = open_store(data).unwrap();
        let mut task = Task::new("delay", "Retry me", 100);
        task.status = TaskStatus::Interrupted;
        task.attempts = 1;
        task.next_attempt_at = Some(100 + backoff_secs(1));
        store.put(&task).unwrap();
        assert!(auto_resume_ids_at(data, 3, 100).unwrap().is_empty());
        assert_eq!(
            auto_resume_ids_at(data, 3, 100 + backoff_secs(1)).unwrap(),
            vec!["delay".to_string()]
        );
        // Backoff is bounded.
        assert_eq!(backoff_secs(1), 5);
        assert_eq!(backoff_secs(2), 10);
        assert_eq!(backoff_secs(100), pico_store::tasks::BACKOFF_MAX_SECS);
        // Past deadline is never eligible.
        task.deadline_at = Some(150);
        store.put(&task).unwrap();
        assert!(auto_resume_ids_at(data, 3, 200).unwrap().is_empty());
    }

    #[test]
    fn step_checkpoints_compact_and_stay_bounded() {
        let mut task = Task::new("compact", "T", 1);
        for i in 0..(MAX_STEP_CHECKPOINTS + 50) {
            TaskStore::append_step_checkpoint(
                &mut task,
                StepCheckpoint {
                    step_index: i + 1,
                    label: "tool".to_string(),
                    state: StepState::Succeeded,
                    attempts: 1,
                    input_ref: None,
                    result_ref: None,
                    idempotency_key: None,
                    reconciliation: ReconciliationStatus::NotNeeded,
                    safe_to_retry: true,
                    updated_at: i as u64 + 2,
                },
            )
            .unwrap();
        }
        assert!(task.step_checkpoints.len() <= MAX_STEP_CHECKPOINTS);
        // Pending reconciliation records are never compacted away.
        let mut task = Task::new("pending", "T", 1);
        for _ in 0..MAX_STEP_CHECKPOINTS {
            TaskStore::append_step_checkpoint(
                &mut task,
                StepCheckpoint {
                    step_index: 1,
                    label: "tool".to_string(),
                    state: StepState::Uncertain,
                    attempts: 1,
                    input_ref: None,
                    result_ref: None,
                    idempotency_key: None,
                    reconciliation: ReconciliationStatus::Pending,
                    safe_to_retry: false,
                    updated_at: 1,
                },
            )
            .unwrap();
        }
        assert!(TaskStore::append_step_checkpoint(
            &mut task,
            StepCheckpoint {
                step_index: 2,
                label: "tool".to_string(),
                state: StepState::Succeeded,
                attempts: 1,
                input_ref: None,
                result_ref: None,
                idempotency_key: None,
                reconciliation: ReconciliationStatus::NotNeeded,
                safe_to_retry: true,
                updated_at: 2,
            }
        )
        .is_err());
    }

    #[test]
    fn notification_dedupe_and_restart_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let task = add_background_task(data, "Summarize logs", 77, 100, 60).unwrap();
        assert_eq!(task.notify_chat_id, Some(77));
        assert_eq!(task.deadline_at, Some(160));
        let store = open_store(data).unwrap();
        // Pending tasks do not notify.
        assert!(pending_notification(&task).is_none());
        store
            .update(&task.id, |t| {
                t.status = TaskStatus::Done;
                t.result = Some("all clear".to_string());
                t.updated_at = 101;
            })
            .unwrap();
        let done = store.get(&task.id).unwrap();
        let notice = pending_notification(&done).unwrap();
        assert_eq!(notice.chat_id, 77);
        assert!(notice.text.contains("task ") && notice.text.contains("done"));
        assert!(notice.text.contains("all clear"));
        mark_notified(data, &task.id, false, 102).unwrap();
        let done = store.get(&task.id).unwrap();
        // Once per dedupe policy.
        assert!(pending_notification(&done).is_none());

        // Restart notice is one-shot and only for interrupted tasks.
        store
            .update(&task.id, |t| {
                t.status = TaskStatus::Interrupted;
                t.updated_at = 103;
            })
            .unwrap();
        let interrupted = store.get(&task.id).unwrap();
        let restart = pending_restart_notice(&interrupted).unwrap();
        assert!(restart.restart);
        assert!(restart.text.contains("/task resume"));
        mark_notified(data, &task.id, true, 104).unwrap();
        let interrupted = store.get(&task.id).unwrap();
        assert!(pending_restart_notice(&interrupted).is_none());

        // Failed/blocked tasks also notify once.
        store
            .update(&task.id, |t| {
                t.status = TaskStatus::Failed;
                t.notified = false;
                t.last_error = Some("boom".to_string());
                t.updated_at = 105;
            })
            .unwrap();
        let failed = store.get(&task.id).unwrap();
        let notice = pending_notification(&failed).unwrap();
        assert!(notice.text.contains("failed") && notice.text.contains("boom"));
        // Notification text stays bounded.
        assert!(notice.text.len() <= MAX_NOTIFICATION_BYTES);
    }

    #[test]
    fn background_task_stop_and_resume_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let task = add_background_task(data, "Analyze disk", 77, 100, 60).unwrap();
        assert!(add_background_task(data, "  ", 77, 100, 60).is_err());
        assert_eq!(
            stop_task(data, &task.id, 101).unwrap(),
            vec![format!("stopped {}", task.id)]
        );
        let stopped = open_store(data).unwrap().get(&task.id).unwrap();
        assert_eq!(stopped.status, TaskStatus::Paused);
        // Resuming leaves the task Paused for the sequential worker.
        let resumed = prepare_resume_task(data, &task.id, 102).unwrap();
        assert_eq!(resumed.status, TaskStatus::Paused);
        // Task status text is bounded and includes state.
        let text = task_status_text(&resumed);
        assert!(text.contains("status=paused"), "{text}");
        assert!(text.len() <= MAX_NOTIFICATION_BYTES);
        // Done tasks cannot be stopped or resumed.
        let store = open_store(data).unwrap();
        store
            .update(&task.id, |t| {
                t.status = TaskStatus::Done;
                t.updated_at = 103;
            })
            .unwrap();
        assert!(stop_task(data, &task.id, 104).is_err());
        assert!(prepare_resume_task(data, &task.id, 104).is_err());
    }

    #[test]
    fn safe_tool_classification_is_conservative() {
        assert!(tool_is_safe_to_retry("read_file"));
        assert!(!tool_is_safe_to_retry("write_file"));
        assert!(!tool_is_safe_to_retry("terminal"));
        assert!(!tool_is_safe_to_retry("ssh_exec"));
    }
}
