//! Local approvals bound to operation, argument digest, owner, expiry and nonce.
//!
//! Approvals are verified against an injected [`Clock`] and consumed exactly
//! once. A successful approval is required in addition to a policy grant for
//! every mutating tool (`write_file`, `patch_file`).

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::schema::ValidatedArgs;

/// Upper bound on retained nonces so the approval store cannot grow without
/// limit; the store reports full instead of silently forgetting a nonce.
pub const MAX_TRACKED_NONCES: usize = 4096;
/// Longest accepted nonce.
pub const MAX_NONCE_BYTES: usize = 128;
/// Longest accepted operation name.
pub const MAX_OPERATION_BYTES: usize = 64;
/// Longest accepted owner identifier.
pub const MAX_OWNER_BYTES: usize = 128;

/// Injected time source. Production code supplies a UTC clock; tests supply a
/// deterministic fake clock.
pub trait Clock {
    fn now_unix(&self) -> u64;
}

/// Deterministic clock for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedClock {
    now_unix: u64,
}

impl FixedClock {
    pub fn new(now_unix: u64) -> Self {
        Self { now_unix }
    }

    pub fn set(&mut self, now_unix: u64) {
        self.now_unix = now_unix;
    }
}

impl Clock for FixedClock {
    fn now_unix(&self) -> u64 {
        self.now_unix
    }
}

/// Approval record bound to one operation and its exact arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    /// Operation/tool name, e.g. `write_file`.
    pub operation: String,
    /// Hex SHA-256 of the canonical arguments.
    pub args_digest: String,
    /// Owner identity that granted the approval.
    pub owner: String,
    /// Unix timestamp at which the approval expires (exclusive).
    pub expires_at_unix: u64,
    /// Single-use nonce.
    pub nonce: String,
}

impl Approval {
    /// Build an approval for an already validated tool call.
    pub fn for_call(
        operation: impl Into<String>,
        args: &ValidatedArgs,
        owner: impl Into<String>,
        now_unix: u64,
        ttl_secs: u64,
        nonce: impl Into<String>,
    ) -> Self {
        let operation = operation.into();
        debug_assert_eq!(operation, args.tool().as_str());
        Self {
            operation,
            args_digest: args.digest_hex(),
            owner: owner.into(),
            expires_at_unix: now_unix.saturating_add(ttl_secs),
            nonce: nonce.into(),
        }
    }

    pub fn is_expired(&self, now_unix: u64) -> bool {
        now_unix >= self.expires_at_unix
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    InvalidOperation,
    InvalidOwner,
    InvalidDigest,
    InvalidNonce,
    OperationMismatch,
    ArgsDigestMismatch,
    OwnerMismatch,
    Expired,
    NonceReused,
    StoreFull,
    UnknownNonce,
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApprovalError::InvalidOperation => f.write_str("approval operation is malformed"),
            ApprovalError::InvalidOwner => f.write_str("approval owner is malformed"),
            ApprovalError::InvalidDigest => f.write_str("approval argument digest is malformed"),
            ApprovalError::InvalidNonce => f.write_str("approval nonce is malformed"),
            ApprovalError::OperationMismatch => {
                f.write_str("approval is for a different operation")
            }
            ApprovalError::ArgsDigestMismatch => {
                f.write_str("approval does not match these arguments")
            }
            ApprovalError::OwnerMismatch => f.write_str("approval belongs to a different owner"),
            ApprovalError::Expired => f.write_str("approval has expired"),
            ApprovalError::NonceReused => f.write_str("approval nonce was already used"),
            ApprovalError::StoreFull => f.write_str("approval nonce store is full"),
            ApprovalError::UnknownNonce => f.write_str("approval nonce is unknown or already used"),
        }
    }
}

impl std::error::Error for ApprovalError {}

/// Tracks consumed nonces so each approval can be used at most once.
#[derive(Debug, Default)]
pub struct ApprovalStore {
    used_nonces: HashSet<String>,
}

impl ApprovalStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn used_count(&self) -> usize {
        self.used_nonces.len()
    }

    /// Verify all bindings against the request and injected clock, then consume
    /// the nonce. Nothing is consumed when any check fails.
    pub fn verify_and_consume(
        &mut self,
        approval: &Approval,
        operation: &str,
        args: &ValidatedArgs,
        owner: &str,
        clock: &dyn Clock,
    ) -> Result<(), ApprovalError> {
        let args_digest = args.digest_hex();
        self.verify_and_consume_digest(approval, operation, &args_digest, owner, clock)
    }

    pub fn verify_and_consume_digest(
        &mut self,
        approval: &Approval,
        operation: &str,
        args_digest: &str,
        owner: &str,
        clock: &dyn Clock,
    ) -> Result<(), ApprovalError> {
        validate_approval_fields(approval)?;
        if approval.operation != operation {
            return Err(ApprovalError::OperationMismatch);
        }
        if !approval.args_digest.eq_ignore_ascii_case(args_digest) {
            return Err(ApprovalError::ArgsDigestMismatch);
        }
        if approval.owner != owner {
            return Err(ApprovalError::OwnerMismatch);
        }
        if approval.is_expired(clock.now_unix()) {
            return Err(ApprovalError::Expired);
        }
        if self.used_nonces.contains(&approval.nonce) {
            return Err(ApprovalError::NonceReused);
        }
        if self.used_nonces.len() >= MAX_TRACKED_NONCES {
            return Err(ApprovalError::StoreFull);
        }
        self.used_nonces.insert(approval.nonce.clone());
        Ok(())
    }
}

pub(crate) fn validate_approval_fields(approval: &Approval) -> Result<(), ApprovalError> {
    if approval.operation.is_empty()
        || approval.operation.len() > MAX_OPERATION_BYTES
        || approval
            .operation
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    {
        return Err(ApprovalError::InvalidOperation);
    }
    if approval.owner.is_empty()
        || approval.owner.len() > MAX_OWNER_BYTES
        || approval
            .owner
            .bytes()
            .any(|b| b == 0 || b.is_ascii_control())
    {
        return Err(ApprovalError::InvalidOwner);
    }
    if approval.args_digest.len() != 64
        || !approval.args_digest.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(ApprovalError::InvalidDigest);
    }
    if approval.nonce.len() < 8
        || approval.nonce.len() > MAX_NONCE_BYTES
        || approval
            .nonce
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    {
        return Err(ApprovalError::InvalidNonce);
    }
    Ok(())
}
