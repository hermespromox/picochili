use pico_core::{LimitKind, Origin, SessionId, TerminalReason, TerminalState, TurnId, TurnStatus};

#[test]
fn identifiers_round_trip_through_serde() {
    let turn = TurnId::new("turn-42");
    let session = SessionId::new("sess-7");
    assert_eq!(turn.as_str(), "turn-42");
    assert_eq!(session.to_string(), "sess-7");
    let turn_json = serde_json::to_string(&turn).unwrap();
    assert_eq!(turn_json, "\"turn-42\"");
    assert_eq!(serde_json::from_str::<TurnId>(&turn_json).unwrap(), turn);
    let sess_json = serde_json::to_string(&session).unwrap();
    assert_eq!(
        serde_json::from_str::<SessionId>(&sess_json).unwrap(),
        session
    );
    assert_eq!(TurnId::from("x"), TurnId::new("x"));
    assert_eq!(SessionId::from("y"), SessionId::new("y"));
}

#[test]
fn origins_serialize_with_tagged_kind() {
    let cli = Origin::Cli;
    let owner = Origin::TelegramOwner {
        user_id: 12345,
        chat_id: -100999,
    };
    assert!(cli.is_cli() && !cli.is_telegram_owner());
    assert!(owner.is_telegram_owner() && !owner.is_cli());
    let v = serde_json::to_value(&cli).unwrap();
    assert_eq!(v["kind"], "cli");
    let v2 = serde_json::to_value(&owner).unwrap();
    assert_eq!(v2["kind"], "telegram_owner");
    assert_eq!(v2["user_id"], 12345);
    assert_eq!(v2["chat_id"], -100999);
    assert_eq!(serde_json::from_value::<Origin>(v).unwrap(), cli);
    assert_eq!(serde_json::from_value::<Origin>(v2).unwrap(), owner);
}

#[test]
fn all_terminal_states_serialize_snake_case() {
    let states = [
        (TerminalState::Completed, "completed"),
        (TerminalState::Cancelled, "cancelled"),
        (TerminalState::Failed, "failed"),
        (TerminalState::BudgetExhausted, "budget_exhausted"),
        (TerminalState::Interrupted, "interrupted"),
    ];
    for (state, expected) in states {
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(json, format!("\"{}\"", expected));
        assert_eq!(serde_json::from_str::<TerminalState>(&json).unwrap(), state);
        assert_eq!(state.to_string(), expected);
    }
}

#[test]
fn terminal_reason_always_maps_to_matching_state_and_detail() {
    let cases = [
        (TerminalReason::Completed, TerminalState::Completed),
        (
            TerminalReason::Cancelled {
                detail: "user".into(),
            },
            TerminalState::Cancelled,
        ),
        (
            TerminalReason::Failed {
                detail: "boom".into(),
            },
            TerminalState::Failed,
        ),
        (
            TerminalReason::BudgetExhausted {
                limit: LimitKind::ToolRounds,
            },
            TerminalState::BudgetExhausted,
        ),
        (
            TerminalReason::Interrupted {
                detail: "reboot".into(),
            },
            TerminalState::Interrupted,
        ),
    ];
    for (reason, state) in cases {
        assert_eq!(reason.state(), state);
        assert!(!reason.detail().is_empty());
        let json = serde_json::to_string(&reason).unwrap();
        assert_eq!(
            serde_json::from_str::<TerminalReason>(&json).unwrap(),
            reason
        );
    }
}

#[test]
fn turn_status_round_trips_active_and_terminal() {
    let active = TurnStatus::Active;
    let terminal = TurnStatus::Terminal {
        state: TerminalState::Completed,
    };
    assert!(!active.is_terminal());
    assert!(terminal.is_terminal());
    for status in [active, terminal] {
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(serde_json::from_str::<TurnStatus>(&json).unwrap(), status);
    }
}
