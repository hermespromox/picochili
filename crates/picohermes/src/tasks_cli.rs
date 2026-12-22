//! Persistent task CLI (`picohermes tasks ...`) backed by
//! `pico_store::tasks::TaskStore` at `<data_dir>/tasks`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pico_store::tasks::{Task, TaskStatus, TaskStore, MAX_ID_BYTES, MAX_TITLE_BYTES};
use pico_store::StoreError;

const MAX_LIST_TITLE_BYTES: usize = 120;

static TASK_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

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

fn new_task_id(store: &TaskStore) -> Result<String, StoreError> {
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
    let task = Task {
        id: id.clone(),
        title: title.to_string(),
        status: TaskStatus::Pending,
        steps: Vec::new(),
        checkpoint: None,
        attempts: 0,
        created_at: now,
        updated_at: now,
    };
    store.put(&task)?;
    Ok(vec![format!("added {id}")])
}

/// `tasks resume <id>`: Pending/Paused/Interrupted -> Running.
pub fn resume(data_dir: &Path, id: &str) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let task = store.get(id)?;
    match task.status {
        TaskStatus::Pending | TaskStatus::Paused | TaskStatus::Interrupted => {}
        other => {
            return Err(StoreError::invalid(format!(
                "task {id:?} cannot be resumed from status {}",
                status_str(other)
            )));
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .max(task.created_at);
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
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .max(task.created_at);
    store.update(id, |t| {
        t.status = TaskStatus::Failed;
        t.checkpoint = Some(format!("abandoned via CLI at {now}"));
        t.updated_at = now;
    })?;
    Ok(vec![format!("abandoned {id}")])
}

#[cfg(test)]
mod tests {
    use super::*;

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
        ] {
            store
                .put(&Task {
                    id: id.to_string(),
                    title: "T".to_string(),
                    status,
                    steps: Vec::new(),
                    checkpoint: None,
                    attempts: 1,
                    created_at: 100,
                    updated_at: 100,
                })
                .unwrap();
        }
        assert!(resume(data, "p").is_ok());
        assert!(resume(data, "i").is_ok());
        assert!(resume(data, "d").is_err());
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
        store
            .put(&Task {
                id: "long".to_string(),
                title: "é".repeat(100),
                status: TaskStatus::Pending,
                steps: Vec::new(),
                checkpoint: None,
                attempts: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let lines = list(data).unwrap();
        assert!(lines[0].contains('…'), "{lines:?}");
        assert!(lines[0].len() < 300, "{}", lines[0].len());
    }
}
