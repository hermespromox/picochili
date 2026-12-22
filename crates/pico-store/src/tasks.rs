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
}

/// A file that could not be loaded while listing tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedTask {
    pub file: String,
    pub reason: String,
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
    pub fn recover_interrupted(&self) -> Result<Vec<Task>, StoreError> {
        let mut recovered = Vec::new();
        for book in self.list_report().tasks {
            if book.status != TaskStatus::Running {
                continue;
            }
            let mut task = book;
            task.status = TaskStatus::Interrupted;
            task.attempts = task.attempts.saturating_add(1);
            self.put(&task)?;
            recovered.push(task);
        }
        recovered.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(recovered)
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
        Task {
            id: id.to_owned(),
            title: format!("Task {id}"),
            status: TaskStatus::Pending,
            steps: vec![
                TaskStep {
                    label: "first".to_owned(),
                    done: false,
                },
                TaskStep {
                    label: "second".to_owned(),
                    done: false,
                },
            ],
            checkpoint: Some("cp-0".to_owned()),
            attempts: 0,
            created_at: 100,
            updated_at: 100,
        }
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
