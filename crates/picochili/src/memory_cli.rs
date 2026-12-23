//! `memory show|add|replace|remove` with revision-checked atomic writes.

use std::time::UNIX_EPOCH;

use pico_store::fsutil::{atomic_write, ensure_dir_700};
use pico_store::query::{CancelFlag, SearchQuery};
use pico_store::{MemoryFile, Store, StoreError};
use serde::{Deserialize, Serialize};

use crate::config::Config;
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

/// Tombstone entry: a forgotten fact that must not be surfaced by search or
/// semantic indexing again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    pub text: String,
    pub created_unix: u64,
}

/// Hard caps for memory recall output and tombstone retention.
pub const MAX_TOMBSTONES: usize = 500;
pub const MAX_SEARCH_RESULTS: usize = 10;
pub const MAX_EXCERPT_CHARS: usize = 240;
pub const MAX_SEARCH_OUTPUT_BYTES: usize = 4096;
pub const MAX_QUERY_BYTES: usize = 1024;
const MAX_TOMBSTONE_BYTES: usize = 4096;

pub fn tombstones_path(paths: &RuntimePaths) -> std::path::PathBuf {
    paths.memory_dir.join("tombstones.json")
}

/// Load persisted tombstones; a corrupt file is reported as corruption rather
/// than silently re-enabling deleted facts.
pub fn load_tombstones(paths: &RuntimePaths) -> Result<Vec<Tombstone>, StoreError> {
    load_tombstones_at(&tombstones_path(paths))
}

/// Load tombstones from an explicit path (used by tool/CLI callers that only
/// carry resolved paths).
pub fn load_tombstones_at(path: &std::path::Path) -> Result<Vec<Tombstone>, StoreError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(path)?;
    let items: Vec<Tombstone> = serde_json::from_slice(&bytes)
        .map_err(|e| StoreError::corruption(format!("invalid memory tombstones file: {e}")))?;
    Ok(items.into_iter().take(MAX_TOMBSTONES).collect())
}

fn save_tombstones(paths: &RuntimePaths, items: &[Tombstone]) -> Result<(), StoreError> {
    let path = tombstones_path(paths);
    if let Some(parent) = path.parent() {
        ensure_dir_700(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(items)
        .map_err(|e| StoreError::invalid(format!("cannot serialize tombstones: {e}")))?;
    atomic_write(&path, &bytes)?;
    Ok(())
}

/// Record a forgotten fact; bounded retention (oldest entries trimmed).
pub fn add_tombstone(paths: &RuntimePaths, text: &str) -> Result<Tombstone, StoreError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(StoreError::invalid("cannot tombstone empty text"));
    }
    if text.len() > MAX_TOMBSTONE_BYTES {
        return Err(StoreError::invalid(format!(
            "tombstone text is {} bytes, limit is {MAX_TOMBSTONE_BYTES}",
            text.len()
        )));
    }
    let mut items = load_tombstones(paths)?;
    if let Some(existing) = items.iter().find(|item| item.text == text) {
        return Ok(existing.clone());
    }
    let record = Tombstone {
        text: text.to_string(),
        created_unix: crate::paths::now_unix(),
    };
    items.push(record.clone());
    if items.len() > MAX_TOMBSTONES {
        let excess = items.len() - MAX_TOMBSTONES;
        items.drain(0..excess);
    }
    save_tombstones(paths, &items)?;
    Ok(record)
}

/// Case-insensitive check whether `text` contains any tombstoned fact.
pub fn is_tombstoned(tombstones: &[Tombstone], text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    tombstones.iter().any(|item| {
        let needle = item.text.trim().to_ascii_lowercase();
        !needle.is_empty() && lower.contains(&needle)
    })
}

pub fn is_text_tombstoned(paths: &RuntimePaths, text: &str) -> Result<bool, StoreError> {
    let items = load_tombstones(paths)?;
    Ok(is_tombstoned(&items, text))
}

/// Replace a fact and keep the owner-facing revision semantics of `replace`.
pub fn edit(
    paths: &RuntimePaths,
    target: MemoryTarget,
    old: &str,
    new: &str,
    expected_revision: Option<u64>,
) -> Result<Vec<String>, StoreError> {
    replace(paths, target, old, new, expected_revision)
}

