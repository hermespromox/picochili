mod common;

use common::*;
use pico_core::{
    apply, Effect, LimitKind, Limits, TerminalReason, TerminalState, TransitionError, TurnEvent,
    TurnState,
};

#[test]
fn tool_call_intent_dispatches_and_consumes_budget() {
    let s = admitted();
    let t = apply(&s, intent("call-1")).unwrap();
    assert_eq!(
        t.effect,
        Effect::DispatchTool {
            call_id: "call-1".into()
        }
    );
    assert_eq!(t.state.pending_calls(), &["call-1".to_owned()]);
    assert_eq!(t.state.accepted_calls(), &["call-1".to_owned()]);
    assert!(t.state.tool_dispatched());
    assert!(t.state.round_open());
    assert_eq!(t.state.budget().calls_left, 15);
    assert_eq!(t.state.budget().rounds_left, 7);
    assert!(s.pending_calls().is_empty(), "pure transition");
}

#[test]
fn multiple_calls_in_one_round_consume_one_round() {
    let s = apply(&admitted(), intent("call-1")).unwrap().state;
    let t = apply(&s, intent("call-2")).unwrap();
    assert_eq!(t.state.budget().calls_left, 14);
    assert_eq!(t.state.budget().rounds_left, 7);
    assert_eq!(t.state.pending_calls().len(), 2);
    let t2 = apply(&t.state, tool_result("call-1")).unwrap();
    assert_eq!(t2.effect, Effect::None, "call-2 still pending");
    assert!(t2.state.round_open());
    let t3 = apply(&t2.state, tool_result("call-2")).unwrap();
    assert_eq!(t3.effect, Effect::ContinueModel);
    assert!(!t3.state.round_open());
    assert!(t3.state.pending_calls().is_empty());
}

#[test]
fn duplicate_call_ids_are_rejected_even_after_result() {
    let s = apply(&admitted(), intent("call-1")).unwrap().state;
    let err = apply(&s, intent("call-1")).unwrap_err();
    assert_eq!(err, TransitionError::DuplicateToolCall("call-1".into()));
    let s2 = apply(&s, tool_result("call-1")).unwrap().state;
    let err2 = apply(&s2, intent("call-1")).unwrap_err();
    assert_eq!(err2, TransitionError::DuplicateToolCall("call-1".into()));
}

#[test]
fn malformed_and_unauthorized_calls_are_rejected_before_dispatch() {
    let s = admitted();
    assert_eq!(
        apply(&s, intent_with("", 1, true, true)).unwrap_err(),
        TransitionError::InvalidToolCall(String::new())
    );
    assert_eq!(
        apply(&s, intent_with("c1", 1, false, true)).unwrap_err(),
        TransitionError::IncompleteToolCall("c1".into())
    );
    assert_eq!(
        apply(&s, intent_with("c2", 1, true, false)).unwrap_err(),
        TransitionError::UnauthorizedToolCall("c2".into())
    );
    let bad_name = TurnEvent::ToolCallIntent {
        call_id: "c3".into(),
        tool_name: String::new(),
        args_bytes: 1,
        arguments_complete: true,
        authorized: true,
    };
    assert_eq!(
        apply(&s, bad_name).unwrap_err(),
        TransitionError::InvalidToolCall("c3".into())
    );
    assert!(s.pending_calls().is_empty());
    assert_eq!(s.budget().calls_left, 16);
}

#[test]
fn oversized_tool_args_terminates_before_dispatch_without_consuming() {
    let s = admitted();
    let over = s.limits().tool_args + 1;
    let t = apply(&s, intent_with("call-big", over, true, true)).unwrap();
    assert_eq!(
        t.state.terminal_reason(),
        Some(&TerminalReason::BudgetExhausted {
            limit: LimitKind::ToolArgs
        })
    );
    assert_eq!(
        t.effect,
        Effect::Terminal {
            state: TerminalState::BudgetExhausted
        }
    );
    assert!(t.state.pending_calls().is_empty());
    assert_eq!(t.state.budget().calls_left, 16);
}

