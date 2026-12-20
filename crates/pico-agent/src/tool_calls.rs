//! Tool-round limits and exact call/result pairing.
//!
//! Every accepted tool call — including denied calls — must receive exactly
//! one result. Results are associated with the original call ID, and the final
//! ordered list follows provider order (ascending call index / acceptance
//! order). The turn coordinator enforces the spec limits of at most 8 tool
//! rounds and 16 total tool calls per turn, and produces a visible limit
//! explanation when a limit is reached.

use crate::stream::AcceptedToolCall;
use std::collections::HashMap;
use std::fmt;

pub const MAX_TOOL_ROUNDS: usize = 8;
pub const MAX_TOTAL_TOOL_CALLS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolLimits {
    pub max_rounds: usize,
    pub max_calls: usize,
}

impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            max_rounds: MAX_TOOL_ROUNDS,
            max_calls: MAX_TOTAL_TOOL_CALLS,
        }
    }
}

/// Outcome of executing one accepted tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutcome {
    Success {
        output: String,
    },
    /// Policy denied the call. Still requires and receives a result.
    Denied {
        reason: String,
    },
    Error {
        message: String,
    },
}

impl ToolOutcome {
    pub fn is_denied(&self) -> bool {
        matches!(self, Self::Denied { .. })
    }
}

/// One tool call paired with its single result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedToolResult {
    pub call_id: String,
    pub tool_name: String,
    pub outcome: ToolOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitExplanation {
    pub kind: LimitKind,
    pub max_rounds: usize,
    pub max_calls: usize,
    pub rounds_used: usize,
    pub calls_used: usize,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    ToolRounds,
    TotalCalls,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnError {
    Limit(LimitExplanation),
    DuplicateCallId { id: String },
    UnknownCallId { id: String },
    DuplicateResult { id: String },
    MissingResults { ids: Vec<String> },
}

impl fmt::Display for TurnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit(limit) => write!(f, "{}", limit.message),
            Self::DuplicateCallId { id } => write!(f, "duplicate tool call id `{id}`"),
            Self::UnknownCallId { id } => write!(f, "result for unknown call id `{id}`"),
            Self::DuplicateResult { id } => {
                write!(f, "second result for tool call id `{id}`")
            }
            Self::MissingResults { ids } => {
                write!(f, "missing results for tool call ids: {}", ids.join(", "))
            }
        }
    }
}

impl std::error::Error for TurnError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundAcceptance {
    NoCalls,
    Accepted { round: usize, calls: usize },
}

/// Tracks accepted calls, results, and limits for one turn.
#[derive(Debug)]
pub struct ToolTurn {
    limits: ToolLimits,
    rounds: usize,
    calls_accepted: usize,
    order: Vec<String>,
    accepted: HashMap<String, AcceptedToolCall>,
    results: HashMap<String, PairedToolResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnReport {
    pub rounds_used: usize,
    pub calls_used: usize,
    /// Results in provider (acceptance) order, one per accepted call.
    pub results: Vec<PairedToolResult>,
}

impl ToolTurn {
    pub fn new(limits: ToolLimits) -> Self {
        Self {
            limits,
            rounds: 0,
            calls_accepted: 0,
            order: Vec::new(),
            accepted: HashMap::new(),
            results: HashMap::new(),
        }
    }

    pub fn rounds_used(&self) -> usize {
        self.rounds
    }

    pub fn calls_used(&self) -> usize {
        self.calls_accepted
    }

    /// Accept the tool calls from one completed model response as a single
    /// round. If accepting the batch would exceed either limit, nothing is
    /// accepted and a visible limit explanation is returned instead.
    pub fn accept_calls(
        &mut self,
        calls: Vec<AcceptedToolCall>,
    ) -> Result<RoundAcceptance, TurnError> {
        if calls.is_empty() {
            return Ok(RoundAcceptance::NoCalls);
        }
        let next_round = self.rounds + 1;
        let next_calls = self.calls_accepted + calls.len();
        if next_round > self.limits.max_rounds || next_calls > self.limits.max_calls {
            let kind = if next_round > self.limits.max_rounds {
                LimitKind::ToolRounds
            } else {
                LimitKind::TotalCalls
            };
            return Err(TurnError::Limit(self.limit_explanation(kind)));
        }
        for call in &calls {
            if self.accepted.contains_key(&call.id) {
                return Err(TurnError::DuplicateCallId {
                    id: call.id.clone(),
                });
            }
        }
        let added = calls.len();
        for call in calls {
            self.order.push(call.id.clone());
            self.accepted.insert(call.id.clone(), call);
        }
        self.rounds = next_round;
        self.calls_accepted = next_calls;
        Ok(RoundAcceptance::Accepted {
            round: self.rounds,
            calls: added,
        })
    }

    /// Accepted calls still awaiting a result, in provider order.
    pub fn pending_calls(&self) -> Vec<&AcceptedToolCall> {
        self.order
            .iter()
            .filter(|id| !self.results.contains_key(*id))
            .filter_map(|id| self.accepted.get(id))
            .collect()
    }

    /// Record exactly one result for an accepted call. Denials use
    /// [`ToolOutcome::Denied`] and are recorded like any other result.
    pub fn record_result(&mut self, call_id: &str, outcome: ToolOutcome) -> Result<(), TurnError> {
        let call = self
            .accepted
            .get(call_id)
            .ok_or_else(|| TurnError::UnknownCallId {
                id: call_id.to_string(),
            })?;
        if self.results.contains_key(call_id) {
            return Err(TurnError::DuplicateResult {
                id: call_id.to_string(),
            });
        }
        self.results.insert(
            call_id.to_string(),
            PairedToolResult {
                call_id: call_id.to_string(),
                tool_name: call.name.clone(),
                outcome,
            },
        );
        Ok(())
    }

