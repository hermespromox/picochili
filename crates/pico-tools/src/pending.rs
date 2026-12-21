//! Bounded pending-approval store for side-effecting tools.
//!
//! A tool call asks for approval via [`PendingApprovals::request`], which
//! assigns a deterministic nonce derived from the operation name, the
//! argument digest and a monotonic counter (SHA-256, never raw arguments).
//! The owner later approves or denies by nonce; approving yields a bound
//! [`Approval`] that can be consumed by the existing [`ApprovalStore`].
//! Entries expire against an injected clock and are single-use.

use std::collections::VecDeque;

use crate::approval::{validate_approval_fields, Approval, ApprovalError};

/// Default bound on pending approval entries.
pub const PENDING_CAPACITY: usize = 64;

/// Deterministic, bounded queue of pending approvals. Oldest entries are
/// evicted when the cap is reached.
#[derive(Debug, Clone)]
pub struct PendingApprovals {
    cap: usize,
    counter: u64,
    entries: VecDeque<Approval>,
}

impl Default for PendingApprovals {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingApprovals {
    pub fn new() -> Self {
        Self::with_capacity(PENDING_CAPACITY)
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            counter: 0,
            entries: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn contains(&self, nonce: &str) -> bool {
        self.entries.iter().any(|a| a.nonce == nonce)
    }

    /// Derive a deterministic nonce from operation, argument digest and the
    /// request counter. Raw arguments are never stored or logged.
    fn derive_nonce(operation: &str, args_digest: &str, counter: u64) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"pico-approval-nonce\x00");
        h.update(operation.as_bytes());
        h.update([0u8]);
        h.update(args_digest.as_bytes());
        h.update([0u8]);
        h.update(counter.to_le_bytes());
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Register a pending approval template (its `nonce` is replaced) and
    /// return the generated nonce. Evicts the oldest entry when full.
    pub fn request(&mut self, approval: Approval) -> Result<String, ApprovalError> {
        // Reject malformed operation/owner/digest before consuming a counter.
        let mut probe = approval;
        probe.nonce = "01234567".to_string();
        validate_approval_fields(&probe)?;

        let nonce = loop {
            let candidate = Self::derive_nonce(&probe.operation, &probe.args_digest, self.counter);
            self.counter = self.counter.wrapping_add(1);
            if !self.contains(&candidate) {
                break candidate;
            }
        };
        probe.nonce = nonce.clone();
        validate_approval_fields(&probe)?;
        if self.entries.len() >= self.cap {
            self.entries.pop_front();
        }
        self.entries.push_back(probe);
        Ok(nonce)
    }

    /// Approve a pending request. The owner must match the request owner and
    /// the entry must not be expired at `now_unix`. The entry is removed, so a
    /// nonce can only be approved once.
    pub fn approve(
        &mut self,
        owner: &str,
        nonce: &str,
        now_unix: u64,
    ) -> Result<Approval, ApprovalError> {
        let idx = self
            .entries
            .iter()
            .position(|a| a.nonce == nonce)
            .ok_or(ApprovalError::UnknownNonce)?;
        if self.entries[idx].owner != owner {
            return Err(ApprovalError::OwnerMismatch);
        }
        if self.entries[idx].is_expired(now_unix) {
            self.entries.remove(idx);
            return Err(ApprovalError::Expired);
        }
        self.entries.remove(idx).ok_or(ApprovalError::UnknownNonce)
    }

    /// Deny a pending request. Wrong owners are rejected and the entry kept.
    pub fn deny(&mut self, owner: &str, nonce: &str) -> Result<(), ApprovalError> {
        let idx = self
            .entries
            .iter()
            .position(|a| a.nonce == nonce)
            .ok_or(ApprovalError::UnknownNonce)?;
        if self.entries[idx].owner != owner {
            return Err(ApprovalError::OwnerMismatch);
        }
        self.entries.remove(idx);
        Ok(())
    }

    /// Drop all entries expired at `now_unix`, returning their nonces.
    pub fn poll_expired(&mut self, now_unix: u64) -> Vec<String> {
        let mut expired = Vec::new();
        let mut kept = VecDeque::with_capacity(self.entries.len());
        while let Some(entry) = self.entries.pop_front() {
            if entry.is_expired(now_unix) {
                expired.push(entry.nonce);
            } else {
                kept.push_back(entry);
            }
        }
        self.entries = kept;
        expired
    }
}
