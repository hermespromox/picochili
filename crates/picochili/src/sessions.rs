//! `sessions list` / `sessions show <id>` from the segmented store.

use std::collections::{BTreeMap, VecDeque};

use pico_store::{CancelFlag, Store};

use crate::config::Config;
use crate::paths::{store_config, RuntimePaths};

/// Bound on events shown for one session so output stays small.
pub const MAX_SHOW_EVENTS: usize = 200;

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
