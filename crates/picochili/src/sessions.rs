//! `sessions list` / `sessions show <id>` and owner chat session helpers.
//!
//! Session listing is a streaming metadata scan (no message payloads kept in
//! RAM), paged for chat use; search reuses the store's paged keyword search.
//! Display names and undo markers are sidecar/append-only metadata so the
//! segmented store format stays unchanged.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use pico_store::{CancelFlag, RecordKind, SearchPage, SearchQuery, Store, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Config;
use crate::paths::{store_config, RuntimePaths};

/// Bound on events shown for one session so output stays small.
pub const MAX_SHOW_EVENTS: usize = 200;
/// Default page size for `/sessions`.
pub const SESSIONS_PAGE_SIZE: usize = 5;
/// Maximum sessions tracked in one metadata listing pass.
pub const MAX_TRACKED_SESSIONS: usize = 256;
/// Maximum persisted display-name aliases.
pub const MAX_DISPLAY_NAMES: usize = 256;
/// Maximum recent complete turns scanned for `/undo` and `/retry`.
pub const MAX_RECENT_SCAN_TURNS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMeta {
    pub session: String,
    pub turns: u64,
    pub last: String,
    pub display_name: Option<String>,
}

pub fn list_sessions(
    config: &Config,
    paths: &RuntimePaths,
) -> Result<Vec<String>, pico_store::StoreError> {
    let store = Store::open(&paths.sessions_dir, store_config(config))?;
    let cancel = CancelFlag::new();
    // session -> (turns seen, last timestamp)
    let mut sessions: BTreeMap<String, (u64, String)> = BTreeMap::new();
    store.for_each_logical_event(&cancel, |event| {
        let entry = sessions
            .entry(event.session.clone())
            .or_insert_with(|| (0, String::new()));
        if event.turn > entry.0 {
            entry.0 = event.turn;
        }
        if event.timestamp > entry.1 {
            entry.1 = event.timestamp.clone();
        }
        Ok(())
    })?;
    if sessions.is_empty() {
        return Ok(vec!["no sessions".to_string()]);
    }
    let mut lines = Vec::new();
    for (session, (turns, last)) in sessions {
        lines.push(format!("{session}\tturns={turns}\tlast={last}"));
    }
    Ok(lines)
}

/// Paged session metadata scan. `page` is 0-based; page size is clamped to
/// `1..=20`. Returns `(items, tracked_total)`.
pub fn paged_sessions(
    config: &Config,
    paths: &RuntimePaths,
    page: usize,
    page_size: usize,
) -> Result<(Vec<SessionMeta>, usize), StoreError> {
    let store = Store::open(&paths.sessions_dir, store_config(config))?;
    let cancel = CancelFlag::new();
    let mut sessions: BTreeMap<String, (u64, String)> = BTreeMap::new();
    store.for_each_logical_event(&cancel, |event| {
        if !sessions.contains_key(&event.session) && sessions.len() >= MAX_TRACKED_SESSIONS {
            if let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, (_, last))| last.clone())
                .map(|(key, _)| key.clone())
            {
                sessions.remove(&oldest);
            }
        }
        let entry = sessions
            .entry(event.session.clone())
            .or_insert_with(|| (0, String::new()));
        if event.turn > entry.0 {
            entry.0 = event.turn;
        }
        if event.timestamp > entry.1 {
            entry.1 = event.timestamp.clone();
        }
        Ok(())
    })?;
    let names = load_display_names(paths);
    let mut metas: Vec<SessionMeta> = sessions
        .into_iter()
        .map(|(session, (turns, last))| SessionMeta {
            display_name: names.get(&session).cloned(),
            session,
            turns,
            last,
        })
        .collect();
    metas.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.session.cmp(&b.session)));
    let total = metas.len();
    let page_size = page_size.clamp(1, 20);
    let items = metas
        .into_iter()
        .skip(page.saturating_mul(page_size))
        .take(page_size)
        .collect();
    Ok((items, total))
}

/// Paged keyword search over stored sessions (bounded snippets, no full
/// history loaded).
pub fn search_sessions(
    config: &Config,
    paths: &RuntimePaths,
    text: &str,
    cursor: Option<u64>,
    page_size: usize,
) -> Result<SearchPage, StoreError> {
    let store = Store::open(&paths.sessions_dir, store_config(config))?;
    let query = SearchQuery {
        text: text.to_string(),
        session: None,
        page_size: page_size.clamp(1, 10),
        cursor,
    };
    store.search(&query, &CancelFlag::new())
}

