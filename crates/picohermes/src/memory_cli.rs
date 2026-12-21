//! `memory show|add|replace|remove` with revision-checked atomic writes.

use pico_store::{MemoryFile, StoreError};

use crate::paths::RuntimePaths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryTarget {
    Memory,
    User,
}

impl MemoryTarget {
    pub fn parse(value: &str) -> Result<Self, StoreError> {
        match value.to_ascii_lowercase().as_str() {
            "memory" | "memory.md" => Ok(Self::Memory),
            "user" | "user.md" => Ok(Self::User),
            other => Err(StoreError::invalid(format!(
                "memory target must be `memory` or `user`, got `{other}`"
            ))),
        }
    }

    fn path(self, paths: &RuntimePaths) -> std::path::PathBuf {
        match self {
            Self::Memory => paths.memory_md.clone(),
            Self::User => paths.user_md.clone(),
        }
    }
}

pub fn show(paths: &RuntimePaths, target: MemoryTarget) -> Result<Vec<String>, StoreError> {
    let path = target.path(paths);
    let file = MemoryFile::open_default(&path)?;
    let mut lines = vec![format!("revision={}", file.revision())];
    if file.is_empty() {
        lines.push("(empty)".to_string());
    } else {
        lines.extend(file.content().lines().map(str::to_string));
    }
    Ok(lines)
}

fn expected_or_current(file: &MemoryFile, expected: Option<u64>) -> u64 {
    expected.unwrap_or_else(|| file.revision())
}

pub fn add(
    paths: &RuntimePaths,
    target: MemoryTarget,
    text: &str,
    expected_revision: Option<u64>,
) -> Result<Vec<String>, StoreError> {
    let mut file = MemoryFile::open_default(&target.path(paths))?;
    let revision = expected_or_current(&file, expected_revision);
    let next = file.add(text, revision)?;
    Ok(vec![format!("revision={next}")])
}

pub fn replace(
    paths: &RuntimePaths,
    target: MemoryTarget,
    old: &str,
    new: &str,
    expected_revision: Option<u64>,
) -> Result<Vec<String>, StoreError> {
    let mut file = MemoryFile::open_default(&target.path(paths))?;
    let revision = expected_or_current(&file, expected_revision);
    let next = file.replace(old, new, revision)?;
    Ok(vec![format!("revision={next}")])
}

/// List pending memory proposals created by the model `memory` tool.
pub fn pending(paths: &RuntimePaths) -> Result<Vec<String>, StoreError> {
    let items = crate::memory_tool::list_pending(paths);
    if items.is_empty() {
        return Ok(vec!["no pending memory proposals".to_string()]);
    }
    Ok(items
        .into_iter()
        .map(|item| {
            format!(
                "id={} scope={} action={} created={}",
                item.id, item.scope, item.action, item.created
            )
        })
        .collect())
}

/// Apply a pending memory proposal with a revision check.
pub fn confirm(paths: &RuntimePaths, id: &str) -> Result<Vec<String>, StoreError> {
    let (record, revision) = crate::memory_tool::confirm_pending(paths, id)?;
    Ok(vec![format!(
        "confirmed {} scope={} action={} revision={}",
        record.id, record.scope, record.action, revision
    )])
}

/// Discard a pending memory proposal without touching memory files.
pub fn reject(paths: &RuntimePaths, id: &str) -> Result<Vec<String>, StoreError> {
    let record = crate::memory_tool::reject_pending(paths, id)?;
    Ok(vec![format!(
        "rejected {} scope={} action={}",
        record.id, record.scope, record.action
    )])
}

pub fn remove(
    paths: &RuntimePaths,
    target: MemoryTarget,
    text: &str,
    expected_revision: Option<u64>,
) -> Result<Vec<String>, StoreError> {
    let mut file = MemoryFile::open_default(&target.path(paths))?;
    let revision = expected_or_current(&file, expected_revision);
    let next = file.remove(text, revision)?;
    Ok(vec![format!("revision={next}")])
}
