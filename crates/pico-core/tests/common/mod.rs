#![allow(dead_code)]

use pico_core::{apply, FailureKind, Origin, SessionId, TurnEvent, TurnId, TurnState};

pub const SESSION: &str = "session-1";
pub const TURN: &str = "turn-1";

pub fn created_event() -> TurnEvent {
    TurnEvent::TurnCreated {
        session_id: SessionId::new(SESSION),
        origin: Origin::Cli,
    }
}

pub fn new_turn() -> TurnState {
    TurnState::new(TurnId::new(TURN))
}

pub fn created() -> TurnState {
    apply(&new_turn(), created_event()).unwrap().state
}

pub fn admitted() -> TurnState {
    apply(&created(), TurnEvent::TurnAdmitted).unwrap().state
}

pub fn intent(call_id: &str) -> TurnEvent {
    intent_with(call_id, 8, true, true)
}

pub fn intent_with(
    call_id: &str,
    args_bytes: usize,
    arguments_complete: bool,
    authorized: bool,
) -> TurnEvent {
    TurnEvent::ToolCallIntent {
        call_id: call_id.to_owned(),
        tool_name: "read_probe".to_owned(),
        args_bytes,
        arguments_complete,
        authorized,
    }
}

pub fn tool_result(call_id: &str) -> TurnEvent {
    TurnEvent::ToolResult {
        call_id: call_id.to_owned(),
    }
}

pub fn stream_failed(kind: FailureKind, detail: &str) -> TurnEvent {
    TurnEvent::StreamFailed {
        kind,
        detail: detail.to_owned(),
    }
}