/// Stream a session existence check, cancelling the scan as soon as the
/// session is found (no history is retained in memory).
pub fn session_exists(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
) -> Result<bool, StoreError> {
    let store = Store::open(&paths.sessions_dir, store_config(config))?;
    let cancel = CancelFlag::new();
    let mut found = false;
    let result = store.for_each_logical_event(&cancel, |event| {
        if event.session == session {
            found = true;
            cancel.cancel();
        }
        Ok(())
    });
    match result {
        Ok(_) => Ok(found),
        Err(StoreError::Cancelled) => Ok(true),
        Err(err) => Err(err),
    }
}

pub fn show_session(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
) -> Result<Vec<String>, pico_store::StoreError> {
    let store = Store::open(&paths.sessions_dir, store_config(config))?;
    let cancel = CancelFlag::new();
    let mut events: VecDeque<String> = VecDeque::new();
    store.for_each_logical_event(&cancel, |event| {
        if event.session != session {
            return Ok(());
        }
        if events.len() >= MAX_SHOW_EVENTS {
            events.pop_front();
        }
        let payload = serde_json::to_string(&event.payload).unwrap_or_else(|_| "{}".to_string());
        let snippet: String = payload.chars().take(240).collect();
        events.push_back(format!(
            "seq={} turn={} kind={} ts={} payload={}",
            event.sequence,
            event.turn,
            event.kind.as_str(),
            event.timestamp,
            snippet
        ));
        Ok(())
    })?;
    if events.is_empty() {
        return Ok(vec![format!("session not found: {session}")]);
    }
    Ok(events.into_iter().collect())
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DisplayNameState {
    #[serde(default)]
    names: BTreeMap<String, String>,
}

fn display_names_path(paths: &RuntimePaths) -> PathBuf {
    paths.data_dir.join("session-names.json")
}

pub fn load_display_names(paths: &RuntimePaths) -> BTreeMap<String, String> {
    std::fs::read(display_names_path(paths))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<DisplayNameState>(&bytes).ok())
        .map(|state| state.names)
        .unwrap_or_default()
}

pub fn valid_display_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.chars().count() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
}

/// Set a display alias for `session`. Aliases are unique across sessions.
pub fn set_display_name(paths: &RuntimePaths, session: &str, name: &str) -> Result<String, String> {
    let name = name.trim();
    if !valid_display_name(name) {
        return Err(
            "name must be 1..=64 ASCII letters, digits, spaces, '-', '_' or '.'".to_string(),
        );
    }
    let mut names = load_display_names(paths);
    if let Some((other, _)) = names
        .iter()
        .find(|(other, existing)| *other != session && existing.eq_ignore_ascii_case(name))
    {
        return Err(format!("name `{name}` is already used by session {other}"));
    }
    if !names.contains_key(session) && names.len() >= MAX_DISPLAY_NAMES {
        // Bounded sidecar: evict the lexicographically last unused alias.
        if let Some(oldest) = names.keys().last().cloned() {
            names.remove(&oldest);
        }
    }
    names.insert(session.to_string(), name.to_string());
    let state = DisplayNameState { names };
    let bytes = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
    if let Some(parent) = display_names_path(paths).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    pico_store::fsutil::atomic_write(&display_names_path(paths), &bytes)
        .map_err(|e| e.to_string())?;
    Ok(name.to_string())
}

/// Resolve an exact display name to its session id.
pub fn resolve_display_name(paths: &RuntimePaths, name: &str) -> Option<String> {
    let name = name.trim();
    load_display_names(paths)
        .into_iter()
        .find(|(_, existing)| existing.eq_ignore_ascii_case(name))
        .map(|(session, _)| session)
}

/// Latest non-steering user prompt for `session` from bounded recent turns.
pub fn last_user_prompt(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
) -> Result<Option<String>, StoreError> {
    let store = Store::open(&paths.sessions_dir, store_config(config))?;
    let recent = store.recent_complete_turns(MAX_RECENT_SCAN_TURNS)?;
    for turn in recent.iter().filter(|turn| turn.session == session) {
        for event in turn.events.iter().rev() {
            if event.kind != RecordKind::User {
                continue;
            }
            let Some(content) = event.payload.get("content").and_then(Value::as_str) else {
                continue;
            };
            let content = content.trim();
            if content.is_empty() || content.starts_with("[steering]") {
                continue;
            }
            return Ok(Some(content.to_string()));
        }
    }
    Ok(None)
}

/// Turn numbers hidden from context by append-only `/undo` Note markers.
pub(crate) fn undone_turns(store: &Store, session: &str) -> Result<BTreeSet<u64>, StoreError> {
    let cancel = CancelFlag::new();
    let mut undone = BTreeSet::new();
    store.for_each_logical_event(&cancel, |event| {
        if event.session == session && event.kind == RecordKind::Note {
            if let Some(turn) = event.payload.get("undone_turn").and_then(Value::as_u64) {
                undone.insert(turn);
            }
        }
        Ok(())
    })?;
    Ok(undone)
}

