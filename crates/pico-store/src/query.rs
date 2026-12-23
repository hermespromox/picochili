//! Streaming logical-event queries: recent complete turns and paged keyword
//! search with snippets and cancellation.

use crate::error::StoreError;
use crate::record::{is_chunk_commit, sha256_hex, terminal_of, Record, RecordKind};
use crate::store::{list_segments, Store};
use crate::time::utc_now_rfc3339;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Cooperative cancellation flag for scans and searches.
#[derive(Clone, Debug, Default)]
pub struct CancelFlag {
    flag: Arc<AtomicBool>,
}

impl CancelFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// A logical event after reassembling chunked payloads and dropping chunk
/// bookkeeping records.
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalEvent {
    pub sequence: u64,
    pub session: String,
    pub turn: u64,
    pub kind: RecordKind,
    pub timestamp: String,
    pub payload: Value,
}

struct PendingChunks {
    session: String,
    turn: u64,
    data: String,
    next_index: usize,
}

/// Stream logical events in append order, with cancellation checks per line.
pub(crate) fn stream_logical<F>(
    root: &std::path::Path,
    cursor_after: Option<u64>,
    cancel: Option<&CancelFlag>,
    mut f: F,
) -> Result<(), StoreError>
where
    F: FnMut(LogicalEvent) -> Result<(), StoreError>,
{
    let mut pending: Option<PendingChunks> = None;
    for (_, path) in list_segments(root)? {
        let file = File::open(&path)?;
        let mut reader = BufReader::with_capacity(16 * 1024, file);
        let mut line = Vec::new();
        let mut header_seen = false;
        loop {
            if let Some(c) = cancel {
                if c.is_cancelled() {
                    return Err(StoreError::Cancelled);
                }
            }
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            let text_bytes = if line.ends_with(b"\n") {
                &line[..line.len() - 1]
            } else {
                &line[..]
            };
            if !header_seen {
                header_seen = true;
                continue;
            }
            let Ok(text) = std::str::from_utf8(text_bytes) else {
                pending = None;
                continue;
            };
            let Ok(rec) = Record::from_line(text) else {
                pending = None;
                continue;
            };
            if let Some(after) = cursor_after {
                if rec.sequence <= after {
                    continue;
                }
            }
            match rec.kind {
                RecordKind::Chunk => {
                    let idx = rec
                        .payload
                        .get("chunk_index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(u64::MAX);
                    let data = rec
                        .payload
                        .get("data")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let matches_pending = matches!(
                        &pending,
                        Some(p)
                            if p.session == rec.session
                                && p.turn == rec.turn
                                && p.next_index as u64 == idx
                    );
                    if matches_pending {
                        let p = pending.as_mut().unwrap();
                        p.data.push_str(data);
                        p.next_index += 1;
                    } else if idx == 0 {
                        pending = Some(PendingChunks {
                            session: rec.session.clone(),
                            turn: rec.turn,
                            data: data.to_string(),
                            next_index: 1,
                        });
                    } else {
                        pending = None;
                    }
                }
                RecordKind::Commit if is_chunk_commit(&rec.payload) => {
                    let count = rec
                        .payload
                        .get("chunk_count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(u64::MAX);
                    let expected_sha = rec
                        .payload
                        .get("data_sha256")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let original_kind = rec
                        .payload
                        .get("original_kind")
                        .and_then(|v| v.as_str())
                        .and_then(RecordKind::parse_kind);
                    let valid = match (&pending, original_kind) {
                        (Some(p), Some(_)) => {
                            p.session == rec.session
                                && p.turn == rec.turn
                                && p.next_index as u64 == count
                                && sha256_hex(p.data.as_bytes()) == expected_sha
                        }
                        _ => false,
                    };
                    if valid {
                        let p = pending.take().unwrap();
                        if let Ok(payload) = serde_json::from_str::<Value>(&p.data) {
                            f(LogicalEvent {
                                sequence: rec.sequence,
                                session: rec.session,
                                turn: rec.turn,
                                kind: original_kind.unwrap(),
                                timestamp: rec.timestamp,
                                payload,
                            })?;
                        }
                    } else {
                        pending = None;
                    }
                }
                _ => {
                    pending = None;
                    f(LogicalEvent {
                        sequence: rec.sequence,
                        session: rec.session,
                        turn: rec.turn,
                        kind: rec.kind,
                        timestamp: rec.timestamp,
                        payload: rec.payload,
                    })?;
                }
            }
        }
    }
    Ok(())
}

/// A complete turn: all logical events plus its terminal commit marker.
#[derive(Clone, Debug, PartialEq)]
pub struct CompleteTurn {
    pub session: String,
    pub turn: u64,
    pub terminal: String,
    pub events: Vec<LogicalEvent>,
    pub terminal_sequence: u64,
}

/// Keyword search request.
#[derive(Clone, Debug)]
pub struct SearchQuery {
    pub text: String,
    pub session: Option<String>,
    pub page_size: usize,
    /// Return matches with sequence strictly greater than this cursor.
    pub cursor: Option<u64>,
}

impl SearchQuery {
    pub fn new(text: impl Into<String>, page_size: usize) -> Self {
        SearchQuery {
            text: text.into(),
            session: None,
            page_size,
            cursor: None,
        }
    }
}

/// One search hit with a bounded snippet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub sequence: u64,
    pub session: String,
    pub turn: u64,
    pub kind: RecordKind,
    pub timestamp: String,
    pub snippet: String,
}

/// One page of search results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchPage {
    pub matches: Vec<SearchMatch>,
    pub next_cursor: Option<u64>,
}