#[test]
fn unknown_and_duplicate_tool_results_are_rejected() {
    let s = admitted();
    assert_eq!(
        apply(&s, tool_result("nope")).unwrap_err(),
        TransitionError::UnknownToolCall("nope".into())
    );
    let s2 = apply(&s, intent("call-1")).unwrap().state;
    let s3 = apply(&s2, tool_result("call-1")).unwrap().state;
    assert_eq!(
        apply(&s3, tool_result("call-1")).unwrap_err(),
        TransitionError::DuplicateToolResult("call-1".into())
    );
}

#[test]
fn stream_completed_requires_every_accepted_call_to_have_a_result() {
    let s = apply(&admitted(), intent("call-1")).unwrap().state;
    assert_eq!(
        apply(&s, TurnEvent::StreamCompleted).unwrap_err(),
        TransitionError::IncompleteToolCalls { pending: 1 }
    );
    let s2 = apply(&s, tool_result("call-1")).unwrap().state;
    let done = apply(&s2, TurnEvent::StreamCompleted).unwrap();
    assert_eq!(done.state.terminal_state(), Some(TerminalState::Completed));
}

#[test]
fn results_are_processed_in_provider_order_and_need_exact_ids() {
    let s = apply(&admitted(), intent("a")).unwrap().state;
    let s = apply(&s, intent("b")).unwrap().state;
    let sb = apply(&s, tool_result("b")).unwrap().state;
    assert_eq!(sb.pending_calls(), &["a".to_owned()]);
    assert_eq!(
        apply(&sb, tool_result("c")).unwrap_err(),
        TransitionError::UnknownToolCall("c".into())
    );
    let sa = apply(&sb, tool_result("a")).unwrap().state;
    assert_eq!(
        apply(&sa, TurnEvent::StreamCompleted)
            .unwrap()
            .state
            .terminal_state(),
        Some(TerminalState::Completed)
    );
}

#[test]
fn tool_round_budget_exhaustion_terminates_with_limit_explanation() {
    let limits = Limits {
        tool_rounds: 1,
        ..Limits::default()
    };
    let s = TurnState::with_limits(pico_core::TurnId::new("t"), limits);
    let s = apply(&s, created_event()).unwrap().state;
    let s = apply(&s, TurnEvent::TurnAdmitted).unwrap().state;
    let s = apply(&s, intent("call-1")).unwrap().state;
    let s = apply(&s, intent("call-2")).unwrap().state;
    let s = apply(&s, tool_result("call-1")).unwrap().state;
    let t = apply(&s, tool_result("call-2")).unwrap().state;

    let t2 = apply(&t, intent("call-3")).unwrap();
    assert_eq!(
        t2.state.terminal_reason(),
        Some(&TerminalReason::BudgetExhausted {
            limit: LimitKind::ToolRounds
        })
    );
    assert_eq!(
        t2.state.terminal_state(),
        Some(TerminalState::BudgetExhausted)
    );
}

#[test]
fn tool_call_budget_exhaustion_terminates_on_max_calls() {
    let limits = Limits {
        max_calls: 2,
        ..Limits::default()
    };
    let s = TurnState::with_limits(pico_core::TurnId::new("t"), limits);
    let s = apply(&s, created_event()).unwrap().state;
    let s = apply(&s, TurnEvent::TurnAdmitted).unwrap().state;
    let s = apply(&s, intent("call-1")).unwrap().state;
    let s = apply(&s, intent("call-2")).unwrap().state;
    let s = apply(&s, tool_result("call-1")).unwrap().state;
    let s = apply(&s, tool_result("call-2")).unwrap().state;
    let t = apply(&s, intent("call-3")).unwrap();
    assert_eq!(
        t.state.terminal_reason(),
        Some(&TerminalReason::BudgetExhausted {
            limit: LimitKind::ToolCalls
        })
    );
    assert!(t.state.pending_calls().is_empty());
    assert_eq!(t.state.budget().calls_left, 0);
}

#[test]
fn new_round_after_results_consumes_another_round() {
    let s = apply(&admitted(), intent("call-1")).unwrap().state;
    let s = apply(&s, tool_result("call-1")).unwrap().state;
    let t = apply(&s, intent("call-2")).unwrap();
    assert_eq!(t.state.budget().rounds_left, 6);
    assert_eq!(t.state.budget().calls_left, 14);
    assert!(t.state.round_open());
}
