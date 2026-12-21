//! Session context summaries persisted as first-class store records.

use serde::{Deserialize, Serialize};

/// Hard cap on summary text bytes; oversized summaries are rejected, never
/// truncated.
pub const MAX_SUMMARY_BYTES: usize = 16 * 1024;

/// Input for [`crate::Store::append_summary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryInput<'a> {
    pub session: &'a str,
    pub version: u32,
    pub source_seq_start: u64,
    pub source_seq_end: u64,
    pub text: &'a str,
}

/// A persisted summary record returned by [`crate::Store::append_summary`]
/// and [`crate::Store::latest_summary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryRecord {
    pub id: String,
    pub session: String,
    pub version: u32,
    pub source_seq_start: u64,
    pub source_seq_end: u64,
    pub text: String,
    pub created_unix: u64,
}
