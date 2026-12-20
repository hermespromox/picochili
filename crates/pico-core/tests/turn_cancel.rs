mod common;

use common::*;
use pico_core::{apply, Effect, TerminalReason, TerminalState, TransitionError, TurnEvent};

#[test]
fn cancellation_works_from_every_non_terminal_phase_and_records_reason() {
    let t = apply(&new_turn(), TurnEvent::TurnCancelled { reason: None }).unwrap();
    assert_eq!(t.state.terminal_state(), Some(TerminalState::Cancelled));
    assert_eq!(t.effect, Effect::CancelInFlight);
    assert_eq!(
        t.state.terminal_reason(),
        Some(&TerminalReason::Cancelled {
            detail: "cancelled".into()
        })
    );

    let t2 = apply(
        &created(),
        TurnEvent::TurnCancelled {
            reason: Some("user pressed ctrl-c".into()),
        },
    )
    .unwrap();
    assert_eq!(
        t2.state.terminal_reason(),
        Some(&TerminalReason::Cancelled {
            detail: "user pressed ctrl-c".into()
        })
    );

    let t3 = apply(
        &admitted(),
        TurnEvent::TurnCancelled {
            reason: Some("   ".into()),
        },
    )
    .unwrap();
    assert_eq!(
        t3.state.terminal_reason(),
        Some(&TerminalReason::Cancelled {
            detail: "cancelled".into()
        })
    );
}

#[test]
fn cancellation_dominates_and_blocks_new_dispatch() {
    let cancelled = apply(
        &admitted(),
        TurnEvent::TurnCancelled {
            reason: Some("stop".into()),
        },
    )
    .unwrap()
    .state;
    let err = apply(&cancelled, intent("call-after-cancel")).unwrap_err();
    assert_eq!(
        err,
        TransitionError::TerminalAlreadyReached(TerminalState::Cancelled)
    );
    assert!(cancelled.pending_calls().is_empty());
    assert!(!cancelled.tool_dispatched());

    let done = apply(&admitted(), TurnEvent::StreamCompleted)
        .unwrap()
        .state;
    let err = apply(&done, TurnEvent::TurnCancelled { reason: None }).unwrap_err();
    assert_eq!(
        err,
        TransitionError::TerminalAlreadyReached(TerminalState::Completed)
    );
    assert_eq!(done.terminal_state(), Some(TerminalState::Completed));
}
