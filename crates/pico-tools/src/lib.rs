//! Tool schemas, permissions, workspace file access and Proxmox probes.
//!
//! Scope of this crate (P3.3, P3.4, P6.1, P6.2, P6.4 logic):
//!
//! * [`schema`]: typed tool argument structs, validation and the 16 KiB serialized
//!   argument cap; unknown fields are rejected.
//! * [`policy`]: effective permissions are a set intersection over `(tool, capability)`
//!   rules from operator policy, origin policy and active task. No parser accepts
//!   grants from model output, logs, remote files or skill text.
//! * [`approval`]: approvals bound to operation, argument digest, owner, expiry and
//!   nonce, verified against an injected clock and consumed exactly once.
//! * [`workspace`]: symlink-safe, directory-relative file access confined to a
//!   workspace with secret, device, special-file and size denials, atomic writes and
//!   SHA-256 preimage checks.
//! * [`probe`]: pure Proxmox probe classification (DNS, TCP, TLS, auth, API health,
//!   workload health) with optional external telemetry freshness and sanitized,
//!   bounded observations. No network calls happen in this crate.
#![forbid(unsafe_code)]

pub mod approval;
pub mod devtools;
pub mod documents;
pub mod git_ops;
pub mod memory;
pub mod office;
pub mod pending;
pub mod pipeline;
pub mod policy;
pub mod probe;
pub mod registry;
pub mod sandbox;
pub mod schema;
pub mod skill;
pub mod ssh;
pub mod terminal;
pub mod web;
pub mod workspace;

pub use memory::{MemoryBackend, MemoryScope, MemoryTool};
pub use pending::{PendingApprovals, PENDING_CAPACITY};
pub use skill::{SkillBackend, SkillTool};
pub use workspace::{
    DirEntryInfo, DirListing, EmptySearch, EntryKind, PathError, ReadOutput, SearchHit,
    SearchSource, Workspace, WorkspaceLimits, WriteOutput,
};

/// Crate marker used by `picochili doctor`.
pub const CRATE: &str = "pico-tools";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-tools");
    }
}
