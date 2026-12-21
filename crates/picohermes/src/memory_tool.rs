//! `MemoryBackend` over `MemoryFile` plus the pending-proposal store under
//! `data_dir/pending/`. `propose` never touches `MEMORY.md`/`USER.md`; only an
//! explicit owner `memory confirm <id>` applies a pending change.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pico_store::fsutil::{atomic_write, ensure_dir_700};
use pico_store::memory::revision_of;
use pico_store::{MemoryFile, StoreError};
use pico_tools::memory::{MemoryBackend, MemoryScope};
use serde::{Deserialize, Serialize};

use crate::paths::{now_unix, RuntimePaths};

/// Upper bound on a pending-proposal Telegram/stderr notice.
pub const NOTICE_MAX_BYTES: usize = 512;

/// One pending memory proposal stored as `pending/memory-<id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMemory {
    pub id: String,
    pub scope: String,
    pub action: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    pub created: u64,
}

pub fn truncate_notice(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes.saturating_sub(1);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push('…');
    out
}

pub fn pending_dir(paths: &RuntimePaths) -> PathBuf {
    paths.data_dir.join("pending")
}

fn validate_pending_id(id: &str) -> Result<(), StoreError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(StoreError::invalid(format!("invalid pending id: {id:?}")));
    }
    Ok(())
}

pub fn pending_path(paths: &RuntimePaths, id: &str) -> Result<PathBuf, StoreError> {
    validate_pending_id(id)?;
    Ok(pending_dir(paths).join(format!("memory-{id}.json")))
}

fn scope_path(paths: &RuntimePaths, scope: &str) -> Result<PathBuf, StoreError> {
    match scope {
        "memory" => Ok(paths.memory_md.clone()),
        "user" => Ok(paths.user_md.clone()),
        other => Err(StoreError::invalid(format!(
            "invalid memory scope: {other:?}"
        ))),
    }
}

/// Persist a pending proposal without creating or modifying any memory file.
pub fn propose_pending(
    paths: &RuntimePaths,
    scope: MemoryScope,
    action: &str,
    text: &str,
    old: Option<&str>,
) -> Result<PendingMemory, StoreError> {
    if !matches!(action, "add" | "replace" | "remove") {
        return Err(StoreError::invalid(format!(
            "invalid memory proposal action: {action:?}"
        )));
    }
    if text.is_empty() {
        return Err(StoreError::invalid(
            "memory proposal text must not be empty",
        ));
    }
    if action == "replace" && old.map(str::is_empty).unwrap_or(true) {
        return Err(StoreError::invalid(
            "memory replace proposal requires non-empty old text",
        ));
    }
    let created = now_unix();
    let key = format!(
        "{}\0{}\0{}\0{}\0{}",
        scope.as_str(),
        action,
        text,
        old.unwrap_or(""),
        created
    );
    let id = format!("m-{:016x}", revision_of(&key));
    let record = PendingMemory {
        id: id.clone(),
        scope: scope.as_str().to_string(),
        action: action.to_string(),
        text: text.to_string(),
        old: old.map(str::to_string),
        created,
    };
    let path = pending_path(paths, &id)?;
    ensure_dir_700(&pending_dir(paths))?;
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|e| StoreError::invalid(format!("cannot serialize pending proposal: {e}")))?;
    atomic_write(&path, &bytes)?;
    Ok(record)
}

pub fn read_pending(paths: &RuntimePaths, id: &str) -> Result<PendingMemory, StoreError> {
    let path = pending_path(paths, id)?;
    if !path.exists() {
        return Err(StoreError::invalid(format!(
            "pending memory proposal not found: {id}"
        )));
    }
    let bytes = std::fs::read(&path)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| StoreError::corruption(format!("invalid pending memory file: {e}")))
}

pub fn list_pending(paths: &RuntimePaths) -> Vec<PendingMemory> {
    let dir = pending_dir(paths);
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.starts_with("memory-") || path.extension().and_then(|e| e.to_str()) != Some("json")
        {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(record) = serde_json::from_slice::<PendingMemory>(&bytes) {
                out.push(record);
            }
        }
    }
    out.sort_by(|a, b| a.created.cmp(&b.created).then(a.id.cmp(&b.id)));
    out
}

/// Apply a pending proposal via `MemoryFile` with a revision check and delete
/// the pending file. Returns the record and the new memory revision.
pub fn confirm_pending(paths: &RuntimePaths, id: &str) -> Result<(PendingMemory, u64), StoreError> {
    let record = read_pending(paths, id)?;
    let path = scope_path(paths, &record.scope)?;
    let mut file = MemoryFile::open_default(&path)?;
    let revision = file.revision();
    let next = match record.action.as_str() {
        "add" => file.add(&record.text, revision)?,
        "replace" => {
            let old = record.old.as_deref().unwrap_or("");
            file.replace(old, &record.text, revision)?
        }
        "remove" => file.remove(&record.text, revision)?,
        other => {
            return Err(StoreError::invalid(format!(
                "invalid pending memory action: {other:?}"
            )))
        }
    };
    let pending = pending_path(paths, id)?;
    let _ = std::fs::remove_file(&pending);
    Ok((record, next))
}

/// Drop a pending proposal without touching any memory file.
pub fn reject_pending(paths: &RuntimePaths, id: &str) -> Result<PendingMemory, StoreError> {
    let record = read_pending(paths, id)?;
    let pending = pending_path(paths, id)?;
    std::fs::remove_file(&pending)?;
    Ok(record)
}

