//! Telegram polling/outbox, scheduler, incident state machine.
//!
//! Pure logic: no real network calls and no wall-clock reads in this crate.
//! Transport traits and persistence callbacks are defined here; tests use
//! in-memory implementations.
#![forbid(unsafe_code)]

pub mod clock;
pub mod incident;
pub mod outbox;
pub mod scheduler;
pub mod telegram;

/// Crate marker used by `picohermes doctor`.
pub const CRATE: &str = "pico-gateway";

pub use clock::{Clock, ManualClock};
pub use incident::{
    AlertKind, AlertPayload, CheckKey, CheckMachine, IncidentState, IncidentTracker, Severity,
    Transition, FAILURES_TO_OPEN, SUCCESSES_TO_RESOLVE, SUPPRESSION_SECS,
};
pub use outbox::{
    classify_http_status, DeadReason, DeliveryFailure, DeliveryStatus, Outbox, OutboxError,
    OutboxRecord, OutboxState, RetryDecision, TimelineEntry, DELIVERY_SEMANTICS,
};
pub use scheduler::{
    DueBatch, DueRun, Job, JobKind, Requests, Schedule, Scheduler, SchedulerState, SpendCap,
    Tokens,
};
pub use telegram::{
    chunk_text, parse_command, utf16_len, BatchOutcome, Chat, ChatKind, Command, IgnoreReason,
    Message, RawUpdate, RejectionKind, StoreError, TelegramProcessor, UpdateHandler, UpdateStatus,
    UpdateStore, User, DEFAULT_MAX_UPDATE_BYTES, TELEGRAM_MAX_UTF16,
};
