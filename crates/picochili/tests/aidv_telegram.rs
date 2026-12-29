//! Tests of the Telegram `/aidv` gateway (read-only): the text returned
//! in the channel must reflect the store's missions, tickets and decisions.

use std::path::Path;

use pico_aidv::contract::new_contract;
use pico_aidv::journal::AppendOutcome;
use pico_aidv::model::{
    Actor, CheckResult, Criterion, Decision, Event, EventKind, Evidence, MissionMode, MissionState,
    RequiredCheck, Ticket, TicketState,
};
use pico_store::missions::MissionStore;
use picochili::aidv_telegram::{aidv_text_command, AIDV_USAGE};

const MISSION_ID: &str = "M1";
const TICKET_ID: &str = "T1";
const CANDIDATE_SHA: &str = "abc123";

fn event(sequence: u64, kind: EventKind) -> Event {
    Event {
        id: sequence,
        mission_id: MISSION_ID.to_string(),
        sequence,
        actor: Actor::Engine,
        kind,
        operation_id: None,
    }
}

/// Builds the same complete mission as the `aidv_cli` tests:
/// Ask -> Itemize -> Do -> Verify -> Verified, with v1 contract, one ticket and one
/// Passed evidence covering AC-01 at `abc123`.
fn build_fixture_store(root: &Path) -> MissionStore {
    let contract = new_contract(
        MISSION_ID,
        "Export the filtered results to CSV",
        vec![Decision {
            id: "D1".to_string(),
            text: "UTF-8 CSV with semicolon separator".to_string(),
        }],
        vec![],
        vec![],
        vec![Criterion {
            id: "AC-01".to_string(),
            text: "All filtered rows are exported".to_string(),
        }],
        vec![RequiredCheck {
            id: "check-1".to_string(),
            description: "La suite de tests passe".to_string(),
            command: Some("cargo test".to_string()),
        }],
    )
    .expect("valid contract");

    let ticket = Ticket {
        id: TICKET_ID.to_string(),
        mission_id: MISSION_ID.to_string(),
        title: "Extract the filtered query".to_string(),
        external_ref: None,
        depends_on: vec![],
        criteria_ids: vec!["AC-01".to_string()],
        state: TicketState::Planned,
        attempt: 1,
        worktree: None,
        candidate_sha: None,
    };

    let evidence = Evidence {
        id: "EV-1".to_string(),
        mission_id: MISSION_ID.to_string(),
        ticket_id: Some(TICKET_ID.to_string()),
        contract_revision: 1,
        sha: CANDIDATE_SHA.to_string(),
        check_id: "check-1".to_string(),
        criteria_ids: vec!["AC-01".to_string()],
        result: CheckResult::Passed,
        artifact_ref: "journal://M1/EV-1".to_string(),
        timestamp: "2026-12-28T00:00:00Z".to_string(),
    };

    let events = vec![
        event(
            1,
            EventKind::MissionCreated {
                repo: "smartbenefits".to_string(),
                owner: "alice".to_string(),
                mode: MissionMode::Aidv,
                base_sha: "base000".to_string(),
            },
        ),
        event(
            2,
            EventKind::MissionTransitioned {
                to: MissionState::Itemize,
            },
        ),
        event(3, EventKind::ContractRecorded { contract }),
        event(4, EventKind::TicketUpserted { ticket }),
        event(
            5,
            EventKind::MissionTransitioned {
                to: MissionState::Do,
            },
        ),
        event(6, EventKind::EvidenceRecorded { evidence }),
        event(
            7,
            EventKind::MissionTransitioned {
                to: MissionState::Verify,
            },
        ),
        event(
            8,
            EventKind::MissionTransitioned {
                to: MissionState::Verified,
            },
        ),
    ];

    let store = MissionStore::open(root).expect("opening du store");
    for ev in events {
        assert_eq!(
            store.append(ev).expect("append"),
            AppendOutcome::Appended
        );
    }
    store
}

#[test]
fn list_returns_mission_id() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let text = aidv_text_command("list", tmp.path());
    assert!(
        text.lines().any(|line| line == MISSION_ID),
        "text: {text}"
    );
}

#[test]
fn show_returns_id_state_contract_and_counts() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let text = aidv_text_command("show M1", tmp.path());
    assert!(text.contains("id: M1"), "{text}");
    assert!(text.contains("state: Verified"), "{text}");
    assert!(text.contains("contract revision: 1"), "{text}");
    assert!(text.contains("tickets: 1"), "{text}");
    assert!(text.contains("evidences: 1"), "{text}");
}

#[test]
fn tickets_returns_ticket_id_state_criteria_and_attempt() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let text = aidv_text_command("tickets M1", tmp.path());
    assert!(text.contains("ticket: T1"), "{text}");
    assert!(text.contains("Planned"), "{text}");
    assert!(text.contains("AC-01"), "{text}");
    assert!(text.contains("attempt: 1"), "{text}");
    assert!(text.contains("dependencies:"), "{text}");
    assert!(text.contains("criteria:"), "{text}");
}

#[test]
fn verify_returns_verified_decision_for_matching_sha() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let text = aidv_text_command("verify M1 abc123", tmp.path());
    assert!(text.contains("decision: Verified"), "{text}");
    assert!(text.contains("criteria_covered: AC-01"), "{text}");
    assert!(text.contains("criteria_uncovered: none"), "{text}");
}

#[test]
fn verify_returns_other_decision_for_wrong_sha_and_stays_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());
    let journal = tmp
        .path()
        .join("missions")
        .join(format!("{MISSION_ID}.jsonl"));
    let before = std::fs::read(&journal).expect("journal present");

    let text = aidv_text_command("verify M1 othersha", tmp.path());
    assert!(!text.contains("Verified"), "{text}");
    assert!(text.contains("decision: Blocked"), "{text}");

    let after = std::fs::read(&journal).expect("journal still present");
    assert_eq!(before, after, "verify must not write the journal");
}

#[test]
fn empty_or_unknown_args_return_short_usage() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    for args in [
        "",
        "   ",
        "bogus",
        "show",
        "show M1 extra",
        "tickets",
        "verify M1",
        "verify M1 abc123 extra",
    ] {
        assert_eq!(aidv_text_command(args, tmp.path()), AIDV_USAGE, "args: {args:?}");
    }
}

#[test]
fn missing_mission_error_is_returned_in_text() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let text = aidv_text_command("show NOPE", tmp.path());
    assert!(text.contains("NOPE"), "{text}");
    assert!(text.contains("not found"), "{text}");
}

#[test]
fn missing_store_lists_no_missions_without_creating_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("absent");

    let text = aidv_text_command("list", &missing);
    assert!(text.contains("no mission"), "{text}");
    assert!(!missing.exists(), "the gateway must create nothing on disk");
}