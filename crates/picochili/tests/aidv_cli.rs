//! Tests de parsing clap et tests fonctionnels de la CLI `picochili aidv`
//! (lecture seule : list / show / tickets / verify / report).

use std::path::{Path, PathBuf};

use clap::Parser;
use pico_aidv::contract::new_contract;
use pico_aidv::journal::AppendOutcome;
use pico_aidv::model::{
    Actor, CheckResult, Criterion, Decision, Event, EventKind, Evidence, MissionMode, MissionState,
    RequiredCheck, Ticket, TicketState,
};
use pico_store::missions::MissionStore;
use picochili::aidv_cli::execute_aidv;
use picochili::cli::AidvCommand;
use picochili::{Cli, Command};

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

/// Construit une mission complète (Ask -> Itemize -> Do -> Verify -> Verified)
/// avec contrat v1, un ticket et une preuve Passed couvrant AC-01 sur abc123.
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
        event(
            6,
            EventKind::EvidenceRecorded {
                evidence,
            },
        ),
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
fn clap_parses_aidv_subcommands_and_store_flag() {
    let cli = Cli::try_parse_from(["picochili", "aidv", "list", "--store", "/tmp/x"])
        .expect("list --store");
    match cli.command {
        Command::Aidv { store, command } => {
            assert_eq!(store, Some(PathBuf::from("/tmp/x")));
            assert!(matches!(command, AidvCommand::List));
        }
        other => panic!("commande inattendue: {other:?}"),
    }

    let cli = Cli::try_parse_from(["picochili", "aidv", "--store", "/tmp/y", "list"])
        .expect("--store avant la sous-commande");
    match cli.command {
        Command::Aidv { store, command } => {
            assert_eq!(store, Some(PathBuf::from("/tmp/y")));
            assert!(matches!(command, AidvCommand::List));
        }
        other => panic!("commande inattendue: {other:?}"),
    }

    let cli = Cli::try_parse_from(["picochili", "aidv", "show", "M1"]).expect("show M1");
    match cli.command {
        Command::Aidv {
            store,
            command: AidvCommand::Show { mission_id },
        } => {
            assert!(store.is_none());
            assert_eq!(mission_id, "M1");
        }
        other => panic!("commande inattendue: {other:?}"),
    }

    let cli = Cli::try_parse_from(["picochili", "aidv", "tickets", "M1"]).expect("tickets M1");
    match cli.command {
        Command::Aidv {
            command: AidvCommand::Tickets { mission_id },
            ..
        } => assert_eq!(mission_id, "M1"),
        other => panic!("commande inattendue: {other:?}"),
    }

    let cli = Cli::try_parse_from(["picochili", "aidv", "verify", "M1", "deadbeef"])
        .expect("verify M1 deadbeef");
    match cli.command {
        Command::Aidv {
            command: AidvCommand::Verify { mission_id, sha },
            ..
        } => {
            assert_eq!(mission_id, "M1");
            assert_eq!(sha, "deadbeef");
        }
        other => panic!("commande inattendue: {other:?}"),
    }

    // report M17 → mission_id M17, sha absent par défaut.
    let cli = Cli::try_parse_from(["picochili", "aidv", "report", "M17"]).expect("report M17");
    match cli.command {
        Command::Aidv {
            store,
            command: AidvCommand::Report { mission_id, sha },
        } => {
            assert!(store.is_none());
            assert_eq!(mission_id, "M17");
            assert_eq!(sha, None);
        }
        other => panic!("commande inattendue: {other:?}"),
    }

    // report M17 --sha abc → sha optionnel fixé.
    let cli = Cli::try_parse_from(["picochili", "aidv", "report", "M17", "--sha", "abc"])
        .expect("report M17 --sha abc");
    match cli.command {
        Command::Aidv {
            command: AidvCommand::Report { mission_id, sha },
            ..
        } => {
            assert_eq!(mission_id, "M17");
            assert_eq!(sha.as_deref(), Some("abc"));
        }
        other => panic!("commande inattendue: {other:?}"),
    }

    assert!(Cli::try_parse_from(["picochili", "aidv", "inconnue"]).is_err());
    assert!(Cli::try_parse_from(["picochili", "aidv", "verify", "M1"]).is_err());
}

#[test]
fn list_returns_mission_id_and_exit_zero() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(&AidvCommand::List, Some(tmp.path()));
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
    assert!(
        outcome.stdout.lines().any(|line| line == MISSION_ID),
        "sortie: {}",
        outcome.stdout
    );
}

