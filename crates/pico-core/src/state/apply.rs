//! Pure event application for [`crate::state::TurnState`].

use super::{Effect, Phase, Transition, TransitionError, TurnEvent, TurnState};
use crate::limits::LimitKind;
use crate::retry::{decide_retry, RetryDecision};
use crate::types::{TerminalReason, TerminalState};

/// Apply one event to a turn state. Pure: the input state is never mutated.
pub fn apply(state: &TurnState, event: TurnEvent) -> Result<Transition, TransitionError> {
    let mut next = state.clone();
    if let Some(reason) = &next.terminal {
        return Err(TransitionError::TerminalAlreadyReached(reason.state()));
    }

    match event {
        TurnEvent::TurnCreated { session_id, origin } => {
            if next.phase != Phase::New {
                return Err(TransitionError::InvalidPhase {
                    phase: next.phase,
                    event: "turn_created",
                });
            }
            if session_id.as_str().is_empty() || next.turn_id.as_str().is_empty() {
                return Err(TransitionError::InvalidIdentity);
            }
            next.session_id = Some(session_id);
            next.origin = Some(origin);
            next.phase = Phase::Created;
            Ok(Transition {
                state: next,
                effect: Effect::None,
            })
        }
        TurnEvent::TurnAdmitted => {
            if next.phase != Phase::Created {
                return Err(TransitionError::InvalidPhase {
                    phase: next.phase,
                    event: "turn_admitted",
                });
            }
            next.phase = Phase::Admitted;
            Ok(Transition {
                state: next,
                effect: Effect::None,
            })
        }
        TurnEvent::ModelTextDelta { text } => {
            next.require_admitted("model_text_delta")?;
            if !text.is_empty() {
                next.visible_output = true;
            }
            Ok(Transition {
                state: next,
                effect: Effect::None,
            })
        }
        TurnEvent::ToolCallIntent {
            call_id,
            tool_name,
            args_bytes,
            arguments_complete,
            authorized,
        } => {
            next.require_admitted("tool_call_intent")?;
            if call_id.is_empty() || tool_name.is_empty() {
                return Err(TransitionError::InvalidToolCall(call_id));
            }
            if !arguments_complete {
                return Err(TransitionError::IncompleteToolCall(call_id));
            }
            if !authorized {
                return Err(TransitionError::UnauthorizedToolCall(call_id));
            }
            if next.accepted_calls.iter().any(|c| c == &call_id) {
                return Err(TransitionError::DuplicateToolCall(call_id));
            }
            if args_bytes > next.limits.tool_args {
                return Ok(next.finish(
                    TerminalReason::BudgetExhausted {
                        limit: LimitKind::ToolArgs,
                    },
                    Effect::Terminal {
                        state: TerminalState::BudgetExhausted,
                    },
                ));
            }
            let new_round = !next.round_open;
            if let Err(limit) = next.budget.try_consume_tool_dispatch(new_round) {
                return Ok(next.finish(
                    TerminalReason::BudgetExhausted { limit },
                    Effect::Terminal {
                        state: TerminalState::BudgetExhausted,
                    },
                ));
            }
            next.round_open = true;
            next.tool_dispatched = true;
            next.accepted_calls.push(call_id.clone());
            next.pending_calls.push(call_id.clone());
            Ok(Transition {
                state: next,
                effect: Effect::DispatchTool { call_id },
            })
        }
        TurnEvent::ToolResult { call_id } => {
            next.require_admitted("tool_result")?;
            match next.pending_calls.iter().position(|c| c == &call_id) {
                Some(pos) => {
                    next.pending_calls.remove(pos);
                }
                None => {
                    return if next.accepted_calls.iter().any(|c| c == &call_id) {
                        Err(TransitionError::DuplicateToolResult(call_id))
                    } else {
                        Err(TransitionError::UnknownToolCall(call_id))
                    };
                }
            }
            let effect = if next.pending_calls.is_empty() {
                next.round_open = false;
                Effect::ContinueModel
            } else {
                Effect::None
            };
            Ok(Transition {
                state: next,
                effect,
            })
        }
        TurnEvent::StreamFailed { kind, detail } => {
            next.require_admitted("stream_failed")?;
            match decide_retry(
                kind,
                next.visible_output,
                next.tool_dispatched,
                next.retries_used,
            ) {
                RetryDecision::Retry { attempt } => {
                    next.retries_used = attempt;
                    Ok(Transition {
                        state: next,
                        effect: Effect::RetryModel { attempt },
                    })
                }
                RetryDecision::Fail => {
                    let detail = if detail.is_empty() {
                        format!("stream failed: {}", kind.as_str())
                    } else {
                        detail
                    };
                    Ok(next.finish(
                        TerminalReason::Failed { detail },
                        Effect::Terminal {
                            state: TerminalState::Failed,
                        },
                    ))
                }
            }
        }
        TurnEvent::StreamCompleted => {
            next.require_admitted("stream_completed")?;
            if !next.pending_calls.is_empty() {
                return Err(TransitionError::IncompleteToolCalls {
                    pending: next.pending_calls.len(),
                });
            }
            Ok(next.finish(
                TerminalReason::Completed,
                Effect::Terminal {
                    state: TerminalState::Completed,
                },
            ))
        }
        TurnEvent::TurnCancelled { reason } => {
            let detail = reason
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| "cancelled".to_owned());
            Ok(next.finish(TerminalReason::Cancelled { detail }, Effect::CancelInFlight))
        }
        TurnEvent::LimitHit { limit } => Ok(next.finish(
            TerminalReason::BudgetExhausted { limit },
            Effect::Terminal {
                state: TerminalState::BudgetExhausted,
            },
        )),
        TurnEvent::TurnInterrupted { reason } => {
            let detail = if reason.trim().is_empty() {
                "interrupted".to_owned()
            } else {
                reason
            };
            Ok(next.finish(
                TerminalReason::Interrupted { detail },
                Effect::Terminal {
                    state: TerminalState::Interrupted,
                },
            ))
        }
    }
}
