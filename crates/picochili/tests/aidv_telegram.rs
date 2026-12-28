//! Tests de la passerelle Telegram `/aidv` (lecture seule) : le texte renvoyé
//! dans le canal doit refléter les missions, tickets et décisions du store.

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

/// Construit la même mission complète que les tests de `aidv_cli` :
/// Ask -> Itemize -> Do -> Verify -> Verified, avec contrat v1, un ticket et une
/// preuve Passed couvrant AC-01 sur `abc123`.
fn build_fixture_store(root: &Path) -> MissionStore {
    let contract = new_contract(
        MISSION_ID,
        "Exporter les résultats filtrés en CSV",
        vec![Decision {
            id: "D1".to_string(),
            text: "CSV UTF-8 avec séparateur point-virgule".to_string(),
        }],
        vec![],
        vec![],
        vec![Criterion {
            id: "AC-01".to_string(),
            text: "Toutes les lignes filtrées sont exportées".to_string(),
        }],
        vec![RequiredCheck {
            id: "check-1".to_string(),
            description: "La suite de tests passe".to_string(),
            command: Some("cargo test".to_string()),
        }],
    )
    .expect("contrat valide");

    let ticket = Ticket {
        id: TICKET_ID.to_string(),
        mission_id: MISSION_ID.to_string(),
        title: "Extraire la requête filtrée".to_string(),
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

    let store = MissionStore::open(root).expect("ouverture du store");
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
        "texte: {text}"
    );
}

#[test]
fn show_returns_id_state_contract_and_counts() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let text = aidv_text_command("show M1", tmp.path());
    assert!(text.contains("id: M1"), "{text}");
    assert!(text.contains("état: Verified"), "{text}");
    assert!(text.contains("révision contrat: 1"), "{text}");
    assert!(text.contains("tickets: 1"), "{text}");
    assert!(text.contains("preuves: 1"), "{text}");
}

#[test]
fn tickets_returns_ticket_id_state_criteria_and_attempt() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let text = aidv_text_command("tickets M1", tmp.path());
    assert!(text.contains("ticket: T1"), "{text}");
    assert!(text.contains("Planned"), "{text}");
    assert!(text.contains("AC-01"), "{text}");
    assert!(text.contains("tentative: 1"), "{text}");
    assert!(text.contains("dépendances:"), "{text}");
    assert!(text.contains("critères:"), "{text}");
}

#[test]
fn verify_returns_verified_decision_for_matching_sha() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let text = aidv_text_command("verify M1 abc123", tmp.path());
    assert!(text.contains("decision: Verified"), "{text}");
    assert!(text.contains("criteria_covered: AC-01"), "{text}");
    assert!(text.contains("criteria_uncovered: aucun"), "{text}");
}

#[test]
fn verify_returns_other_decision_for_wrong_sha_and_stays_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());
    let journal = tmp
        .path()
        .join("missions")
        .join(format!("{MISSION_ID}.jsonl"));
    let before = std::fs::read(&journal).expect("journal présent");

    let text = aidv_text_command("verify M1 othersha", tmp.path());
    assert!(!text.contains("Verified"), "{text}");
    assert!(text.contains("decision: Blocked"), "{text}");

    let after = std::fs::read(&journal).expect("journal toujours présent");
    assert_eq!(before, after, "verify ne doit pas écrire le journal");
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
    assert!(text.contains("introuvable"), "{text}");
}

#[test]
fn missing_store_lists_no_missions_without_creating_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("absent");

    let text = aidv_text_command("list", &missing);
    assert!(text.contains("aucune mission"), "{text}");
    assert!(!missing.exists(), "la passerelle ne doit rien créer sur disque");
}