/// Remove a fact from the visible memory file and tombstone it so search and
/// semantic indexing never surface the deleted fact again.
pub fn forget(
    paths: &RuntimePaths,
    target: MemoryTarget,
    text: &str,
    expected_revision: Option<u64>,
) -> Result<Vec<String>, StoreError> {
    if text.trim().is_empty() {
        return Err(StoreError::invalid("cannot forget empty text"));
    }
    let mut file = MemoryFile::open_default(&target.path(paths))?;
    let revision = expected_or_current(&file, expected_revision);
    let next = file.remove(text, revision)?;
    let tomb = add_tombstone(paths, text)?;
    Ok(vec![
        format!("revision={next}"),
        format!(
            "tombstone id={} created={}",
            truncate_chars(&tomb.text, 64),
            tomb.created_unix
        ),
    ])
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn count_occurrences(haystack: &str, needle_lower: &str) -> usize {
    if needle_lower.is_empty() {
        return 0;
    }
    let hay = haystack.to_ascii_lowercase();
    hay.match_indices(needle_lower).count()
}

fn file_mtime_unix(path: &std::path::Path) -> String {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// Bounded lexical recall over MEMORY.md, USER.md and the session store.
///
/// Ranking is a lightweight occurrence count with a small boost for approved
/// memory documents. Results include their source (`MEMORY.md`, `USER.md`, or
/// `session:<id> turn=<n> kind=<kind>`) and date, bounded excerpts and capped
/// output. Cross-owner/profile searches are refused. Tombstoned facts are
/// filtered out. Optional remote embeddings remain available through the
/// semantic `memory search` command/tool and never block this lookup.
pub fn search(
    config: &Config,
    paths: &RuntimePaths,
    requester_owner: &str,
    query: &str,
) -> Result<Vec<String>, StoreError> {
    let expected_owner = config.telegram.owner_id.to_string();
    if requester_owner.trim() != expected_owner {
        return Err(StoreError::invalid(
            "cross-owner memory search refused: requester does not match this profile's owner",
        ));
    }
    let query = query.trim();
    if query.is_empty() {
        return Err(StoreError::invalid("memory search query must not be empty"));
    }
    if query.len() > MAX_QUERY_BYTES {
        return Err(StoreError::invalid(format!(
            "memory search query is {} bytes, limit is {MAX_QUERY_BYTES}",
            query.len()
        )));
    }
    let needle = query.to_ascii_lowercase();
    let tomb = load_tombstones(paths)?;
    let mut hits: Vec<(usize, String, String, String)> = Vec::new();
    for (target, label) in [
        (MemoryTarget::Memory, "MEMORY.md"),
        (MemoryTarget::User, "USER.md"),
    ] {
        let path = target.path(paths);
        if !path.is_file() {
            continue;
        }
        let content = std::fs::read_to_string(&path)?;
        let date = file_mtime_unix(&path);
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || is_tombstoned(&tomb, line) {
                continue;
            }
            let count = count_occurrences(line, &needle);
            if count == 0 {
                continue;
            }
            hits.push((
                count + 2,
                label.to_string(),
                date.clone(),
                truncate_chars(line, MAX_EXCERPT_CHARS),
            ));
        }
    }
    if paths.sessions_dir.is_dir() {
        let store = Store::open(&paths.sessions_dir, crate::paths::store_config(config))?;
        let mut search_query = SearchQuery::new(query, MAX_SEARCH_RESULTS * 2);
        search_query.session = None;
        let page = store.search(&search_query, &CancelFlag::new())?;
        for m in page.matches {
            if is_tombstoned(&tomb, &m.snippet) {
                continue;
            }
            let count = count_occurrences(&m.snippet, &needle).max(1);
            let source = format!(
                "session:{} turn={} kind={}",
                m.session,
                m.turn,
                m.kind.as_str()
            );
            hits.push((
                count,
                source,
                m.timestamp,
                truncate_chars(&m.snippet, MAX_EXCERPT_CHARS),
            ));
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.3.cmp(&b.3)));
    hits.truncate(MAX_SEARCH_RESULTS);
    if hits.is_empty() {
        return Ok(vec!["no memory matches".to_string()]);
    }
    let mut lines = Vec::new();
    let mut used = 0usize;
    for (rank, (score, source, date, excerpt)) in hits.into_iter().enumerate() {
        let line = format!(
            "hit={} score={} source={} date={} excerpt={}",
            rank + 1,
            score,
            source,
            date,
            excerpt.replace(['\n', '\r'], " ")
        );
        if used + line.len() + 1 > MAX_SEARCH_OUTPUT_BYTES {
            break;
        }
        used += line.len() + 1;
        lines.push(line);
    }
    Ok(lines)
}

fn parse_target_prefix(rest: &str) -> (MemoryTarget, &str) {
    let rest = rest.trim();
    if let Some(tail) = rest.strip_prefix("user:") {
        return (MemoryTarget::User, tail.trim());
    }
    if let Some(tail) = rest.strip_prefix("memory:") {
        return (MemoryTarget::Memory, tail.trim());
    }
    if let Some(tail) = rest.strip_prefix("--target") {
        let tail = tail.trim_start();
        let mut parts = tail.splitn(2, char::is_whitespace);
        if let Some(target) = parts.next() {
            if let Ok(parsed) = MemoryTarget::parse(target) {
                return (parsed, parts.next().unwrap_or("").trim());
            }
        }
    }
    (MemoryTarget::Memory, rest)
}

/// Handle `/memory show|search|add|edit|forget|pending|confirm|reject ...`.
/// Owner-only Telegram/generic chat calls this; writes are explicit owner
/// commands and still revision-checked/atomic. Model proposals keep requiring
/// `confirm`.
pub fn handle_command(
    config: &Config,
    paths: &RuntimePaths,
    requester_owner: &str,
    args: &str,
) -> Result<Vec<String>, StoreError> {
    let trimmed = args.trim();
    let (sub, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((sub, rest)) => (sub, rest.trim()),
        None => (trimmed, ""),
    };
    match sub.to_ascii_lowercase().as_str() {
        "" | "show" => {
            if rest.is_empty() {
                let mut lines = vec!["scope=memory".to_string()];
                lines.extend(show(paths, MemoryTarget::Memory)?);
                lines.push("scope=user".to_string());
                lines.extend(show(paths, MemoryTarget::User)?);
                Ok(lines)
            } else {
                let target = MemoryTarget::parse(rest)?;
                show(paths, target)
            }
        }
        "search" => search(config, paths, requester_owner, rest),
        "add" => {
            let (target, text) = parse_target_prefix(rest);
            let mut lines = vec![format!(
                "owner-approved memory add target={}",
                target_name(target)
            )];
            lines.extend(add(paths, target, text, None)?);
            Ok(lines)
        }
        "edit" | "replace" => {
            let (target, body) = parse_target_prefix(rest);
            let (old, new) = body
                .split_once("=>")
                .ok_or_else(|| StoreError::invalid("usage: /memory edit <old> => <new>"))?;
            let old = old.trim();
            let new = new.trim();
            if old.is_empty() || new.is_empty() {
                return Err(StoreError::invalid(
                    "usage: /memory edit <old> => <new> (old and new must not be empty)",
                ));
            }
            let mut lines = vec![format!(
                "owner-approved memory edit target={}",
                target_name(target)
            )];
            lines.extend(edit(paths, target, old, new, None)?);
            Ok(lines)
        }
        "forget" | "remove" => {
            let (target, text) = parse_target_prefix(rest);
            let mut lines = vec![format!(
                "owner-approved memory forget target={}",
                target_name(target)
            )];
            lines.extend(forget(paths, target, text, None)?);
            Ok(lines)
        }
        "pending" => pending(paths),
        "confirm" => {
            if rest.is_empty() {
                return Err(StoreError::invalid("usage: /memory confirm <id>"));
            }
            confirm(paths, rest)
        }
        "reject" => {
            if rest.is_empty() {
                return Err(StoreError::invalid("usage: /memory reject <id>"));
            }
            reject(paths, rest)
        }
        other => Err(StoreError::invalid(format!(
            "unknown /memory subcommand `{other}`; use show|search|add|edit|forget"
        ))),
    }
}

fn target_name(target: MemoryTarget) -> &'static str {
    match target {
        MemoryTarget::Memory => "memory",
        MemoryTarget::User => "user",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use pico_store::{RecordKind, Store, TerminalState};
    use serde_json::json;
    use tempfile::TempDir;

    fn test_config(root: &std::path::Path) -> Config {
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
        Config::parse_str(&text).unwrap()
    }

    #[test]
    fn memory_command_add_edit_forget_and_search_with_sources() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        for line in handle_command(&config, &paths, "42", "add PIN: lab host is pve-1").unwrap() {
            assert!(
                line.contains("owner-approved") || line.starts_with("revision="),
                "{line}"
            );
        }
        handle_command(
            &config,
            &paths,
            "42",
            "edit lab host is pve-1 => lab host is pve-2",
        )
        .unwrap();
        let content = std::fs::read_to_string(&paths.memory_md).unwrap();
        assert!(content.contains("lab host is pve-2"));
        assert!(!content.contains("pve-1"));

        // Seed a session event mentioning the fact.
        let mut store =
            Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
        store
            .append(
                "sess-recall",
                1,
                RecordKind::User,
                json!({"role": "user", "content": "remember the lab host is pve-2"}),
            )
            .unwrap();
        store
            .commit_turn("sess-recall", 1, TerminalState::Completed)
            .unwrap();
        drop(store);

        let hits = search(&config, &paths, "42", "pve-2").unwrap();
        let joined = hits.join("\n");
        assert!(joined.contains("source=MEMORY.md"), "{joined}");
        assert!(
            joined.contains("source=session:sess-recall turn=1"),
            "{joined}"
        );
        assert!(joined.contains("date="), "{joined}");
        assert!(joined.contains("excerpt="), "{joined}");

        // Cross-owner/profile search is refused.
        let err = search(&config, &paths, "43", "pve-2").unwrap_err();
        assert!(err.to_string().contains("cross-owner"), "{err}");

        // Forget removes the visible fact and tombstones it from search.
        handle_command(&config, &paths, "42", "forget lab host is pve-2").unwrap();
        let content = std::fs::read_to_string(&paths.memory_md).unwrap();
        assert!(!content.contains("pve-2"), "{content}");
        let tomb = load_tombstones(&paths).unwrap();
        assert_eq!(tomb.len(), 1);
        assert_eq!(tomb[0].text, "lab host is pve-2");
        let after = search(&config, &paths, "42", "pve-2").unwrap();
        let joined_after = after.join("\n");
        assert!(!joined_after.contains("source=MEMORY.md"), "{joined_after}");
        assert!(
            !joined_after.contains("source=session:sess-recall"),
            "{joined_after}"
        );
        assert!(joined_after.contains("no memory matches"), "{joined_after}");
        // Deleted fact is not reused even after re-adding an unrelated mention to the session.
        let mut store =
            Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
        store
            .append(
                "sess-recall",
                2,
                RecordKind::User,
                json!({"role": "user", "content": "pve-2 again"}),
            )
            .unwrap();
        store
            .commit_turn("sess-recall", 2, TerminalState::Completed)
            .unwrap();
        drop(store);
        let after2 = search(&config, &paths, "42", "pve-2").unwrap();
        let joined2 = after2.join("\n");
        assert!(!joined2.contains("turn=1"), "{joined2}");
        assert!(!joined2.contains("lab host is pve-2"), "{joined2}");
    }

    #[test]
    fn memory_search_is_capped_and_tombstones_survive_reload() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        std::fs::create_dir_all(&paths.memory_dir).unwrap();
        let mut big = String::new();
        for i in 0..50 {
            big.push_str(&format!("fact alpha item {i} {}\n", "x".repeat(300)));
        }
        std::fs::write(&paths.memory_md, &big).unwrap();
        let hits = search(&config, &paths, "42", "alpha").unwrap();
        assert_eq!(hits.len(), MAX_SEARCH_RESULTS);
        assert!(hits.join("\n").len() <= MAX_SEARCH_OUTPUT_BYTES);
        for line in &hits {
            assert!(line.len() <= MAX_SEARCH_OUTPUT_BYTES);
            assert!(line.contains("excerpt="));
        }
        // Tombstone file is atomic JSON and reloads after process restart.
        add_tombstone(&paths, "item 7").unwrap();
        let reloaded = load_tombstones(&paths).unwrap();
        assert_eq!(reloaded.len(), 1);
        let hits2 = search(&config, &paths, "42", "alpha").unwrap();
        assert!(!hits2.join("\n").contains("item 7"));
        // Interrupted/corrupt tombstone writes fail closed (never silently reuse).
        std::fs::write(tombstones_path(&paths), b"{not json").unwrap();
        assert!(search(&config, &paths, "42", "alpha").is_err());
        // Caps on query and empty input.
        assert!(search(&config, &paths, "42", "").is_err());
        assert!(search(&config, &paths, "42", &"q".repeat(MAX_QUERY_BYTES + 1)).is_err());
    }
}
