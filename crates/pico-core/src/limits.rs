//! Hard resource limits from the spec and checked per-turn usage counters.

use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const KIB: usize = 1024;
pub const MIB: u64 = 1024 * 1024;

/// Identifies which hard limit was hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitKind {
    ActiveTurns,
    QueueDepth,
    ToolRounds,
    ToolCalls,
    UserInput,
    ToolArgs,
    ToolOutputExposed,
    Request,
    DecodedResponse,
    StreamLine,
    AssembledEvent,
    SkillBody,
    CatalogExcerpt,
    Connect,
    StreamIdle,
    TurnTimeout,
    LiveNetworkOps,
    Storage,
}

impl LimitKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            LimitKind::ActiveTurns => "active_turns",
            LimitKind::QueueDepth => "queue_depth",
            LimitKind::ToolRounds => "tool_rounds",
            LimitKind::ToolCalls => "tool_calls",
            LimitKind::UserInput => "user_input",
            LimitKind::ToolArgs => "tool_args",
            LimitKind::ToolOutputExposed => "tool_output_exposed",
            LimitKind::Request => "request",
            LimitKind::DecodedResponse => "decoded_response",
            LimitKind::StreamLine => "stream_line",
            LimitKind::AssembledEvent => "assembled_event",
            LimitKind::SkillBody => "skill_body",
            LimitKind::CatalogExcerpt => "catalog_excerpt",
            LimitKind::Connect => "connect",
            LimitKind::StreamIdle => "stream_idle",
            LimitKind::TurnTimeout => "turn_timeout",
            LimitKind::LiveNetworkOps => "live_network_ops",
            LimitKind::Storage => "storage",
        }
    }
}

/// Hard upper bounds. Every field is an upper bound, never an allocation hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub active_turns: u32,
    pub queue_depth: u32,
    pub tool_rounds: u32,
    pub max_calls: u32,
    pub user_input: usize,
    pub tool_args: usize,
    pub tool_output_exposed: usize,
    pub request: usize,
    pub decoded_response: usize,
    pub stream_line: usize,
    pub assembled_event: usize,
    pub skill_body: usize,
    pub catalog_excerpt: usize,
    pub connect: Duration,
    pub stream_idle: Duration,
    pub turn_timeout: Duration,
    pub live_network_ops: u32,
    pub storage_mib: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            active_turns: 1,
            queue_depth: 16,
            tool_rounds: 8,
            max_calls: 16,
            user_input: 16 * KIB,
            tool_args: 16 * KIB,
            tool_output_exposed: 16 * KIB,
            request: 256 * KIB,
            decoded_response: 512 * KIB,
            stream_line: 32 * KIB,
            assembled_event: 64 * KIB,
            skill_body: 32 * KIB,
            catalog_excerpt: 8 * KIB,
            connect: Duration::from_secs(5),
            stream_idle: Duration::from_secs(30),
            turn_timeout: Duration::from_secs(180),
            live_network_ops: 3,
            storage_mib: 64,
        }
    }
}

impl Limits {
    /// Byte limit for limits that are measured in bytes, or `None` for counts/timers.
    pub fn byte_limit(&self, kind: LimitKind) -> Option<usize> {
        let value = match kind {
            LimitKind::UserInput => self.user_input,
            LimitKind::ToolArgs => self.tool_args,
            LimitKind::ToolOutputExposed => self.tool_output_exposed,
            LimitKind::Request => self.request,
            LimitKind::DecodedResponse => self.decoded_response,
            LimitKind::StreamLine => self.stream_line,
            LimitKind::AssembledEvent => self.assembled_event,
            LimitKind::SkillBody => self.skill_body,
            LimitKind::CatalogExcerpt => self.catalog_excerpt,
            _ => return None,
        };
        Some(value)
    }

    /// Check a byte count after decoding. Equality with the limit is allowed.
    pub fn check_bytes(&self, kind: LimitKind, bytes: usize) -> Result<(), LimitKind> {
        match self.byte_limit(kind) {
            Some(limit) if bytes > limit => Err(kind),
            Some(_) => Ok(()),
            None => Err(kind),
        }
    }

    pub fn check_user_input(&self, bytes: usize) -> Result<(), LimitKind> {
        self.check_bytes(LimitKind::UserInput, bytes)
    }

    pub fn check_tool_args(&self, bytes: usize) -> Result<(), LimitKind> {
        self.check_bytes(LimitKind::ToolArgs, bytes)
    }

    pub fn check_tool_output(&self, bytes: usize) -> Result<(), LimitKind> {
        self.check_bytes(LimitKind::ToolOutputExposed, bytes)
    }

    /// Time limit for timeout-style limits, or `None` for non-time limits.
    pub fn duration_limit(&self, kind: LimitKind) -> Option<Duration> {
        match kind {
            LimitKind::Connect => Some(self.connect),
            LimitKind::StreamIdle => Some(self.stream_idle),
            LimitKind::TurnTimeout => Some(self.turn_timeout),
            _ => None,
        }
    }
}

/// Checked counters for one turn. Decrement-only; never allocates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnBudget {
    pub rounds_left: u32,
    pub calls_left: u32,
    pub live_network_ops_left: u32,
}

impl TurnBudget {
    pub fn from_limits(limits: &Limits) -> Self {
        Self {
            rounds_left: limits.tool_rounds,
            calls_left: limits.max_calls,
            live_network_ops_left: limits.live_network_ops,
        }
    }

    /// Consume one tool round if available; returns the exhausted limit otherwise.
    pub fn try_consume_round(&mut self) -> Result<(), LimitKind> {
        if self.rounds_left == 0 {
            return Err(LimitKind::ToolRounds);
        }
        self.rounds_left -= 1;
        Ok(())
    }

    /// Consume one tool call if available.
    pub fn try_consume_call(&mut self) -> Result<(), LimitKind> {
        if self.calls_left == 0 {
            return Err(LimitKind::ToolCalls);
        }
        self.calls_left -= 1;
        Ok(())
    }

    /// Consume one live network operation if available.
    pub fn try_consume_live_network_op(&mut self) -> Result<(), LimitKind> {
        if self.live_network_ops_left == 0 {
            return Err(LimitKind::LiveNetworkOps);
        }
        self.live_network_ops_left -= 1;
        Ok(())
    }

    /// Consume a tool dispatch atomically: one call always, plus one round when
    /// the round is not already open. On error nothing is consumed.
    pub fn try_consume_tool_dispatch(&mut self, new_round: bool) -> Result<(), LimitKind> {
        if self.calls_left == 0 {
            return Err(LimitKind::ToolCalls);
        }
        if new_round && self.rounds_left == 0 {
            return Err(LimitKind::ToolRounds);
        }
        self.calls_left -= 1;
        if new_round {
            self.rounds_left -= 1;
        }
        Ok(())
    }
}
