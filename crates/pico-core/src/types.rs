//! Core identifiers, origins and terminal state types.

use crate::limits::LimitKind;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Opaque turn identifier. Assigned once at admission and never reused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TurnId(String);

impl TurnId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TurnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for TurnId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// Opaque session identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SessionId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// Authenticated origin of a turn.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Origin {
    Cli,
    TelegramOwner { user_id: u64, chat_id: i64 },
}

impl Origin {
    pub fn is_cli(&self) -> bool {
        matches!(self, Origin::Cli)
    }
    pub fn is_telegram_owner(&self) -> bool {
        matches!(self, Origin::TelegramOwner { .. })
    }
}

/// The only five legal terminal outcomes for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalState {
    Completed,
    Cancelled,
    Failed,
    BudgetExhausted,
    Interrupted,
}

impl fmt::Display for TerminalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            TerminalState::Completed => "completed",
            TerminalState::Cancelled => "cancelled",
            TerminalState::Failed => "failed",
            TerminalState::BudgetExhausted => "budget_exhausted",
            TerminalState::Interrupted => "interrupted",
        };
        f.write_str(s)
    }
}

/// Status of a turn: either active or terminal in exactly one state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnStatus {
    Active,
    Terminal { state: TerminalState },
}

impl TurnStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, TurnStatus::Terminal { .. })
    }
}

/// Why a turn reached its terminal state. The variant always matches the
/// `TerminalState` reported by [`TerminalReason::state`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalReason {
    Completed,
    Cancelled { detail: String },
    Failed { detail: String },
    BudgetExhausted { limit: LimitKind },
    Interrupted { detail: String },
}

impl TerminalReason {
    pub fn state(&self) -> TerminalState {
        match self {
            TerminalReason::Completed => TerminalState::Completed,
            TerminalReason::Cancelled { .. } => TerminalState::Cancelled,
            TerminalReason::Failed { .. } => TerminalState::Failed,
            TerminalReason::BudgetExhausted { .. } => TerminalState::BudgetExhausted,
            TerminalReason::Interrupted { .. } => TerminalState::Interrupted,
        }
    }

    /// Short, non-empty human-readable reason recorded with the terminal state.
    pub fn detail(&self) -> String {
        match self {
            TerminalReason::Completed => "completed".to_owned(),
            TerminalReason::Cancelled { detail }
            | TerminalReason::Failed { detail }
            | TerminalReason::Interrupted { detail } => detail.clone(),
            TerminalReason::BudgetExhausted { limit } => format!("limit hit: {}", limit.as_str()),
        }
    }
}

impl fmt::Display for TerminalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.state(), self.detail())
    }
}
