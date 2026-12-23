//! Telegram polling/outbox, scheduler, incident state machine.
//!
//! Pure logic: no real network calls and no wall-clock reads in this crate.
//! Transport traits and persistence callbacks are defined here; tests use
//! in-memory implementations.
#![forbid(unsafe_code)]

pub mod chat;
pub mod clock;
pub mod incident;
pub mod monitor;
pub mod outbox;
pub mod runtime;
pub mod scheduler;
pub mod scheduler_service;
pub mod telegram;
pub mod webhook_channel;

/// Crate marker used by `picochili doctor`.
pub const CRATE: &str = "pico-gateway";

pub use clock::{Clock, ManualClock};
pub use incident::{
    AlertKind, AlertPayload, CheckKey, CheckMachine, IncidentState, IncidentTracker, Severity,
    Transition, FAILURES_TO_OPEN, SUCCESSES_TO_RESOLVE, SUPPRESSION_SECS,
};
pub use monitor::{
    AlertSink, CheckStatus, Dimension, MonitorService, Probe, ProbeOutcome, ProbeReport,
};
pub use outbox::{
    classify_http_status, DeadReason, DeliveryFailure, DeliveryStatus, DurableOutbox,
    DurableRecord, Outbox, OutboxError, OutboxRecord, OutboxState, RetryDecision, TimelineEntry,
    DELIVERY_SEMANTICS, MAX_TIMELINE_BYTES,
};
pub use runtime::{parse_retry_after, BoxFuture, StopHandle, StopToken};
pub use scheduler::{
    DueBatch, DueRun, Job, JobKind, Requests, Schedule, Scheduler, SchedulerState, SpendCap, Tokens,
};
pub use scheduler_service::{ScheduledRun, SchedulerHandler, SchedulerService, TickReport};
pub use telegram::{
    chunk_text, parse_approval_command, parse_callback_data, parse_command, truncate_utf16,
    utf16_len, ApprovalCommand, ApprovalParse, BatchOutcome, CallbackAction, CallbackData,
    CallbackError, CallbackQuery, CallbackResponse, Chat, ChatKind, Command, DedupeStore,
    DeliveryReport, IgnoreReason, MediaAttachment, MediaKind, Message, PendingCallbacks,
    PollReport, RawUpdate, RejectionKind, StoreError, TelegramApi, TelegramHandler,
    TelegramProcessor, TelegramService, UpdateHandler, UpdateStatus, UpdateStore, User,
    DEFAULT_MAX_UPDATE_BYTES, MAX_APPROVAL_NONCE_BYTES, TELEGRAM_MAX_UTF16,
};
