mod common;

use common::*;
use pico_core::{apply, Transition, TurnEvent, TurnState};

#[test]
fn state_and_events_round_trip_through_serde() {
    let admitted = admitted();
    let json = serde_json::to_string(&admitted).unwrap();
    let back: TurnState = serde_json::from_str(&json).unwrap();
    assert_eq!(back, admitted);

    let done = apply(&back, TurnEvent::StreamCompleted).unwrap();
    let ev_json = serde_json::to_string(&TurnEvent::StreamCompleted).unwrap();
    assert_eq!(
        serde_json::from_str::<TurnEvent>(&ev_json).unwrap(),
        TurnEvent::StreamCompleted
    );
    let tr_json = serde_json::to_string(&done).unwrap();
    let back2: Transition = serde_json::from_str(&tr_json).unwrap();
    assert_eq!(back2, done);
    assert_eq!(
        back2.state.terminal_state(),
        Some(pico_core::TerminalState::Completed)
    );
}