/// Append an undo marker for the latest non-undone complete turn of `session`.
/// Records are append-only: nothing is deleted, so the original history stays
/// recoverable; only context/history replay hides the turn.
pub fn undo_last_turn(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
) -> Result<Option<u64>, StoreError> {
    let mut store = Store::open(&paths.sessions_dir, store_config(config))?;
    let undone = undone_turns(&store, session)?;
    let recent = store.recent_complete_turns(MAX_RECENT_SCAN_TURNS)?;
    let Some(candidate) = recent
        .into_iter()
        .find(|turn| turn.session == session && !undone.contains(&turn.turn))
    else {
        return Ok(None);
    };
    let turn = candidate.turn;
    store.append(
        session,
        turn,
        RecordKind::Note,
        json!({
            "undone_turn": turn,
            "note": "owner undo marker; history records retained"
        }),
    )?;
    Ok(Some(turn))
}

/// Entry point for `/compact`. PC-21 is not merged in this build: report the
/// disabled capability accurately without mutating history.
pub fn compact_entry_point(_config: &Config, _paths: &RuntimePaths, _session: &str) -> String {
    "compaction is disabled in this build (requires PC-21 compaction support); history is unchanged"
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pico_store::TerminalState;
    use tempfile::TempDir;

    fn test_config(root: &std::path::Path) -> Config {
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "/nonexistent/token"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
            root.join("data").display(),
            root.join("work").display()
        );
        Config::parse_str(&text).unwrap()
    }

    fn seed(config: &Config, paths: &RuntimePaths, session: &str, turns: u64) {
        let mut store = Store::open(&paths.sessions_dir, store_config(config)).unwrap();
        for turn in 1..=turns {
            store
                .append(
                    session,
                    turn,
                    RecordKind::User,
                    json!({"role": "user", "content": format!("prompt {session} {turn}")}),
                )
                .unwrap();
            store
                .append(
                    session,
                    turn,
                    RecordKind::Assistant,
                    json!({"role": "assistant", "content": format!("answer {turn}")}),
                )
                .unwrap();
            store
                .commit_turn(session, turn, TerminalState::Completed)
                .unwrap();
        }
    }

    #[test]
    fn paged_list_search_and_existence_work_after_reopen() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        seed(&config, &paths, "alpha", 3);
        seed(&config, &paths, "beta", 1);

        let (page0, total) = paged_sessions(&config, &paths, 0, 1).unwrap();
        assert_eq!(total, 2);
        assert_eq!(page0.len(), 1);
        let (page1, _) = paged_sessions(&config, &paths, 1, 1).unwrap();
        assert_eq!(page1.len(), 1);
        assert_ne!(page0[0].session, page1[0].session);

        // Reopen through a fresh paths/config instance (restart).
        let reopened = RuntimePaths::from_config(&config);
        assert!(session_exists(&config, &reopened, "alpha").unwrap());
        assert!(!session_exists(&config, &reopened, "missing").unwrap());
        let results = search_sessions(&config, &reopened, "prompt alpha 2", None, 5).unwrap();
        assert!(results.matches.iter().any(|m| m.session == "alpha"));
        assert!(last_user_prompt(&config, &reopened, "alpha")
            .unwrap()
            .unwrap()
            .contains("prompt alpha 3"));
    }

    #[test]
    fn rename_alias_persists_and_rejects_duplicates_and_bad_names() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        seed(&config, &paths, "alpha", 1);
        seed(&config, &paths, "beta", 1);
        set_display_name(&paths, "alpha", "Production").unwrap();
        assert_eq!(
            resolve_display_name(&paths, "production").as_deref(),
            Some("alpha")
        );
        assert!(set_display_name(&paths, "beta", "production").is_err());
        assert!(set_display_name(&paths, "beta", "../bad").is_err());
        let reopened = RuntimePaths::from_config(&config);
        assert_eq!(
            resolve_display_name(&reopened, "Production").as_deref(),
            Some("alpha")
        );
    }

    #[test]
    fn undo_marker_hides_latest_turn_without_deleting_records() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        seed(&config, &paths, "alpha", 2);
        assert_eq!(undo_last_turn(&config, &paths, "alpha").unwrap(), Some(2));
        let store = Store::open(&paths.sessions_dir, store_config(&config)).unwrap();
        let undone = undone_turns(&store, "alpha").unwrap();
        assert!(undone.contains(&2));
        drop(store);
        // Second undo selects the next remaining turn.
        assert_eq!(undo_last_turn(&config, &paths, "alpha").unwrap(), Some(1));
        assert_eq!(undo_last_turn(&config, &paths, "alpha").unwrap(), None);
        let store = Store::open(&paths.sessions_dir, store_config(&config)).unwrap();
        assert!(store.recent_complete_turns(10).unwrap().len() >= 2);
        assert!(compact_entry_point(&config, &paths, "alpha").contains("disabled"));
    }
}
