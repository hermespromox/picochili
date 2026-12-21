//! Durable outbox with bounded retries and stale-transition coalescing.
//!
//! Delivery is at-least-once, never exactly-once: a crash after remote
//! acceptance can duplicate a message. Every message carries a visible
//! incident ID.

pub mod durable;
pub mod retry;
pub use durable::{DurableRecord, Outbox as DurableOutbox, MAX_TIMELINE_BYTES};
pub use retry::{classify_http_status, DeadReason, DeliveryFailure, DeliveryStatus, RetryDecision};

use serde::{Deserialize, Serialize};

pub const DELIVERY_SEMANTICS: &str =
    "at-least-once: a crash after remote acceptance may duplicate delivery; incident IDs stay visible";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEntry {
    pub at: u64,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutboxState {
    Pending,
    Delivered,
    Dead,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxRecord {
    pub message_id: String,
    pub incident_id: String,
    pub text: String,
    pub attempts: u32,
    pub next_retry_at: u64,
    pub deadline_at: u64,
    pub created_at: u64,
    pub state: OutboxState,
    pub timeline: Vec<TimelineEntry>,
    pub last_status: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxError {
    NotFound,
    NotPending,
    Io,
}

#[derive(Debug, Clone)]
pub struct Outbox {
    records: Vec<OutboxRecord>,
    next_seq: u64,
    base_backoff_secs: u64,
    max_backoff_secs: u64,
    max_attempts: u32,
}

impl Default for Outbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Outbox {
    pub fn new() -> Self {
        Self {
            records: Vec::new(),
            next_seq: 1,
            base_backoff_secs: 5,
            max_backoff_secs: 300,
            max_attempts: 6,
        }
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

    pub fn record(&self, message_id: &str) -> Option<&OutboxRecord> {
        self.records.iter().find(|r| r.message_id == message_id)
    }

    pub fn records(&self) -> &[OutboxRecord] {
        &self.records
    }

    fn render(incident_id: &str, timeline: &[TimelineEntry]) -> String {
        let mut out = format!("incident={incident_id}");
        for entry in timeline {
            out.push_str(&format!("\n- {}: {}", entry.at, entry.text));
        }
        out
    }

    fn insert(
        &mut self,
        incident_id: &str,
        text: &str,
        at: u64,
        now: u64,
        deadline_at: u64,
    ) -> String {
        let message_id = format!("msg-{}", self.next_seq);
        self.next_seq += 1;
        let timeline = vec![TimelineEntry {
            at,
            text: text.to_string(),
        }];
        let rendered = Self::render(incident_id, &timeline);
        self.records.push(OutboxRecord {
            message_id: message_id.clone(),
            incident_id: incident_id.to_string(),
            text: rendered,
            attempts: 0,
            next_retry_at: now,
            deadline_at,
            created_at: now,
            state: OutboxState::Pending,
            timeline,
            last_status: None,
        });
        message_id
    }

    /// Enqueue a message tied to an incident; due immediately.
    pub fn enqueue(
        &mut self,
        incident_id: impl Into<String>,
        text: impl Into<String>,
        now: u64,
        deadline_at: u64,
    ) -> String {
        let text = text.into();
        self.enqueue_transition(incident_id, text, now, now, deadline_at)
    }

    /// Enqueue a transition, coalescing with an existing pending message for
    /// the same incident into one timeline message.
    pub fn enqueue_transition(
        &mut self,
        incident_id: impl Into<String>,
        text: impl Into<String>,
        at: u64,
        now: u64,
        deadline_at: u64,
    ) -> String {
        let incident_id = incident_id.into();
        let text = text.into();
        if let Some(rec) = self
            .records
            .iter_mut()
            .find(|r| r.incident_id == incident_id && r.state == OutboxState::Pending)
        {
            rec.timeline.push(TimelineEntry {
                at,
                text: text.clone(),
            });
            rec.text = Self::render(&rec.incident_id, &rec.timeline);
            return rec.message_id.clone();
        }
        self.insert(&incident_id, &text, at, now, deadline_at)
    }

    /// Pending records whose retry time has arrived, oldest first.
    pub fn due(&self, now: u64) -> Vec<&OutboxRecord> {
        let mut due: Vec<&OutboxRecord> = self
            .records
            .iter()
            .filter(|r| r.state == OutboxState::Pending && r.next_retry_at <= now)
            .collect();
        due.sort_by(|a, b| {
            a.next_retry_at
                .cmp(&b.next_retry_at)
                .then_with(|| a.message_id.cmp(&b.message_id))
        });
        due
    }

    pub fn record_delivered(&mut self, message_id: &str) -> Result<(), OutboxError> {
        let rec = self
            .records
            .iter_mut()
            .find(|r| r.message_id == message_id)
            .ok_or(OutboxError::NotFound)?;
        if rec.state != OutboxState::Pending {
            return Err(OutboxError::NotPending);
        }
        rec.state = OutboxState::Delivered;
        Ok(())
    }

    /// Record a failed attempt and compute the next retry respecting
    /// Retry-After, capped backoff, attempt limit and the absolute deadline.
    pub fn record_failure(
        &mut self,
        message_id: &str,
        failure: DeliveryFailure,
        now: u64,
    ) -> Result<RetryDecision, OutboxError> {
        let rec = self
            .records
            .iter_mut()
            .find(|r| r.message_id == message_id)
            .ok_or(OutboxError::NotFound)?;
        if rec.state != OutboxState::Pending {
            return Err(OutboxError::NotPending);
        }
        rec.attempts += 1;
        rec.last_status = failure.status;
        let class = failure.class();
        if matches!(class, DeliveryStatus::Permanent | DeliveryStatus::Delivered) {
            rec.state = OutboxState::Dead;
            return Ok(RetryDecision::Dead {
                reason: DeadReason::Permanent,
            });
        }
        if now >= rec.deadline_at {
            rec.state = OutboxState::Dead;
            return Ok(RetryDecision::Dead {
                reason: DeadReason::Deadline,
            });
        }
        if rec.attempts >= self.max_attempts {
            rec.state = OutboxState::Dead;
            return Ok(RetryDecision::Dead {
                reason: DeadReason::MaxAttempts,
            });
        }
        let shift = rec.attempts.saturating_sub(1).min(20);
        let exp = self.base_backoff_secs.saturating_mul(1u64 << shift);
        let mut delay = exp.min(self.max_backoff_secs);
        if let Some(retry_after) = failure.retry_after_secs {
            delay = delay.max(retry_after);
        }
        let next = now.saturating_add(delay);
        if next > rec.deadline_at {
            rec.state = OutboxState::Dead;
            return Ok(RetryDecision::Dead {
                reason: DeadReason::Deadline,
            });
        }
        rec.next_retry_at = next;
        Ok(RetryDecision::Rescheduled {
            next_retry_at: next,
        })
    }
}