/// `pico_tools::MemoryBackend` used by the model `memory` tool.
pub struct MemoryToolBackend {
    paths: RuntimePaths,
    notices: Arc<Mutex<Vec<String>>>,
}

impl MemoryToolBackend {
    pub fn new(paths: RuntimePaths, notices: Arc<Mutex<Vec<String>>>) -> Self {
        Self { paths, notices }
    }

    fn target_path(&self, scope: MemoryScope) -> &Path {
        match scope {
            MemoryScope::Memory => &self.paths.memory_md,
            MemoryScope::User => &self.paths.user_md,
        }
    }
}

impl MemoryBackend for MemoryToolBackend {
    fn show(&mut self, scope: MemoryScope) -> Result<String, String> {
        let path = self.target_path(scope);
        // Never create the memory file just to show it.
        if !path.exists() {
            return Ok(String::new());
        }
        let file = MemoryFile::open_default(path).map_err(|e| e.to_string())?;
        Ok(file.content().to_string())
    }

    fn propose(
        &mut self,
        scope: MemoryScope,
        action: &str,
        text: &str,
        old: Option<&str>,
    ) -> Result<String, String> {
        let record =
            propose_pending(&self.paths, scope, action, text, old).map_err(|e| e.to_string())?;
        let notice = format!(
            "pending memory proposal {}: scope={} action={}; confirm with `picohermes memory confirm {}` or reject with `picohermes memory reject {}`",
            record.id, record.scope, record.action, record.id, record.id
        );
        if let Ok(mut notices) = self.notices.lock() {
            notices.push(truncate_notice(&notice, NOTICE_MAX_BYTES));
        }
        Ok(record.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn paths_for(root: &Path) -> RuntimePaths {
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
            data.display(),
            work.display(),
            key.display(),
            token.display()
        );
        let config = crate::config::Config::parse_str(&text).unwrap();
        RuntimePaths::from_config(&config)
    }

    #[test]
    fn propose_creates_pending_file_and_leaves_memory_untouched() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_for(tmp.path());
        let notices = Arc::new(Mutex::new(Vec::new()));
        let mut backend = MemoryToolBackend::new(paths.clone(), notices.clone());
        let id = backend
            .propose(MemoryScope::Memory, "add", "prefers terse replies", None)
            .unwrap();
        assert!(pending_path(&paths, &id).unwrap().is_file());
        assert!(!paths.memory_md.exists());
        let record = read_pending(&paths, &id).unwrap();
        assert_eq!(record.action, "add");
        assert_eq!(record.scope, "memory");
        assert_eq!(record.text, "prefers terse replies");
        let queued = notices.lock().unwrap().clone();
        assert_eq!(queued.len(), 1);
        assert!(queued[0].contains(&id));
        assert!(queued[0].contains("memory confirm"));
        // show never creates the file either.
        assert_eq!(backend.show(MemoryScope::Memory).unwrap(), "");
        assert!(!paths.memory_md.exists());
    }

    #[test]
    fn confirm_applies_add_replace_remove() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_for(tmp.path());
        let notices = Arc::new(Mutex::new(Vec::new()));
        let mut backend = MemoryToolBackend::new(paths.clone(), notices);
        let id = backend
            .propose(MemoryScope::Memory, "add", "lab host is pve", None)
            .unwrap();
        let (_, rev) = confirm_pending(&paths, &id).unwrap();
        assert!(!pending_path(&paths, &id).unwrap().exists());
        let content = std::fs::read_to_string(&paths.memory_md).unwrap();
        assert!(content.contains("lab host is pve"));
        assert_eq!(rev, revision_of(&content));

        let id = backend
            .propose(
                MemoryScope::Memory,
                "replace",
                "lab host is pve-2",
                Some("lab host is pve"),
            )
            .unwrap();
        confirm_pending(&paths, &id).unwrap();
        let content = std::fs::read_to_string(&paths.memory_md).unwrap();
        assert!(content.contains("lab host is pve-2"));

        let id = backend
            .propose(MemoryScope::Memory, "remove", "lab host is pve-2", None)
            .unwrap();
        confirm_pending(&paths, &id).unwrap();
        let content = std::fs::read_to_string(&paths.memory_md).unwrap();
        assert!(!content.contains("lab host is pve-2"));
    }

    #[test]
    fn reject_drops_pending_without_applying() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_for(tmp.path());
        let notices = Arc::new(Mutex::new(Vec::new()));
        let mut backend = MemoryToolBackend::new(paths.clone(), notices);
        let id = backend
            .propose(MemoryScope::User, "add", "likes rust", None)
            .unwrap();
        assert_eq!(list_pending(&paths).len(), 1);
        let record = reject_pending(&paths, &id).unwrap();
        assert_eq!(record.scope, "user");
        assert!(!pending_path(&paths, &id).unwrap().exists());
        assert!(!paths.user_md.exists());
        assert!(list_pending(&paths).is_empty());
        assert!(reject_pending(&paths, &id).is_err());
        assert!(pending_path(&paths, "../escape").is_err());
    }

    #[test]
    fn list_pending_reports_records_newest_last() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_for(tmp.path());
        let _ = propose_pending(&paths, MemoryScope::Memory, "add", "one", None).unwrap();
        let second = propose_pending(&paths, MemoryScope::User, "add", "two", None).unwrap();
        let all = list_pending(&paths);
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|p| p.id == second.id));
    }
}
