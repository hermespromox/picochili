//! Versioned record format for the segmented JSONL store.
//!
//! Every segment starts with a magic/version header line. Each record line is a
//! JSON object with `sequence`, `session`, `turn`, `kind`, `timestamp`,
//! `payload` and `checksum` (SHA-256 hex over the canonical serialization of
//! the other fields).

use crate::error::StoreError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Magic string in the first line of every segment.
pub const MAGIC: &str = "pico-store";
/// Current on-disk format version.
pub const FORMAT_VERSION: u32 = 1;
/// Hard cap on a serialized record line, including its trailing newline.
pub const MAX_RECORD_BYTES: usize = 64 * 1024;

/// Kind of a record.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    User,
    Assistant,
    ToolCall,
    ToolResult,
    System,
    /// Ordered data chunk for an oversized payload.
    Chunk,
    /// Final commit record for a chunked payload or a turn terminal marker.
    Commit,
    Note,
    /// Persisted context summary for a session window.
    Summary,
}

impl RecordKind {
    pub fn code(self) -> u8 {
        match self {
            RecordKind::User => 1,
            RecordKind::Assistant => 2,
            RecordKind::ToolCall => 3,
            RecordKind::ToolResult => 4,
            RecordKind::System => 5,
            RecordKind::Chunk => 6,
            RecordKind::Commit => 7,
            RecordKind::Note => 8,
            RecordKind::Summary => 9,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => RecordKind::User,
            2 => RecordKind::Assistant,
            3 => RecordKind::ToolCall,
            4 => RecordKind::ToolResult,
            5 => RecordKind::System,
            6 => RecordKind::Chunk,
            7 => RecordKind::Commit,
            8 => RecordKind::Note,
            9 => RecordKind::Summary,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RecordKind::User => "user",
            RecordKind::Assistant => "assistant",
            RecordKind::ToolCall => "tool_call",
            RecordKind::ToolResult => "tool_result",
            RecordKind::System => "system",
            RecordKind::Chunk => "chunk",
            RecordKind::Commit => "commit",
            RecordKind::Note => "note",
            RecordKind::Summary => "summary",
        }
    }

    pub fn parse_kind(s: &str) -> Option<Self> {
        Some(match s {
            "user" => RecordKind::User,
            "assistant" => RecordKind::Assistant,
            "tool_call" => RecordKind::ToolCall,
            "tool_result" => RecordKind::ToolResult,
            "system" => RecordKind::System,
            "chunk" => RecordKind::Chunk,
            "commit" => RecordKind::Commit,
            "note" => RecordKind::Note,
            "summary" => RecordKind::Summary,
            _ => return None,
        })
    }
}

/// Terminal state written by [`crate::Store::commit_turn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalState {
    Completed,
    Cancelled,
    Failed,
    BudgetExhausted,
    Interrupted,
}

impl TerminalState {
    pub fn as_str(self) -> &'static str {
        match self {
            TerminalState::Completed => "completed",
            TerminalState::Cancelled => "cancelled",
            TerminalState::Failed => "failed",
            TerminalState::BudgetExhausted => "budget_exhausted",
            TerminalState::Interrupted => "interrupted",
        }
    }
}

/// First line of every segment.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SegmentHeader {
    pub magic: String,
    pub version: u32,
}

impl SegmentHeader {
    pub fn current() -> Self {
        SegmentHeader {
            magic: MAGIC.to_string(),
            version: FORMAT_VERSION,
        }
    }
}

/// Serialized header line including newline.
pub fn header_line() -> Vec<u8> {
    let mut out = serde_json::to_vec(&SegmentHeader::current()).expect("header serializes");
    out.push(b'\n');
    out
}

/// Validate a header line (without trailing newline).
pub fn valid_header(line: &str) -> bool {
    match serde_json::from_str::<SegmentHeader>(line) {
        Ok(h) => h.magic == MAGIC && h.version == FORMAT_VERSION,
        Err(_) => false,
    }
}

/// A persisted record.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Record {
    pub sequence: u64,
    pub session: String,
    pub turn: u64,
    pub kind: RecordKind,
    pub timestamp: String,
    pub payload: Value,
    pub checksum: String,
}

#[derive(Serialize)]
struct RecordBodyRef<'a> {
    sequence: u64,
    session: &'a str,
    turn: u64,
    kind: RecordKind,
    timestamp: &'a str,
    payload: &'a Value,
}

/// Hex encode bytes (lowercase, no dependency).
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// SHA-256 over arbitrary bytes, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

/// Canonical serialization of a record without its checksum field.
pub fn canonical_body(
    sequence: u64,
    session: &str,
    turn: u64,
    kind: RecordKind,
    timestamp: &str,
    payload: &Value,
) -> Vec<u8> {
    serde_json::to_vec(&RecordBodyRef {
        sequence,
        session,
        turn,
        kind,
        timestamp,
        payload,
    })
    .expect("record body serializes")
}

impl Record {
    /// Construct a record, computing its checksum.
    pub fn new(
        sequence: u64,
        session: impl Into<String>,
        turn: u64,
        kind: RecordKind,
        timestamp: impl Into<String>,
        payload: Value,
    ) -> Self {
        let session = session.into();
        let timestamp = timestamp.into();
        let checksum = sha256_hex(&canonical_body(
            sequence, &session, turn, kind, &timestamp, &payload,
        ));
        Record {
            sequence,
            session,
            turn,
            kind,
            timestamp,
            payload,
            checksum,
        }
    }

    /// Recompute and compare the checksum.
    pub fn verify(&self) -> bool {
        let expected = sha256_hex(&canonical_body(
            self.sequence,
            &self.session,
            self.turn,
            self.kind,
            &self.timestamp,
            &self.payload,
        ));
        expected == self.checksum
    }

    /// Serialized line, including trailing newline.
    pub fn to_line(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec(self).expect("record serializes");
        out.push(b'\n');
        out
    }

    /// Parse and verify a single line (without trailing newline).
    pub fn from_line(line: &str) -> Result<Record, StoreError> {
        let rec: Record = serde_json::from_str(line).map_err(StoreError::Json)?;
        if !rec.verify() {
            return Err(StoreError::corruption(format!(
                "checksum mismatch at sequence {}",
                rec.sequence
            )));
        }
        Ok(rec)
    }
}

/// Extract the terminal state string from a commit record payload, if present.
pub fn terminal_of(payload: &Value) -> Option<String> {
    payload
        .get("terminal")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Whether a commit payload is the final commit of a chunked payload.
pub fn is_chunk_commit(payload: &Value) -> bool {
    payload
        .get("chunked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}
