//! Pure turn state machine. Every turn is driven by events to exactly one
//! terminal state; once terminal, no further event is accepted.

mod apply;

pub use apply::apply;

use crate::limits::{LimitKind, Limits, TurnBudget};
use crate::retry::FailureKind;
use crate::types::{Origin, SessionId, TerminalReason, TerminalState, TurnId, TurnStatus};
use serde::{Deserialize, Serialize};

/// Lifecycle phase of a non-terminal turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    New,
    Created,
    Admitted,
}

/// Side effect requested by a transition. The state machine itself performs no I/O.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Effect {
    None,
    RetryModel { attempt: u8 },
    DispatchTool { call_id: String },
    ContinueModel,
    CancelInFlight,
    Terminal { state: TerminalState },
}

/// All events that can be applied to a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnEvent {
    TurnCreated {
        session_id: SessionId,
        origin: Origin,
    },
    TurnAdmitted,
    ModelTextDelta {
        text: String,
    },
    ToolCallIntent {
        call_id: String,
        tool_name: String,
        args_bytes: usize,
        arguments_complete: bool,
        authorized: bool,
    },
    ToolResult {
        call_id: String,
    },
    TurnCancelled {
        reason: Option<String>,
    },
    LimitHit {
        limit: LimitKind,
    },
    StreamFailed {
        kind: FailureKind,
        detail: String,
    },
    StreamCompleted,
    TurnInterrupted {
        reason: String,
    },
}

/// Rejected transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionError {
    TerminalAlreadyReached(TerminalState),
    InvalidPhase { phase: Phase, event: &'static str },
    InvalidIdentity,
    InvalidToolCall(String),
    IncompleteToolCall(String),
    UnauthorizedToolCall(String),
    DuplicateToolCall(String),
    UnknownToolCall(String),
    DuplicateToolResult(String),
    IncompleteToolCalls { pending: usize },
}

/// Result of a legal transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub state: TurnState,
    pub effect: Effect,
}

/// State of one turn. Immutable from the caller's perspective: `apply` clones
/// and returns a new value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnState {
    turn_id: TurnId,
    session_id: Option<SessionId>,
    origin: Option<Origin>,
    phase: Phase,
    terminal: Option<TerminalReason>,
    visible_output: bool,
    tool_dispatched: bool,
    retries_used: u8,
    budget: TurnBudget,
    limits: Limits,
    accepted_calls: Vec<String>,
    pending_calls: Vec<String>,
    round_open: bool,
}

impl TurnState {
    pub fn new(turn_id: TurnId) -> Self {
        Self::with_limits(turn_id, Limits::default())
    }

    pub fn with_limits(turn_id: TurnId, limits: Limits) -> Self {
        Self {
            turn_id,
            session_id: None,
            origin: None,
            phase: Phase::New,
            terminal: None,
            visible_output: false,
            tool_dispatched: false,
            retries_used: 0,
            budget: TurnBudget::from_limits(&limits),
            limits,
            accepted_calls: Vec::new(),
            pending_calls: Vec::new(),
            round_open: false,
        }
    }

    pub fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }
    pub fn origin(&self) -> Option<&Origin> {
        self.origin.as_ref()
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn terminal_reason(&self) -> Option<&TerminalReason> {
        self.terminal.as_ref()
    }
    pub fn terminal_state(&self) -> Option<TerminalState> {
        self.terminal.as_ref().map(TerminalReason::state)
    }
    pub fn status(&self) -> TurnStatus {
        match self.terminal_state() {
            Some(state) => TurnStatus::Terminal { state },
            None => TurnStatus::Active,
        }
    }
    pub fn is_terminal(&self) -> bool {
        self.terminal.is_some()
    }
    pub fn visible_output(&self) -> bool {
        self.visible_output
    }
    pub fn tool_dispatched(&self) -> bool {
        self.tool_dispatched
    }
    pub fn retries_used(&self) -> u8 {
        self.retries_used
    }
    pub fn budget(&self) -> TurnBudget {
        self.budget
    }
    pub fn limits(&self) -> &Limits {
        &self.limits
    }
    pub fn accepted_calls(&self) -> &[String] {
        &self.accepted_calls
    }
    pub fn pending_calls(&self) -> &[String] {
        &self.pending_calls
    }
    pub fn round_open(&self) -> bool {
        self.round_open
    }

    pub(crate) fn finish(mut self, reason: TerminalReason, effect: Effect) -> Transition {
        let state = reason.state();
        self.terminal = Some(reason);
        let effect = match effect {
            Effect::CancelInFlight => Effect::CancelInFlight,
            _ => Effect::Terminal { state },
        };
        Transition {
            state: self,
            effect,
        }
    }

    pub(crate) fn require_admitted(&self, event: &'static str) -> Result<(), TransitionError> {
        if self.phase == Phase::Admitted {
            Ok(())
        } else {
            Err(TransitionError::InvalidPhase {
                phase: self.phase,
                event,
            })
        }
    }
}
