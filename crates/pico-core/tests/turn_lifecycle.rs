mod common;

use common::*;
use pico_core::{
    apply, Effect, LimitKind, Origin, Phase, SessionId, TerminalReason, TerminalState,
    TransitionError, TurnEvent, TurnId, TurnState, TurnStatus,
};

#[test]
fn created_admitted_completed_records_identity_and_effects() {
    let s0 = new_turn();
    assert_eq!(s0.phase(), Phase::New);
    assert_eq!(s0.status(), TurnStatus::Active);
    assert!(!s0.is_terminal());

    let t1 = apply(&s0, created_event()).unwrap();
    assert_eq!(t1.effect, Effect::None);
    assert_eq!(t1.state.phase(), Phase::Created);
    assert_eq!(t1.state.session_id(), Some(&SessionId::new(SESSION)));
    assert_eq!(t1.state.origin(), Some(&Origin::Cli));
    assert_eq!(s0.phase(), Phase::New, "input state must stay untouched");

    let t2 = apply(&t1.state, TurnEvent::TurnAdmitted).unwrap();
    assert_eq!(t2.state.phase(), Phase::Admitted);
    assert!(t2.state.session_id().is_some());

    let t3 = apply(
        &t2.state,
        TurnEvent::ModelTextDelta {
            text: "hello".into(),
        },
    )
    .unwrap();
    assert!(t3.state.visible_output());

    let t4 = apply(&t3.state, TurnEvent::StreamCompleted).unwrap();
    assert_eq!(t4.state.terminal_state(), Some(TerminalState::Completed));
    assert_eq!(t4.state.terminal_reason(), Some(&TerminalReason::Completed));
    assert_eq!(
        t4.effect,
        Effect::Terminal {
            state: TerminalState::Completed
        }
    );
    assert_eq!(
        t4.state.status(),
        TurnStatus::Terminal {
            state: TerminalState::Completed
        }
    );
    assert!(t4.state.is_terminal());
}

#[test]
fn out_of_order_lifecycle_events_are_rejected() {
    let e = apply(&new_turn(), TurnEvent::TurnAdmitted).unwrap_err();
    assert!(matches!(
        e,
        TransitionError::InvalidPhase {
            phase: Phase::New,
            ..
        }
    ));

    let e = apply(&new_turn(), TurnEvent::ModelTextDelta { text: "x".into() }).unwrap_err();
    assert!(matches!(
        e,
        TransitionError::InvalidPhase {
            phase: Phase::New,
            ..
        }
    ));

    let e = apply(&created(), created_event()).unwrap_err();
    assert!(matches!(
        e,
        TransitionError::InvalidPhase {
            phase: Phase::Created,
            ..
        }
    ));

    let e = apply(&admitted(), TurnEvent::TurnAdmitted).unwrap_err();
    assert!(matches!(
        e,
        TransitionError::InvalidPhase {
            phase: Phase::Admitted,
            ..
        }
    ));
}

#[test]
fn turn_created_requires_non_empty_identifiers() {
    let ev = TurnEvent::TurnCreated {
        session_id: SessionId::new(""),
        origin: Origin::Cli,
    };
    assert_eq!(
        apply(&new_turn(), ev).unwrap_err(),
        TransitionError::InvalidIdentity
    );

    let empty_turn = TurnState::new(TurnId::new(""));
    assert_eq!(
        apply(&empty_turn, created_event()).unwrap_err(),
        TransitionError::InvalidIdentity
    );
}

#[test]
fn empty_delta_does_not_mark_visible_output() {
    let t = apply(
        &admitted(),
        TurnEvent::ModelTextDelta {
            text: String::new(),
        },
    )
    .unwrap();
    assert!(!t.state.visible_output());
    let t2 = apply(&admitted(), TurnEvent::ModelTextDelta { text: "ok".into() }).unwrap();
    assert!(t2.state.visible_output());
}

#[test]
fn once_terminal_no_further_transition_succeeds() {
    let done = apply(&admitted(), TurnEvent::StreamCompleted)
        .unwrap()
        .state;
    let attempts = vec![
        created_event(),
        TurnEvent::TurnAdmitted,
        TurnEvent::ModelTextDelta {
            text: "late".into(),
        },
        intent("call-1"),
        tool_result("call-1"),
        TurnEvent::StreamFailed {
            kind: pico_core::FailureKind::Transient,
            detail: "x".into(),
        },
        TurnEvent::StreamCompleted,
        TurnEvent::TurnCancelled { reason: None },
        TurnEvent::LimitHit {
            limit: LimitKind::TurnTimeout,
        },
        TurnEvent::TurnInterrupted { reason: "x".into() },
    ];
    for ev in attempts {
        let err = apply(&done, ev).unwrap_err();
        assert_eq!(
            err,
            TransitionError::TerminalAlreadyReached(TerminalState::Completed)
        );
    }
    assert_eq!(done.terminal_reason(), Some(&TerminalReason::Completed));
}

#[test]
fn limit_hit_terminates_as_budget_exhausted_with_limit_recorded() {
    for limit in [
        LimitKind::TurnTimeout,
        LimitKind::StreamIdle,
        LimitKind::AssembledEvent,
    ] {
        let t = apply(&admitted(), TurnEvent::LimitHit { limit }).unwrap();
        assert_eq!(
            t.state.terminal_reason(),
            Some(&TerminalReason::BudgetExhausted { limit })
        );
        assert_eq!(
            t.state.terminal_state(),
            Some(TerminalState::BudgetExhausted)
        );
        assert_eq!(
            t.effect,
            Effect::Terminal {
                state: TerminalState::BudgetExhausted
            }
        );
    }
}

#[test]
fn interruption_terminates_with_reason_and_defaults() {
    let t = apply(
        &admitted(),
        TurnEvent::TurnInterrupted {
            reason: "reboot".into(),
        },
    )
    .unwrap();
    assert_eq!(
        t.state.terminal_reason(),
        Some(&TerminalReason::Interrupted {
            detail: "reboot".into()
        })
    );
    let t2 = apply(
        &created(),
        TurnEvent::TurnInterrupted {
            reason: "  ".into(),
        },
    )
    .unwrap();
    assert_eq!(
        t2.state.terminal_reason(),
        Some(&TerminalReason::Interrupted {
            detail: "interrupted".into()
        })
    );
}

#[test]
fn each_terminal_state_is_reachable_once_and_immutable() {
    let cases: Vec<(TurnState, TurnEvent, TerminalState)> = vec![
        (
            admitted(),
            TurnEvent::StreamCompleted,
            TerminalState::Completed,
        ),
        (
            admitted(),
            TurnEvent::TurnCancelled { reason: None },
            TerminalState::Cancelled,
        ),
        (
            admitted(),
            TurnEvent::StreamFailed {
                kind: pico_core::FailureKind::Auth,
                detail: "401".into(),
            },
            TerminalState::Failed,
        ),
        (
            admitted(),
            TurnEvent::LimitHit {
                limit: LimitKind::TurnTimeout,
            },
            TerminalState::BudgetExhausted,
        ),
        (
            admitted(),
            TurnEvent::TurnInterrupted {
                reason: "crash".into(),
            },
            TerminalState::Interrupted,
        ),
    ];
    for (state, event, expected) in cases {
        let terminal = apply(&state, event).unwrap().state;
        assert_eq!(terminal.terminal_state(), Some(expected));
        assert!(terminal.is_terminal());
        let err = apply(&terminal, TurnEvent::TurnCancelled { reason: None }).unwrap_err();
        assert_eq!(err, TransitionError::TerminalAlreadyReached(expected));
    }
}
