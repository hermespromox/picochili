use pico_core::{LimitKind, Limits, TurnBudget, KIB, MIB};
use std::time::Duration;

#[test]
fn default_limits_match_spec_exactly() {
    let l = Limits::default();
    assert_eq!(l.active_turns, 1);
    assert_eq!(l.queue_depth, 16);
    assert_eq!(l.tool_rounds, 8);
    assert_eq!(l.max_calls, 16);
    assert_eq!(l.user_input, 16 * KIB);
    assert_eq!(l.tool_args, 16 * KIB);
    assert_eq!(l.tool_output_exposed, 16 * KIB);
    assert_eq!(l.request, 256 * KIB);
    assert_eq!(l.decoded_response, 512 * KIB);
    assert_eq!(l.stream_line, 32 * KIB);
    assert_eq!(l.assembled_event, 64 * KIB);
    assert_eq!(l.skill_body, 32 * KIB);
    assert_eq!(l.catalog_excerpt, 8 * KIB);
    assert_eq!(l.connect, Duration::from_secs(5));
    assert_eq!(l.stream_idle, Duration::from_secs(30));
    assert_eq!(l.turn_timeout, Duration::from_secs(180));
    assert_eq!(l.live_network_ops, 3);
    assert_eq!(l.storage_mib, 64);
    assert_eq!(MIB, 1024 * 1024);
}

#[test]
fn limits_round_trip_through_serde() {
    let l = Limits::default();
    let json = serde_json::to_string(&l).unwrap();
    assert_eq!(serde_json::from_str::<Limits>(&json).unwrap(), l);
}

#[test]
fn byte_checks_allow_exact_limit_and_reject_one_over() {
    let l = Limits::default();
    assert!(l.check_user_input(16 * KIB).is_ok());
    assert_eq!(l.check_user_input(16 * KIB + 1), Err(LimitKind::UserInput));
    assert!(l.check_tool_args(0).is_ok());
    assert_eq!(l.check_tool_args(16 * KIB + 1), Err(LimitKind::ToolArgs));
    assert!(l.check_tool_output(16 * KIB).is_ok());
    assert_eq!(
        l.check_tool_output(16 * KIB + 1),
        Err(LimitKind::ToolOutputExposed)
    );
}

#[test]
fn byte_limit_and_duration_limit_maps_are_consistent() {
    let l = Limits::default();
    assert_eq!(l.byte_limit(LimitKind::Request), Some(256 * KIB));
    assert_eq!(l.byte_limit(LimitKind::DecodedResponse), Some(512 * KIB));
    assert_eq!(l.byte_limit(LimitKind::StreamLine), Some(32 * KIB));
    assert_eq!(l.byte_limit(LimitKind::AssembledEvent), Some(64 * KIB));
    assert_eq!(l.byte_limit(LimitKind::SkillBody), Some(32 * KIB));
    assert_eq!(l.byte_limit(LimitKind::CatalogExcerpt), Some(8 * KIB));
    assert_eq!(l.byte_limit(LimitKind::ToolRounds), None);
    assert_eq!(
        l.duration_limit(LimitKind::Connect),
        Some(Duration::from_secs(5))
    );
    assert_eq!(
        l.duration_limit(LimitKind::StreamIdle),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        l.duration_limit(LimitKind::TurnTimeout),
        Some(Duration::from_secs(180))
    );
    assert_eq!(l.duration_limit(LimitKind::Request), None);
    assert_eq!(
        l.check_bytes(LimitKind::Request, 256 * KIB + 1),
        Err(LimitKind::Request)
    );
    assert_eq!(
        l.check_bytes(LimitKind::ToolRounds, 0),
        Err(LimitKind::ToolRounds)
    );
}

#[test]
fn turn_budget_initializes_from_limits() {
    let l = Limits::default();
    let b = TurnBudget::from_limits(&l);
    assert_eq!(b.rounds_left, 8);
    assert_eq!(b.calls_left, 16);
    assert_eq!(b.live_network_ops_left, 3);
}

#[test]
fn consume_rounds_and_calls_stops_exactly_at_zero() {
    let l = Limits::default();
    let mut b = TurnBudget::from_limits(&l);
    for i in 0..8 {
        assert!(b.try_consume_round().is_ok(), "round {}", i);
    }
    assert_eq!(b.rounds_left, 0);
    assert_eq!(b.try_consume_round(), Err(LimitKind::ToolRounds));
    assert_eq!(b.rounds_left, 0, "no underflow after exhaustion");

    for i in 0..16 {
        assert!(b.try_consume_call().is_ok(), "call {}", i);
    }
    assert_eq!(b.calls_left, 0);
    assert_eq!(b.try_consume_call(), Err(LimitKind::ToolCalls));
    assert_eq!(b.calls_left, 0);
}

#[test]
fn live_network_ops_are_capped_at_three() {
    let mut b = TurnBudget::from_limits(&Limits::default());
    assert!(b.try_consume_live_network_op().is_ok());
    assert!(b.try_consume_live_network_op().is_ok());
    assert!(b.try_consume_live_network_op().is_ok());
    assert_eq!(b.live_network_ops_left, 0);
    assert_eq!(
        b.try_consume_live_network_op(),
        Err(LimitKind::LiveNetworkOps)
    );
    assert_eq!(b.live_network_ops_left, 0);
}

#[test]
fn atomic_tool_dispatch_consumes_only_on_success() {
    let mut b = TurnBudget {
        rounds_left: 0,
        calls_left: 5,
        live_network_ops_left: 0,
    };
    assert_eq!(
        b.try_consume_tool_dispatch(true),
        Err(LimitKind::ToolRounds)
    );
    assert_eq!(
        b.calls_left, 5,
        "failed round check must not consume a call"
    );
    assert!(b.try_consume_tool_dispatch(false).is_ok());
    assert_eq!(b.calls_left, 4);
    assert_eq!(b.rounds_left, 0);

    let mut b2 = TurnBudget {
        rounds_left: 2,
        calls_left: 0,
        live_network_ops_left: 0,
    };
    assert_eq!(
        b2.try_consume_tool_dispatch(true),
        Err(LimitKind::ToolCalls)
    );
    assert_eq!(
        b2.rounds_left, 2,
        "failed call check must not consume a round"
    );
}

#[test]
fn new_round_flag_controls_round_consumption() {
    let mut b = TurnBudget::from_limits(&Limits::default());
    b.try_consume_tool_dispatch(true).unwrap();
    b.try_consume_tool_dispatch(false).unwrap();
    assert_eq!(b.rounds_left, 7);
    assert_eq!(b.calls_left, 14);
}
