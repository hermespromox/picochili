//! Versioned segmented JSONL store with checksums, chunking, indexes,
//! recovery, quotas and durable snapshots.
//!
//! This crate owns the on-disk session log for PicoChili. It is strictly
//! safe Rust (`#![forbid(unsafe_code)]`) and has no SQLite or C dependencies.

#![forbid(unsafe_code)]

pub mod attachments;
pub mod error;
pub mod fsutil;
pub mod goals;
pub mod import;
mod import_apply;
mod import_scan;
pub mod index;
pub mod memory;
pub mod missions;
pub mod query;
pub mod record;
pub mod semantic;
mod skill_fs;
mod skill_meta;
pub mod skills;
mod skills_pending;
pub mod store;
pub mod summary;
pub mod tasks;
pub mod time;
pub mod workflow;

pub use attachments::{AttachmentMeta, AttachmentStore, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_LIST};
pub use error::StoreError;
pub use import::{
    ImportConflict, ImportKind, ImportPlan, ImportReport, ManifestEntry, UnsupportedItem,
    UnsupportedKind,
};
pub use index::IndexEntry;
pub use memory::{MemoryFile, DEFAULT_MEMORY_MAX_BYTES};
pub use query::{CancelFlag, CompleteTurn, LogicalEvent, SearchMatch, SearchPage, SearchQuery};
pub use record::{Record, RecordKind, TerminalState, FORMAT_VERSION, MAGIC, MAX_RECORD_BYTES};
pub use skills::{
    PendingSkill, SkillBody, SkillConflict, SkillDependency, SkillStore, SkillSummary,
    DEFAULT_SKILL_BODY_MAX_BYTES,
};
pub use store::{
    list_segments, rebuild_indexes_at, segment_name, Appended, QuarantineEntry, RecoveryReport,
    Store, StoreConfig, TornTail, DEFAULT_MAX_SEGMENT_BYTES, DEFAULT_QUOTA_BYTES,
};
pub use summary::{SummaryInput, SummaryRecord, MAX_SUMMARY_BYTES};

/// Crate marker retained for `picochili doctor`.
pub const CRATE: &str = "pico-store";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-store");
    }
}
