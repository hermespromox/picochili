//! Retry policy for transient model-stream failures.

use serde::{Deserialize, Serialize};

/// Maximum automatic retries before any visible output or tool dispatch.
pub const MAX_RETRIES: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Transient,
    Auth,
    Malformed,
    Timeout,
}

impl FailureKind {
    /// Only transient transport failures are eligible for automatic retry.
    /// Authentication and malformed-data failures are never retried.
    pub fn is_retry_eligible(&self) -> bool {
        matches!(self, FailureKind::Transient)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            FailureKind::Transient => "transient",
            FailureKind::Auth => "auth",
            FailureKind::Malformed => "malformed",
            FailureKind::Timeout => "timeout",
        }
    }
}

/// Whether a stream failure may be retried. Eligible only for transient
/// failures, strictly before visible output or tool dispatch, and at most
/// [`MAX_RETRIES`] times per turn.
pub fn retry_allowed(
    kind: FailureKind,
    visible_output: bool,
    tool_dispatched: bool,
    retries_used: u8,
) -> bool {
    kind.is_retry_eligible() && !visible_output && !tool_dispatched && retries_used < MAX_RETRIES
}

/// Decision returned by the retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Retry { attempt: u8 },
    Fail,
}

pub fn decide_retry(
    kind: FailureKind,
    visible_output: bool,
    tool_dispatched: bool,
    retries_used: u8,
) -> RetryDecision {
    if retry_allowed(kind, visible_output, tool_dispatched, retries_used) {
        RetryDecision::Retry {
            attempt: retries_used + 1,
        }
    } else {
        RetryDecision::Fail
    }
}
