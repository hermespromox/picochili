//! Durable JSONL outbox: one JSON record per line, last record per message
//! wins. Delivery is at-least-once; a crash after remote acceptance can
//! duplicate a message. On open a torn tail line is discarded and truncated.

use super::OutboxError;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub const DEFAULT_DUE_LIMIT: usize = 100;
pub const DEFAULT_MAX_ATTEMPTS: u32 = 6;
/// Upper bound on combined timeline text produced by `coalesce_timeline`.
pub const MAX_TIMELINE_BYTES: usize = 4096;

/// One queued Telegram message tied to a chat and incident.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableRecord {
    pub message_id: String,
    pub chat_id: i64,
    pub incident_id: String,
    pub text: String,
    pub attempts: u32,
    pub next_retry_unix: u64,
    pub delivered: bool,
    #[serde(default)]
    pub superseded: bool,
}

/// Durable append-only JSONL outbox.
#[derive(Debug, Clone)]
pub struct Outbox {
    path: PathBuf,
    records: Vec<DurableRecord>,
    next_seq: u64,
    base_backoff_secs: u64,
    max_backoff_secs: u64,
    max_attempts: u32,
}

impl Outbox {
    /// Open or create the outbox at `path`, recovering a torn trailing line.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, OutboxError> {
        let path = path.as_ref().to_path_buf();
        let mut records: Vec<DurableRecord> = Vec::new();
        let mut valid_len = 0u64;
        if path.exists() {
            let file = File::open(&path).map_err(|_| OutboxError::Io)?;
            let mut reader = BufReader::new(file);
            let mut line = String::new();
            let mut offset = 0u64;
            loop {
                line.clear();
                let n = reader.read_line(&mut line).map_err(|_| OutboxError::Io)?;
                if n == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    offset += n as u64;
                    valid_len = offset;
                    continue;
                }
                match serde_json::from_str::<DurableRecord>(trimmed) {
                    Ok(rec) => {
                        if let Some(existing) =
                            records.iter_mut().find(|r| r.message_id == rec.message_id)
                        {
                            *existing = rec;
                        } else {
                            records.push(rec);
                        }
                        offset += n as u64;
                        valid_len = offset;
                    }
                    Err(_) => {
                        // Torn tail: drop the incomplete line and truncate.
                        break;
                    }
                }
            }
            let file_len = fs::metadata(&path).map_err(|_| OutboxError::Io)?.len();
            if valid_len < file_len {
                let f = OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map_err(|_| OutboxError::Io)?;
                f.set_len(valid_len).map_err(|_| OutboxError::Io)?;
            }
        }
        let next_seq = records
            .iter()
            .filter_map(|r| r.message_id.strip_prefix("msg-"))
            .filter_map(|n| n.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        Ok(Self {
            path,
            records,
            next_seq,
            base_backoff_secs: 5,
            max_backoff_secs: 300,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        })
    }

    pub fn with_policy(
        mut self,
        base_backoff_secs: u64,
        max_backoff_secs: u64,
        max_attempts: u32,
    ) -> Self {
        self.base_backoff_secs = base_backoff_secs;
        self.max_backoff_secs = max_backoff_secs;
        self.max_attempts = max_attempts;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn records(&self) -> &[DurableRecord] {
        &self.records
    }

    pub fn get(&self, message_id: &str) -> Option<&DurableRecord> {
        self.records.iter().find(|r| r.message_id == message_id)
    }

    fn append(&self, rec: &DurableRecord) -> Result<(), OutboxError> {
        let mut line = serde_json::to_string(rec).map_err(|_| OutboxError::Io)?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|_| OutboxError::Io)?;
        file.write_all(line.as_bytes())
            .map_err(|_| OutboxError::Io)?;
        file.flush().map_err(|_| OutboxError::Io)?;
        Ok(())
    }

    fn persist(&self, rec: &DurableRecord) -> Result<(), OutboxError> {
        self.append(rec)
    }

    /// Enqueue a new message, due immediately at `now_unix`.
    pub fn enqueue(
        &mut self,
        chat_id: i64,
        incident_id: impl Into<String>,
        text: impl Into<String>,
        now_unix: u64,
    ) -> Result<String, OutboxError> {
        let message_id = format!("msg-{}", self.next_seq);
        self.next_seq += 1;
        let rec = DurableRecord {
            message_id: message_id.clone(),
            chat_id,
            incident_id: incident_id.into(),
            text: text.into(),
            attempts: 0,
            next_retry_unix: now_unix,
            delivered: false,
            superseded: false,
        };
        self.append(&rec)?;
        self.records.push(rec);
        Ok(message_id)
    }

    /// Coalesce a stale incident transition into an undelivered message for
    /// the same incident, or enqueue a new one. Returns the message ID.
    pub fn coalesce(
        &mut self,
        chat_id: i64,
        incident_id: impl Into<String>,
        text: impl Into<String>,
        at_unix: u64,
        now_unix: u64,
    ) -> Result<String, OutboxError> {
        let incident_id = incident_id.into();
        let entry = text.into();
        let idx = self
            .records
            .iter()
            .position(|r| !r.delivered && !r.superseded && r.incident_id == incident_id);
        if let Some(idx) = idx {
            let rec = self.records[idx].clone();
            let mut updated = rec;
            updated.text.push_str(&format!("\n- {at_unix}: {entry}"));
            self.persist(&updated)?;
            self.records[idx] = updated.clone();
            return Ok(updated.message_id);
        }
        let message_id = format!("msg-{}", self.next_seq);
        self.next_seq += 1;
        let rec = DurableRecord {
            message_id: message_id.clone(),
            chat_id,
            incident_id,
            text: format!("- {at_unix}: {entry}"),
            attempts: 0,
            next_retry_unix: now_unix,
            delivered: false,
            superseded: false,
        };
        self.append(&rec)?;
        self.records.push(rec);
        Ok(message_id)
    }

    /// Merge the pending/undelivered transition messages of one incident into
    /// a single bounded combined text. The oldest active message becomes the
    /// survivor; the others are marked `superseded` so they are never
    /// delivered. Returns `None` when the incident has no active messages.
    pub fn coalesce_timeline(&mut self, incident_id: &str) -> Result<Option<String>, OutboxError> {
        let idxs: Vec<usize> = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.delivered && !r.superseded && r.incident_id == incident_id)
            .map(|(i, _)| i)
            .collect();
        let Some(&base) = idxs.first() else {
            return Ok(None);
        };
        if idxs.len() == 1 {
            return Ok(Some(self.records[base].text.clone()));
        }
        let mut combined = String::new();
        for &i in &idxs {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&self.records[i].text);
        }
        let combined = truncate_utf8(&combined, MAX_TIMELINE_BYTES);
        let mut updated = self.records[base].clone();
        updated.text = combined.clone();
        self.persist(&updated)?;
        self.records[base] = updated;
        for &i in &idxs[1..] {
            let mut rec = self.records[i].clone();
            rec.superseded = true;
            self.persist(&rec)?;
            self.records[i] = rec;
        }
        Ok(Some(combined))
    }

    /// Bounded batch of undelivered messages whose retry time has arrived.
    pub fn due(&self, now_unix: u64) -> Vec<&DurableRecord> {
        self.due_with_limit(now_unix, DEFAULT_DUE_LIMIT)
    }

    pub fn due_with_limit(&self, now_unix: u64, limit: usize) -> Vec<&DurableRecord> {
        self.records
            .iter()
            .filter(|r| !r.delivered && !r.superseded && r.next_retry_unix <= now_unix)
            .take(limit.max(1))
            .collect()
    }

    pub fn mark_delivered(&mut self, message_id: &str) -> Result<(), OutboxError> {
        let idx = self
            .records
            .iter()
            .position(|r| r.message_id == message_id)
            .ok_or(OutboxError::NotFound)?;
        if self.records[idx].delivered {
            return Err(OutboxError::NotPending);
        }
        let mut updated = self.records[idx].clone();
        updated.delivered = true;
        self.persist(&updated)?;
        self.records[idx] = updated;
        Ok(())
    }

    /// Record a failed attempt. `retry_after_secs` overrides exponential
    /// backoff (e.g. Telegram 429 Retry-After). Returns the next retry time.
    pub fn mark_retry(
        &mut self,
        message_id: &str,
        attempt: u32,
        now_unix: u64,
        retry_after_secs: Option<u64>,
    ) -> Result<u64, OutboxError> {
        let idx = self
            .records
            .iter()
            .position(|r| r.message_id == message_id)
            .ok_or(OutboxError::NotFound)?;
        let mut updated = self.records[idx].clone();
        updated.attempts = attempt.max(updated.attempts.saturating_add(1));
        let shift = updated.attempts.saturating_sub(1).min(20);
        let exp = self.base_backoff_secs.saturating_mul(1u64 << shift);
        let mut delay = exp.min(self.max_backoff_secs);
        if let Some(ra) = retry_after_secs {
            delay = delay.max(ra);
        }
        updated.next_retry_unix = now_unix.saturating_add(delay);
        self.persist(&updated)?;
        self.records[idx] = updated.clone();
        Ok(updated.next_retry_unix)
    }

    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}
