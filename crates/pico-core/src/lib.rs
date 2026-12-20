//! Typed events, budgets, cancellation, clock and pure turn state transitions.
#![forbid(unsafe_code)]

/// Crate marker used by `picohermes doctor`.
pub const CRATE: &str = "pico-core";

pub mod cancel;
pub mod clock;
pub mod limits;
pub mod retry;
pub mod state;
pub mod types;

pub use cancel::{CancellationToken, Cancelled};
pub use clock::{
    deadline_reached, time_remaining, Clock, Deadline, DeterministicClock, FakeClock, MonoTime,
    SystemClock, UtcTime,
};
pub use limits::{LimitKind, Limits, TurnBudget, KIB, MIB};
pub use retry::{decide_retry, retry_allowed, FailureKind, RetryDecision, MAX_RETRIES};
pub use state::{apply, Effect, Phase, Transition, TransitionError, TurnEvent, TurnState};
pub use types::{Origin, SessionId, TerminalReason, TerminalState, TurnId, TurnStatus};