    fn limit_explanation(&self, kind: LimitKind) -> LimitExplanation {
        let message = format!(
            "tool limit reached ({}): used {} of {} tool rounds and {} of {} total tool calls; \
             stopping tool execution and returning a final answer with the remaining findings",
            match kind {
                LimitKind::ToolRounds => "tool rounds",
                LimitKind::TotalCalls => "total tool calls",
            },
            self.rounds,
            self.limits.max_rounds,
            self.calls_accepted,
            self.limits.max_calls
        );
        LimitExplanation {
            kind,
            max_rounds: self.limits.max_rounds,
            max_calls: self.limits.max_calls,
            rounds_used: self.rounds,
            calls_used: self.calls_accepted,
            message,
        }
    }

    /// Finalize the turn. Fails if any accepted call lacks a result.
    pub fn finish(self) -> Result<TurnReport, TurnError> {
        let missing: Vec<String> = self
            .order
            .iter()
            .filter(|id| !self.results.contains_key(*id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(TurnError::MissingResults { ids: missing });
        }
        let results = self
            .order
            .iter()
            .filter_map(|id| self.results.get(id).cloned())
            .collect();
        Ok(TurnReport {
            rounds_used: self.rounds,
            calls_used: self.calls_accepted,
            results,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(index: usize, id: &str, name: &str) -> AcceptedToolCall {
        AcceptedToolCall {
            index,
            id: id.to_string(),
            name: name.to_string(),
            arguments: json!({"n": index}),
            arguments_json: format!("{{\"n\":{index}}}"),
        }
    }

    #[test]
    fn pairs_every_call_including_denials_in_provider_order() {
        let mut turn = ToolTurn::new(ToolLimits::default());
        let accepted = turn
            .accept_calls(vec![call(0, "a", "read"), call(1, "b", "write")])
            .unwrap();
        assert_eq!(accepted, RoundAcceptance::Accepted { round: 1, calls: 2 });
        // Results arrive out of order; pairing stays associated with call ID.
        turn.record_result(
            "b",
            ToolOutcome::Denied {
                reason: "not allowed".into(),
            },
        )
        .unwrap();
        turn.record_result(
            "a",
            ToolOutcome::Success {
                output: "ok".into(),
            },
        )
        .unwrap();
        let report = turn.finish().unwrap();
        assert_eq!(report.results.len(), 2);
        assert_eq!(report.results[0].call_id, "a");
        assert_eq!(report.results[1].call_id, "b");
        assert!(report.results[1].outcome.is_denied());
    }

    #[test]
    fn missing_or_duplicate_results_are_rejected() {
        let mut turn = ToolTurn::new(ToolLimits::default());
        turn.accept_calls(vec![call(0, "a", "read")]).unwrap();
        assert_eq!(
            turn.finish().unwrap_err(),
            TurnError::MissingResults {
                ids: vec!["a".into()]
            }
        );

        let mut turn = ToolTurn::new(ToolLimits::default());
        turn.accept_calls(vec![call(0, "a", "read")]).unwrap();
        turn.record_result("a", ToolOutcome::Success { output: "1".into() })
            .unwrap();
        assert_eq!(
            turn.record_result("a", ToolOutcome::Success { output: "2".into() })
                .unwrap_err(),
            TurnError::DuplicateResult { id: "a".into() }
        );
        assert!(matches!(
            turn.record_result("zzz", ToolOutcome::Success { output: "x".into() })
                .unwrap_err(),
            TurnError::UnknownCallId { .. }
        ));
    }

    #[test]
    fn enforces_max_rounds_with_visible_explanation() {
        let mut turn = ToolTurn::new(ToolLimits::default());
        for round in 0..MAX_TOOL_ROUNDS {
            turn.accept_calls(vec![call(0, &format!("id{round}"), "read")])
                .unwrap();
            turn.record_result(
                &format!("id{round}"),
                ToolOutcome::Success {
                    output: "ok".into(),
                },
            )
            .unwrap();
        }
        let error = turn
            .accept_calls(vec![call(0, "too-many", "read")])
            .unwrap_err();
        match error {
            TurnError::Limit(limit) => {
                assert_eq!(limit.kind, LimitKind::ToolRounds);
                assert_eq!(limit.max_rounds, 8);
                assert!(limit.message.contains("tool limit reached"));
                assert!(limit.message.contains("8"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn enforces_total_call_limit_even_in_one_round() {
        let limits = ToolLimits {
            max_rounds: 8,
            max_calls: 16,
        };
        let mut turn = ToolTurn::new(limits);
        let calls: Vec<_> = (0..16)
            .map(|i| call(i, &format!("id{i}"), "read"))
            .collect();
        turn.accept_calls(calls).unwrap();
        for i in 0..16 {
            turn.record_result(
                &format!("id{i}"),
                ToolOutcome::Success {
                    output: "ok".into(),
                },
            )
            .unwrap();
        }
        let error = turn
            .accept_calls(vec![call(16, "id16", "read")])
            .unwrap_err();
        match error {
            TurnError::Limit(limit) => {
                assert_eq!(limit.kind, LimitKind::TotalCalls);
                assert_eq!(limit.max_calls, 16);
                assert!(limit.message.contains("total tool calls"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(turn.calls_used(), 16);
    }
}