/// ASCII case-insensitive substring search returning the byte offset.
fn find_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    for i in 0..=h.len() - n.len() {
        let mut ok = true;
        for (j, &nb) in n.iter().enumerate() {
            if !h[i + j].eq_ignore_ascii_case(&nb) {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(i);
        }
    }
    None
}

/// Build a bounded snippet around the first match.
fn make_snippet(haystack: &str, needle_lower: &str, context_chars: usize) -> String {
    let hay = haystack.replace(['\n', '\r'], " ");
    let Some(pos) = find_ci(&hay, needle_lower) else {
        // Fall back to a prefix of the haystack (e.g. session/kind matched elsewhere).
        let mut end = hay.len().min(context_chars * 2);
        while end < hay.len() && !hay.is_char_boundary(end) {
            end += 1;
        }
        let mut s = hay[..end].to_string();
        if end < hay.len() {
            s.push('…');
        }
        return s;
    };
    let match_end = (pos + needle_lower.len()).min(hay.len());
    // Walk back up to context_chars characters.
    let mut start = pos;
    for (count, (idx, _)) in hay[..pos].char_indices().rev().enumerate() {
        if count >= context_chars {
            break;
        }
        start = idx;
    }
    let mut end = match_end;
    for (count, (idx, ch)) in hay[match_end..].char_indices().enumerate() {
        if count >= context_chars {
            break;
        }
        end = match_end + idx + ch.len_utf8();
    }
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&hay[start..end]);
    if end < hay.len() {
        out.push('…');
    }
    out
}

impl Store {
    /// Stream logical events in append order. Returns the number of events.
    pub fn for_each_logical_event<F>(
        &self,
        cancel: &CancelFlag,
        mut f: F,
    ) -> Result<u64, StoreError>
    where
        F: FnMut(&LogicalEvent) -> Result<(), StoreError>,
    {
        let mut count = 0u64;
        stream_logical(self.root(), None, Some(cancel), |ev| {
            count += 1;
            f(&ev)
        })?;
        Ok(count)
    }

    /// Select the most recent complete turns (turns with a terminal commit
    /// record), newest first, bounded in memory by `limit` completed turns.
    pub fn recent_complete_turns(&self, limit: usize) -> Result<Vec<CompleteTurn>, StoreError> {
        let cancel = CancelFlag::new();
        self.recent_complete_turns_cancellable(limit, &cancel)
    }

    /// Same as [`Store::recent_complete_turns`], with cooperative cancellation.
    pub fn recent_complete_turns_cancellable(
        &self,
        limit: usize,
        cancel: &CancelFlag,
    ) -> Result<Vec<CompleteTurn>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut pending: HashMap<(String, u64), CompleteTurn> = HashMap::new();
        let mut completed: VecDeque<CompleteTurn> = VecDeque::new();
        stream_logical(self.root(), None, Some(cancel), |ev| {
            let key = (ev.session.clone(), ev.turn);
            if ev.kind == RecordKind::Commit {
                if let Some(terminal) = terminal_of(&ev.payload) {
                    let mut turn = pending.remove(&key).unwrap_or(CompleteTurn {
                        session: ev.session.clone(),
                        turn: ev.turn,
                        terminal: String::new(),
                        events: Vec::new(),
                        terminal_sequence: 0,
                    });
                    turn.terminal = terminal;
                    turn.terminal_sequence = ev.sequence;
                    completed.push_back(turn);
                    while completed.len() > limit {
                        completed.pop_front();
                    }
                    return Ok(());
                }
            }
            pending
                .entry(key.clone())
                .or_insert_with(|| CompleteTurn {
                    session: key.0,
                    turn: key.1,
                    terminal: String::new(),
                    events: Vec::new(),
                    terminal_sequence: 0,
                })
                .events
                .push(ev);
            Ok(())
        })?;
        let mut out: Vec<CompleteTurn> = completed.into_iter().collect();
        out.reverse();
        Ok(out)
    }

    /// Paged keyword search over logical events. Checks cancellation for every
    /// scanned line and stops after one page plus lookahead.
    pub fn search(
        &self,
        query: &SearchQuery,
        cancel: &CancelFlag,
    ) -> Result<SearchPage, StoreError> {
        if query.text.is_empty() {
            return Err(StoreError::invalid("search text must not be empty"));
        }
        if query.page_size == 0 {
            return Err(StoreError::invalid("page_size must be greater than zero"));
        }
        if cancel.is_cancelled() {
            return Err(StoreError::Cancelled);
        }
        let needle_lower = query.text.to_ascii_lowercase();
        let mut matches: Vec<SearchMatch> = Vec::new();
        let mut next_cursor: Option<u64> = None;
        let mut done = false;

        stream_logical(self.root(), query.cursor, Some(cancel), |ev| {
            if done {
                return Ok(());
            }
            if let Some(sess) = &query.session {
                if &ev.session != sess {
                    return Ok(());
                }
            }
            let payload_text = ev.payload.to_string();
            let haystack = format!(
                "{} {} {} {}",
                ev.session,
                ev.kind.as_str(),
                ev.turn,
                payload_text
            );
            if find_ci(&haystack, &needle_lower).is_none() {
                return Ok(());
            }
            if matches.len() >= query.page_size {
                next_cursor = matches.last().map(|m| m.sequence);
                done = true;
                return Ok(());
            }
            let snippet = make_snippet(&haystack, &needle_lower, 48);
            matches.push(SearchMatch {
                sequence: ev.sequence,
                session: ev.session.clone(),
                turn: ev.turn,
                kind: ev.kind,
                timestamp: ev.timestamp.clone(),
                snippet,
            });
            Ok(())
        })?;
        Ok(SearchPage {
            matches,
            next_cursor,
        })
    }
}

#[allow(dead_code)]
fn _unused(_: fn() -> String) -> fn() -> String {
    utc_now_rfc3339
}