#[test]
fn show_displays_state_phase_contract_and_counts() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(
        &AidvCommand::Show {
            mission_id: MISSION_ID.to_string(),
        },
        Some(tmp.path()),
    );
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
    assert!(outcome.stdout.contains(MISSION_ID), "{}", outcome.stdout);
    assert!(outcome.stdout.contains("Verified"), "{}", outcome.stdout);
    assert!(
        outcome.stdout.contains("révision contrat: 1"),
        "{}",
        outcome.stdout
    );
    assert!(outcome.stdout.contains("tickets: 1"), "{}", outcome.stdout);
    assert!(outcome.stdout.contains("preuves: 1"), "{}", outcome.stdout);
    assert!(outcome.stdout.contains("phase:"), "{}", outcome.stdout);
}

#[test]
fn tickets_displays_ticket_id_state_dependencies_and_attempt() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(
        &AidvCommand::Tickets {
            mission_id: MISSION_ID.to_string(),
        },
        Some(tmp.path()),
    );
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains(TICKET_ID),
        "sortie: {}",
        outcome.stdout
    );
    assert!(outcome.stdout.contains("Planned"), "{}", outcome.stdout);
    assert!(outcome.stdout.contains("AC-01"), "{}", outcome.stdout);
    assert!(outcome.stdout.contains("tentative: 1"), "{}", outcome.stdout);
    assert!(outcome.stdout.contains("dépendances:"), "{}", outcome.stdout);
}

#[test]
fn verify_returns_zero_and_verified_for_matching_sha() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(
        &AidvCommand::Verify {
            mission_id: MISSION_ID.to_string(),
            sha: CANDIDATE_SHA.to_string(),
        },
        Some(tmp.path()),
    );
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains("decision: Verified"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("criteria_covered: AC-01"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("criteria_uncovered: aucun"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("failed_checks: aucun"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("missing_checks: aucun"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("not_run_checks: aucun"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn verify_returns_nonzero_and_not_verified_for_other_sha() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(
        &AidvCommand::Verify {
            mission_id: MISSION_ID.to_string(),
            sha: "othersha".to_string(),
        },
        Some(tmp.path()),
    );
    assert_ne!(outcome.exit_code, 0);
    assert!(!outcome.stdout.contains("Verified"), "{}", outcome.stdout);
    assert!(
        outcome.stdout.contains("decision: Blocked"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("missing_checks: check-1"),
        "{}",
        outcome.stdout
    );
    assert!(
        outcome.stdout.contains("criteria_uncovered: AC-01"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn verify_is_read_only_and_leaves_journal_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());
    let journal = tmp
        .path()
        .join("missions")
        .join(format!("{MISSION_ID}.jsonl"));
    let before = std::fs::read(&journal).expect("journal présent");

    let outcome = execute_aidv(
        &AidvCommand::Verify {
            mission_id: MISSION_ID.to_string(),
            sha: "othersha".to_string(),
        },
        Some(tmp.path()),
    );
    assert_ne!(outcome.exit_code, 0);

    let after = std::fs::read(&journal).expect("journal toujours présent");
    assert_eq!(before, after, "verify ne doit pas écrire le journal");
    let record = MissionStore::open(tmp.path())
        .unwrap()
        .replay(MISSION_ID)
        .unwrap();
    assert_eq!(record.state, MissionState::Verified);
}

#[test]
fn report_displays_mission_state_tickets_decision_and_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(
        &AidvCommand::Report {
            mission_id: MISSION_ID.to_string(),
            sha: None,
        },
        Some(tmp.path()),
    );
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
    let stdout = &outcome.stdout;
    assert!(stdout.contains("Mission: M1"), "{stdout}");
    assert!(stdout.contains("État: Verified"), "{stdout}");
    assert!(stdout.contains("Tickets (1):"), "{stdout}");
    assert!(stdout.contains("T1"), "{stdout}");
    assert!(stdout.contains("AC-01"), "{stdout}");
    assert!(stdout.contains("Critères couverts: AC-01"), "{stdout}");
    assert!(stdout.contains("Décision: Verified"), "{stdout}");
    assert!(stdout.contains("Livraison: LocalBranchVerified"), "{stdout}");
    assert!(stdout.contains("Preuves: 1"), "{stdout}");
    assert!(stdout.contains("SHA candidat: abc123"), "{stdout}");
}

#[test]
fn report_with_sha_override_evaluates_that_candidate_with_code_zero() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(
        &AidvCommand::Report {
            mission_id: MISSION_ID.to_string(),
            sha: Some("othersha".to_string()),
        },
        Some(tmp.path()),
    );
    // Le rapport est toujours une lecture réussie : code 0.
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
    assert!(outcome.stdout.contains("SHA candidat: othersha"), "{}", outcome.stdout);
    assert!(outcome.stdout.contains("Décision: Blocked"), "{}", outcome.stdout);
    assert!(
        !outcome.stdout.contains("Décision: Verified"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn report_is_read_only_and_leaves_journal_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());
    let journal = tmp
        .path()
        .join("missions")
        .join(format!("{MISSION_ID}.jsonl"));
    let before = std::fs::read(&journal).expect("journal présent");

    let outcome = execute_aidv(
        &AidvCommand::Report {
            mission_id: MISSION_ID.to_string(),
            sha: None,
        },
        Some(tmp.path()),
    );
    assert_eq!(outcome.exit_code, 0);

    let after = std::fs::read(&journal).expect("journal toujours présent");
    assert_eq!(before, after, "report ne doit pas écrire le journal");
}

#[test]
fn report_missing_mission_returns_storage_error_code_six() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(
        &AidvCommand::Report {
            mission_id: "NOPE".to_string(),
            sha: None,
        },
        Some(tmp.path()),
    );
    assert_eq!(outcome.exit_code, 6, "stderr: {}", outcome.stderr);
    assert!(outcome.stdout.is_empty(), "{}", outcome.stdout);
    assert!(
        outcome.stderr.contains("NOPE") && outcome.stderr.contains("introuvable"),
        "{}",
        outcome.stderr
    );
}

#[test]
fn report_invalid_mission_id_returns_usage_code_two() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let outcome = execute_aidv(
        &AidvCommand::Report {
            mission_id: "../evasion".to_string(),
            sha: None,
        },
        Some(tmp.path()),
    );
    assert_eq!(outcome.exit_code, 2, "stderr: {}", outcome.stderr);
    assert!(outcome.stdout.is_empty(), "{}", outcome.stdout);
    assert!(outcome.stderr.contains("invalide"), "{}", outcome.stderr);
}

#[test]
fn missing_or_empty_store_lists_no_missions_with_code_zero() {
    let tmp = tempfile::tempdir().unwrap();

    // Store absent : aucune mission, code 0, et aucun répertoire créé.
    let missing = tmp.path().join("absent");
    let outcome = execute_aidv(&AidvCommand::List, Some(&missing));
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stderr.is_empty(), "{}", outcome.stderr);
    assert!(outcome.stdout.contains("aucune mission"), "{}", outcome.stdout);
    assert!(!missing.exists(), "list ne doit rien créer sur disque");

    // Store ouvert mais vide.
    let empty = tmp.path().join("aidv");
    MissionStore::open(&empty).unwrap();
    let outcome = execute_aidv(&AidvCommand::List, Some(&empty));
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.stdout.contains("aucune mission"), "{}", outcome.stdout);
}

#[test]
fn unknown_mission_returns_error_without_panic() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());

    let commands = [
        AidvCommand::Show {
            mission_id: "NOPE".to_string(),
        },
        AidvCommand::Tickets {
            mission_id: "NOPE".to_string(),
        },
        AidvCommand::Verify {
            mission_id: "NOPE".to_string(),
            sha: CANDIDATE_SHA.to_string(),
        },
    ];
    for command in commands {
        let outcome = execute_aidv(&command, Some(tmp.path()));
        assert_ne!(outcome.exit_code, 0, "{command:?}");
        assert!(outcome.stdout.is_empty(), "{command:?}");
        assert!(
            outcome.stderr.contains("NOPE") && outcome.stderr.contains("introuvable"),
            "{command:?}: {}",
            outcome.stderr
        );
    }
}

