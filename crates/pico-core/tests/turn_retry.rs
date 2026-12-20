mod common;

use common::*;
use pico_core::{
    apply, decide_retry, retry_allowed, Effect, FailureKind, RetryDecision, TerminalReason,
    TerminalState, TransitionError, TurnEvent, MAX_RETRIES,
};

#[test]
fn transient_failures_retry_at_most_twice_then_fail() {
    assert_eq!(MAX_RETRIES, 2);
    let s = admitted();
    let t1 = apply(&s, stream_failed(FailureKind::Transient, "reset")).unwrap();
    assert_eq!(t1.effect, Effect::RetryModel { attempt: 1 });
    assert_eq!(t1.state.retries_used(), 1);
    assert!(!t1.state.is_terminal());

    let t2 = apply(&t1.state, stream_failed(FailureKind::Transient, "reset")).unwrap();
    assert_eq!(t2.effect, Effect::RetryModel { attempt: 2 });
    assert_eq!(t2.state.retries_used(), 2);
    assert!(!t2.state.is_terminal());

    let t3 = apply(&t2.state, stream_failed(FailureKind::Transient, "reset")).unwrap();
    assert!(t3.state.is_terminal());
    assert_eq!(
        t3.state.terminal_reason(),
        Some(&TerminalReason::Failed {
            detail: "reset".into()
        })
    );
    assert_eq!(
        t3.effect,
        Effect::Terminal {
            state: TerminalState::Failed
        }
    );
}

#[test]
fn auth_failures_are_never_retried() {
    let t = apply(&admitted(), stream_failed(FailureKind::Auth, "401")).unwrap();
    assert!(t.state.is_terminal());
    assert_eq!(t.state.terminal_state(), Some(TerminalState::Failed));
    assert_eq!(t.state.retries_used(), 0);
    assert_eq!(
        t.effect,
        Effect::Terminal {
            state: TerminalState::Failed
        }
    );
}

#[test]
fn malformed_failures_are_never_retried() {
    let t = apply(
        &admitted(),
        stream_failed(FailureKind::Malformed, "bad json"),
    )
    .unwrap();
    assert!(t.state.is_terminal());
    assert_eq!(
        t.state.terminal_reason(),
        Some(&TerminalReason::Failed {
            detail: "bad json".into()
        })
    );
    assert_eq!(t.state.retries_used(), 0);
}

#[test]
fn timeout_failures_are_not_retry_eligible() {
    let t = apply(&admitted(), stream_failed(FailureKind::Timeout, "slow")).unwrap();
    assert!(t.state.is_terminal());
    assert_eq!(t.state.retries_used(), 0);
}

#[test]
fn no_retry_after_visible_output() {
    let s = apply(
        &admitted(),
        TurnEvent::ModelTextDelta {
            text: "hello".into(),
        },
    )
    .unwrap()
    .state;
    assert!(s.visible_output());
    let t = apply(&s, stream_failed(FailureKind::Transient, "dropped")).unwrap();
    assert!(t.state.is_terminal());
    assert_eq!(t.state.retries_used(), 0);
    assert_eq!(t.state.terminal_state(), Some(TerminalState::Failed));
}

#[test]
fn no_retry_after_tool_dispatch_even_after_results() {
    let s = apply(&admitted(), intent("call-1")).unwrap().state;
    assert!(s.tool_dispatched());
    let t = apply(&s, stream_failed(FailureKind::Transient, "dropped")).unwrap();
    assert!(t.state.is_terminal());
    assert_eq!(t.state.retries_used(), 0);

    let s2 = apply(&s, tool_result("call-1")).unwrap().state;
    let t2 = apply(&s2, stream_failed(FailureKind::Transient, "dropped")).unwrap();
    assert!(t2.state.is_terminal());
    assert_eq!(t2.state.retries_used(), 0);
}

#[test]
fn retry_policy_helper_matches_state_machine_rules() {
    assert!(retry_allowed(FailureKind::Transient, false, false, 0));
    assert!(retry_allowed(FailureKind::Transient, false, false, 1));
    assert!(!retry_allowed(FailureKind::Transient, false, false, 2));
    assert!(!retry_allowed(FailureKind::Transient, true, false, 0));
    assert!(!retry_allowed(FailureKind::Transient, false, true, 0));
    assert!(!retry_allowed(FailureKind::Auth, false, false, 0));
    assert!(!retry_allowed(FailureKind::Malformed, false, false, 0));
    assert!(!retry_allowed(FailureKind::Timeout, false, false, 0));
    assert_eq!(
        decide_retry(FailureKind::Transient, false, false, 1),
        RetryDecision::Retry { attempt: 2 }
    );
    assert_eq!(
        decide_retry(FailureKind::Transient, false, false, 2),
        RetryDecision::Fail
    );
}

#[test]
fn empty_failure_detail_gets_a_non_empty_fallback_reason() {
    let t = apply(&admitted(), stream_failed(FailureKind::Malformed, "")).unwrap();
    let reason = t.state.terminal_reason().unwrap();
    assert!(reason.detail().contains("malformed"));
    assert!(!reason.detail().is_empty());
}

#[test]
fn retry_state_remains_admitted_and_can_complete() {
    let s = apply(&admitted(), stream_failed(FailureKind::Transient, "x"))
        .unwrap()
        .state;
    let t = apply(&s, TurnEvent::StreamCompleted).unwrap();
    assert_eq!(t.state.terminal_state(), Some(TerminalState::Completed));
}

#[test]
fn retry_events_and_failure_kinds_round_trip() {
    let ev = stream_failed(FailureKind::Transient, "x");
    let json = serde_json::to_string(&ev).unwrap();
    assert_eq!(serde_json::from_str::<TurnEvent>(&json).unwrap(), ev);
    let t = apply(&admitted(), ev).unwrap();
    assert_eq!(t.state.retries_used(), 1);
    let bad = apply(
        &apply(&admitted(), TurnEvent::StreamCompleted)
            .unwrap()
            .state,
        TurnEvent::StreamFailed {
            kind: FailureKind::Transient,
            detail: "x".into(),
        },
    )
    .unwrap_err();
    assert!(matches!(bad, TransitionError::TerminalAlreadyReached(_)));
}
