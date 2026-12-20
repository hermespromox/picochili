//! Delivery failure classification and retry decisions.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStatus {
    Delivered,
    RateLimited,
    Retryable,
    Permanent,
}

/// Classify an HTTP status for delivery: 429 rate-limited, 5xx retryable,
/// other 4xx permanent.
pub fn classify_http_status(status: u16) -> DeliveryStatus {
    match status {
        200..=299 => DeliveryStatus::Delivered,
        429 => DeliveryStatus::RateLimited,
        500..=599 => DeliveryStatus::Retryable,
        _ => DeliveryStatus::Permanent,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryFailure {
    pub status: Option<u16>,
    pub retry_after_secs: Option<u64>,
}

impl DeliveryFailure {
    pub fn status(code: u16) -> Self {
        Self {
            status: Some(code),
            retry_after_secs: None,
        }
    }

    pub fn transport() -> Self {
        Self {
            status: None,
            retry_after_secs: None,
        }
    }

    pub fn class(&self) -> DeliveryStatus {
        match self.status {
            Some(code) => classify_http_status(code),
            None => DeliveryStatus::Retryable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadReason {
    Permanent,
    MaxAttempts,
    Deadline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Rescheduled { next_retry_at: u64 },
    Dead { reason: DeadReason },
}