#[test]
fn verify_without_contract_reports_error_on_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let store = MissionStore::open(tmp.path()).unwrap();
    store
        .append(event(
            1,
            EventKind::MissionCreated {
                repo: "repo".to_string(),
                owner: "alice".to_string(),
                mode: MissionMode::Aidv,
                base_sha: "base000".to_string(),
            },
        ))
        .unwrap();

    let outcome = execute_aidv(
        &AidvCommand::Verify {
            mission_id: MISSION_ID.to_string(),
            sha: CANDIDATE_SHA.to_string(),
        },
        Some(tmp.path()),
    );
    assert_ne!(outcome.exit_code, 0);
    assert!(outcome.stdout.is_empty(), "{}", outcome.stdout);
    assert!(outcome.stderr.contains("contrat"), "{}", outcome.stderr);
}

#[test]
fn dispatcher_wires_aidv_and_returns_nonzero_when_not_verified() {
    let tmp = tempfile::tempdir().unwrap();
    build_fixture_store(tmp.path());
    let store = tmp.path().display().to_string();

    let ok = picochili::run_with_args(vec![
        "picochili".to_string(),
        "aidv".to_string(),
        "verify".to_string(),
        MISSION_ID.to_string(),
        CANDIDATE_SHA.to_string(),
        "--store".to_string(),
        store.clone(),
    ]);
    assert_eq!(ok, 0);

    let refused = picochili::run_with_args(vec![
        "picochili".to_string(),
        "aidv".to_string(),
        "verify".to_string(),
        MISSION_ID.to_string(),
        "othersha".to_string(),
        "--store".to_string(),
        store,
    ]);
    assert_ne!(refused, 0);
}