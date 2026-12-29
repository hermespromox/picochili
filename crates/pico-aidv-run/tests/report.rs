//! AIDV report tests: construction from a replayed or direct record,
//! default candidate SHA, evaluation/decision, delivery and deterministic
//! text rendering.

use pico_aidv::contract::new_contract;
use pico_aidv::journal::replay;
use pico_aidv::model::{
    Actor, CheckResult, Contract, Criterion, Event, EventKind, Evidence, MissionMode,
    MissionRecord, MissionState, RequiredCheck, Ticket, TicketState,
};
use pico_aidv::verify::NextStep;
use pico_aidv_run::report::{build_report, render_text, DeliveryState, MissionReport};
use pico_aidv_run::{MissionService, ServiceConfig};
use pico_tools::git_ops::GitWriteConfig;
use pico_tools::sandbox::SandboxConfig;
use tempfile::TempDir;

const M: &str = "M42";
const SHA: &str = "candidatsha0000000000000000000000000001";
const BASE: &str = "basesha0000000000000000000000000000001";

/// Reference contract: two criteria, one mandatory check `tests`.
fn contract_standard() -> Contract {
    new_contract(
        M,
        "Objectif de test",
        vec![],
        vec![],
        vec![],
        vec![
            Criterion {
                id: "AC-01".into(),
                text: "criterion 1".into(),
            },
            Criterion {
                id: "AC-02".into(),
                text: "criterion 2".into(),
            },
        ],
        vec![RequiredCheck {
            id: "tests".into(),
            description: "tests check".into(),
            command: None,
        }],
    )
    .expect("valid contract")
}

fn ticket(
    id: &str,
    state: TicketState,
    attempt: u32,
    depends_on: &[&str],
    criteria: &[&str],
) -> Ticket {
    Ticket {
        id: id.into(),
        mission_id: M.into(),
        title: format!("Travail {id}"),
        external_ref: None,
        depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
        criteria_ids: criteria.iter().map(|c| c.to_string()).collect(),
        state,
        attempt,
        worktree: None,
        candidate_sha: None,
    }
}

fn evidence(
    id: &str,
    ticket_id: &str,
    sha: &str,
    check_id: &str,
    criteria: &[&str],
    result: CheckResult,
) -> Evidence {
    Evidence {
        id: id.into(),
        mission_id: M.into(),
        ticket_id: Some(ticket_id.into()),
        contract_revision: 1,
        sha: sha.into(),
        check_id: check_id.into(),
        criteria_ids: criteria.iter().map(|c| c.to_string()).collect(),
        result,
        artifact_ref: format!("log://{id}"),
        timestamp: "unix:1700000000".into(),
    }
}

fn event(sequence: u64, kind: EventKind) -> Event {
    Event {
        id: sequence,
        mission_id: M.into(),
        sequence,
        actor: Actor::Engine,
        kind,
        operation_id: None,
    }
}

/// Realistic record of a `Verified` mission built by replay:
/// two accepted tickets, green evidences at the candidate SHA covering AC-01/AC-02.
fn verified_record() -> MissionRecord {
    let contract = contract_standard();
    let mut events = Vec::new();
    let mut seq = 0u64;
    let mut push = |kind: EventKind| {
        seq += 1;
        events.push(event(seq, kind));
    };

    push(EventKind::MissionCreated {
        repo: "owner/repo".into(),
        owner: "owner".into(),
        mode: MissionMode::Aidv,
        base_sha: BASE.into(),
    });
    push(EventKind::MissionTransitioned {
        to: MissionState::Itemize,
    });
    push(EventKind::ContractRecorded { contract });
    push(EventKind::TicketUpserted {
        ticket: ticket("T01", TicketState::Planned, 0, &[], &["AC-01"]),
    });
    push(EventKind::TicketUpserted {
        ticket: ticket("T02", TicketState::Planned, 0, &["T01"], &["AC-02"]),
    });
    push(EventKind::MissionTransitioned {
        to: MissionState::Do,
    });

    // Legal cycle of each ticket until `Accepted`.
    for (id, criteria, deps) in [
        ("T01", &["AC-01"][..], &[][..]),
        ("T02", &["AC-02"][..], &["T01"][..]),
    ] {
        for state in [
            TicketState::Open,
            TicketState::Ready,
            TicketState::Running,
            TicketState::Checking,
            TicketState::Accepted,
        ] {
            let attempt = if matches!(
                state,
                TicketState::Running | TicketState::Checking | TicketState::Accepted
            ) {
                1
            } else {
                0
            };
            let mut t = ticket(id, state, attempt, deps, criteria);
            if matches!(
                t.state,
                TicketState::Running | TicketState::Checking | TicketState::Accepted
            ) {
                t.candidate_sha = Some(SHA.into());
            }
            push(EventKind::TicketUpserted { ticket: t });
        }
        push(EventKind::EvidenceRecorded {
            evidence: evidence(
                &format!("ev:{M}:{id}:tests:sha"),
                id,
                SHA,
                "tests",
                criteria,
                CheckResult::Passed,
            ),
        });
    }

    push(EventKind::MissionTransitioned {
        to: MissionState::Verify,
    });
    push(EventKind::MissionTransitioned {
        to: MissionState::Verified,
    });

    replay(&events).expect("replay of the verified mission journal")
}

/// Direct record of a mission without contract.
fn record_without_contract() -> MissionRecord {
    MissionRecord {
        id: M.into(),
        repo: "owner/repo".into(),
        owner: "owner".into(),
        mode: MissionMode::Aidv,
        state: MissionState::Do,
        base_sha: BASE.into(),
        candidate_sha: None,
        contract: None,
        tickets: vec![ticket("T01", TicketState::Ready, 1, &[], &["AC-01"])],
        evidences: vec![],
        questions: vec![],
        answers: vec![],
        applied_ops: vec![],
        last_sequence: 6,
    }
}

/// Direct record of a `Do` mission with contract and proemptyd evidences.
fn record_with_evidences(candidate_sha: Option<&str>, evidences: Vec<Evidence>) -> MissionRecord {
    MissionRecord {
        id: M.into(),
        repo: "owner/repo".into(),
        owner: "owner".into(),
        mode: MissionMode::Aidv,
        state: MissionState::Do,
        base_sha: BASE.into(),
        candidate_sha: candidate_sha.map(|s| s.to_string()),
        contract: Some(contract_standard()),
        tickets: vec![ticket(
            "T01",
            TicketState::Ready,
            1,
            &[],
            &["AC-01", "AC-02"],
        )],
        evidences,
        questions: vec![],
        answers: vec![],
        applied_ops: vec![],
        last_sequence: 10,
    }
}

fn assert_no_panic_and_common_lines(report: &MissionReport) -> String {
    let text = render_text(report);
    assert!(
        text.contains(&report.mission_id),
        "mission id missing:\n{text}"
    );
    assert!(text.contains(&report.state), "state absent:\n{text}");
    assert!(text.contains(&report.phase), "phase absente:\n{text}");
    assert!(text.contains(&report.repo), "repository absent:\n{text}");
    assert!(
        text.contains("Contract: revision"),
        "missing revision:\n{text}"
    );
    assert!(text.contains("Delivery:"), "missing delivery:\n{text}");
    assert!(
        text.contains(&format!("Evidences: {}", report.evidence_count)),
        "evidence count missing:\n{text}"
    );
    for t in &report.tickets {
        assert!(text.contains(&t.id), "ticket {} absent:\n{text}", t.id);
        assert!(
            text.contains(&t.state),
            "ticket state {} absent:\n{text}",
            t.id
        );
        assert!(
            text.contains(&format!("attempt {}", t.attempt)),
            "tentative du ticket {} absente:\n{text}",
            t.id
        );
    }
    text
}

#[test]
fn mission_verified_complete_produces_rapport_et_decision_verified() {
    let record = verified_record();
    let report = build_report(&record, None);

    assert_eq!(report.mission_id, M);
    assert_eq!(report.repo, "owner/repo");
    assert_eq!(report.owner, "owner");
    assert_eq!(report.state, "Verified");
    assert_eq!(report.phase, "Verified");
    assert_eq!(report.contract_revision, Some(1));
    assert_eq!(report.base_sha, BASE);
    assert_eq!(report.candidate_sha.as_deref(), Some(SHA));
    assert_eq!(report.evidence_count, 2);
    assert_eq!(report.delivery, DeliveryState::LocalBranchVerified);

    assert_eq!(report.tickets.len(), 2);
    assert_eq!(report.tickets[0].id, "T01");
    assert_eq!(report.tickets[0].state, "Accepted");
    assert_eq!(report.tickets[0].attempt, 1);
    assert_eq!(report.tickets[0].criteria_ids, vec!["AC-01".to_string()]);
    assert!(report.tickets[0].depends_on.is_empty());
    assert_eq!(report.tickets[1].id, "T02");
    assert_eq!(report.tickets[1].state, "Accepted");
    assert_eq!(report.tickets[1].attempt, 1);
    assert_eq!(report.tickets[1].depends_on, vec!["T01".to_string()]);
    assert_eq!(report.tickets[1].criteria_ids, vec!["AC-02".to_string()]);

    let evaluation = report.evaluation.as_ref().expect("evaluation present");
    assert_eq!(evaluation.candidate_sha, SHA);
    assert_eq!(evaluation.contract_revision, 1);
    assert_eq!(
        evaluation.criteria_covered,
        vec!["AC-01".to_string(), "AC-02".to_string()]
    );
    assert!(evaluation.criteria_uncovered.is_empty());
    assert!(evaluation.failed_checks.is_empty());
    assert!(evaluation.missing_checks.is_empty());
    assert!(evaluation.not_run_checks.is_empty());
    assert_eq!(report.decision, Some(NextStep::Verified));

    let text = assert_no_panic_and_common_lines(&report);
    assert!(text.contains(M));
    assert!(text.contains("Verified"));
    assert!(text.contains("T01"));
    assert!(text.contains("T02"));
    assert!(text.contains("Accepted"));
    assert!(text.contains("AC-01"));
    assert!(text.contains("AC-02"));
    assert!(text.contains("Decision: Verified"));
    assert!(text.contains("LocalBranchVerified"));
    assert!(text.contains("Contract: revision 1"));
}

#[test]
fn sha_candidat_different_des_preuves_ne_donne_pas_verified() {
    let record = verified_record();
    let report = build_report(&record, Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"));

    assert_eq!(
        report.candidate_sha.as_deref(),
        Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef")
    );
    let evaluation = report.evaluation.as_ref().expect("evaluation present");
    assert_eq!(
        evaluation.candidate_sha,
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
    );
    assert!(!evaluation.criteria_uncovered.is_empty());
    assert_eq!(
        evaluation.criteria_uncovered,
        vec!["AC-01".to_string(), "AC-02".to_string()]
    );
    assert_ne!(report.decision, Some(NextStep::Verified));
    // All evidences carry the old SHA: check `tests` is missing.
    assert_eq!(evaluation.missing_checks, vec!["tests".to_string()]);
    assert!(matches!(report.decision, Some(NextStep::Blocked { .. })));

    let text = assert_no_panic_and_common_lines(&report);
    assert!(text.contains("deadbeef"));
    assert!(text.contains("Missing checks: tests"));
    assert!(text.contains("Blocked") || text.contains("ReturnToDo"));
    assert!(!text.contains("Decision: Verified"));
}

#[test]
fn sans_contrat_evaluation_decision_et_livreason_absentes() {
    let record = record_without_contract();
    let report = build_report(&record, None);

    assert_eq!(report.state, "Do");
    assert_eq!(report.phase, "Do");
    assert_eq!(report.contract_revision, None);
    assert_eq!(report.candidate_sha, None);
    assert_eq!(report.evaluation, None);
    assert_eq!(report.decision, None);
    assert_eq!(report.delivery, DeliveryState::None);
    assert_eq!(report.evidence_count, 0);
    assert_eq!(report.tickets.len(), 1);
    assert_eq!(report.tickets[0].state, "Ready");
    assert_eq!(report.tickets[0].attempt, 1);

    let text = assert_no_panic_and_common_lines(&report);
    assert!(text.contains("Contract: revision -"));
    assert!(text.contains("Candidate SHA: -"));
    assert!(text.contains("Evaluation: unavailable"));
    assert!(text.contains("Decision: -"));
    assert!(text.contains("Delivery: None"));
    assert!(text.contains("Evidences: 0"));
}

#[test]
fn sha_candidat_par_defaut_priorite_parametre_record_derniere_preuve() {
    // Last evidence used when neither the parameter nor the record proemptys one.
    let preuves = vec![
        evidence(
            "ev1",
            "T01",
            "sha-ancien",
            "tests",
            &["AC-01"],
            CheckResult::Passed,
        ),
        evidence(
            "ev2",
            "T01",
            "sha-dernier",
            "tests",
            &["AC-01", "AC-02"],
            CheckResult::Passed,
        ),
    ];
    let report = build_report(&record_with_evidences(None, preuves.clone()), None);
    assert_eq!(report.candidate_sha.as_deref(), Some("sha-dernier"));
    let evaluation = report.evaluation.as_ref().expect("evaluation present");
    assert_eq!(evaluation.candidate_sha, "sha-dernier");
    // Only the evidence at the current SHA counts: AC-01 and AC-02 are covered.
    assert_eq!(
        evaluation.criteria_covered,
        vec!["AC-01".to_string(), "AC-02".to_string()]
    );
    assert_eq!(report.decision, Some(NextStep::Verified));
    assert!(!render_text(&report).contains("panique"));

    // The record candidate_sha field takes priority over the last evidence.
    let report = build_report(&record_with_evidences(Some("x"), preuves.clone()), None);
    assert_eq!(report.candidate_sha.as_deref(), Some("x"));
    let evaluation = report.evaluation.as_ref().expect("evaluation present");
    assert_eq!(evaluation.candidate_sha, "x");
    assert_ne!(report.decision, Some(NextStep::Verified));

    // The explicit parameter takes priority over the record.
    let report = build_report(&record_with_evidences(Some("x"), preuves), Some("y"));
    assert_eq!(report.candidate_sha.as_deref(), Some("y"));
    let evaluation = report.evaluation.as_ref().expect("evaluation present");
    assert_eq!(evaluation.candidate_sha, "y");

    // No parameter, no record, no evidence: SHA and evaluation absent.
    let report = build_report(&record_with_evidences(None, vec![]), None);
    assert_eq!(report.candidate_sha, None);
    assert_eq!(report.evaluation, None);
    assert_eq!(report.decision, None);
}

#[test]
fn texte_signale_controle_echoue_et_decision_return_to_do() {
    let preuves = vec![evidence(
        "ev-fail",
        "T01",
        SHA,
        "tests",
        &["AC-01"],
        CheckResult::Failed {
            expected: "exit 0".into(),
            observed: "exit 3".into(),
        },
    )];
    let record = record_with_evidences(Some(SHA), preuves);
    let report = build_report(&record, None);

    let evaluation = report.evaluation.as_ref().expect("evaluation present");
    assert_eq!(evaluation.failed_checks, vec!["tests".to_string()]);
    // The Failed evidence covers no criterion: both remain uncovered.
    assert_eq!(
        evaluation.criteria_uncovered,
        vec!["AC-01".to_string(), "AC-02".to_string()]
    );
    assert!(matches!(report.decision, Some(NextStep::ReturnToDo { .. })));
    assert_eq!(report.delivery, DeliveryState::None);

    let text = assert_no_panic_and_common_lines(&report);
    assert!(text.contains("Failed checks: tests"));
    assert!(text.contains("ReturnToDo"));
    assert!(text.contains("Criteria covered: -"));
    assert!(text.contains("Criteria uncovered: AC-01, AC-02"));
    assert!(text.contains("Delivery: None"));
}

#[test]
fn texte_signale_controle_non_execute_et_decision_blocked() {
    let preuves = vec![evidence(
        "ev-notrun",
        "T01",
        SHA,
        "tests",
        &["AC-01"],
        CheckResult::NotRun {
            reason: "sandbox indisponible".into(),
        },
    )];
    let record = record_with_evidences(None, preuves);
    let report = build_report(&record, None);

    let evaluation = report.evaluation.as_ref().expect("evaluation present");
    assert_eq!(evaluation.not_run_checks, vec!["tests".to_string()]);
    assert!(matches!(report.decision, Some(NextStep::Blocked { .. })));
    assert_eq!(report.delivery, DeliveryState::None);

    let text = assert_no_panic_and_common_lines(&report);
    assert!(text.contains("Not-run checks: tests"));
    assert!(text.contains("Blocked"));
    assert!(text.contains("Criteria covered: -"));
}

#[test]
fn service_report_sur_mission_reelle_demarree() {
    let store = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    let wt = TempDir::new().unwrap();
    let config = ServiceConfig {
        repo_root: repo.path().to_path_buf(),
        worktree_root: wt.path().to_path_buf(),
        git: GitWriteConfig::default(),
        sandbox: SandboxConfig {
            timeout_secs: 20,
            max_output_bytes: 4096,
        },
    };
    let svc = MissionService::open(store.path(), config).expect("open service");
    svc.start_mission(
        M,
        "owner/repo",
        "owner",
        BASE,
        &contract_standard(),
        &[ticket(
            "T01",
            TicketState::Planned,
            0,
            &[],
            &["AC-01", "AC-02"],
        )],
    )
    .expect("start_mission");

    let report = svc.report(M, None).expect("report");
    assert_eq!(report.mission_id, M);
    assert_eq!(report.state, "Do");
    assert_eq!(report.phase, "Do");
    assert_eq!(report.contract_revision, Some(1));
    // No evidence → no default SHA → no evaluation.
    assert_eq!(report.candidate_sha, None);
    assert_eq!(report.evaluation, None);
    assert_eq!(report.decision, None);
    assert_eq!(report.delivery, DeliveryState::None);
    assert_eq!(report.evidence_count, 0);
    assert_eq!(report.tickets.len(), 1);
    assert_eq!(report.tickets[0].id, "T01");
    assert_eq!(report.tickets[0].state, "Planned");

    let text = assert_no_panic_and_common_lines(&report);
    assert!(text.contains("Repo: owner/repo"));
    assert!(text.contains("T01: state Planned, attempt 0"));

    // With an explicit SHA but still no evidence: Blocked decision
    // (missing mandatory check), delivery still None.
    let report = svc.report(M, Some("sha-explicite")).expect("report");
    assert_eq!(report.candidate_sha.as_deref(), Some("sha-explicite"));
    let evaluation = report.evaluation.as_ref().expect("evaluation present");
    assert!(evaluation.criteria_uncovered.contains(&"AC-01".to_string()));
    assert_eq!(evaluation.missing_checks, vec!["tests".to_string()]);
    assert!(matches!(report.decision, Some(NextStep::Blocked { .. })));
    assert_eq!(report.delivery, DeliveryState::None);
    assert!(render_text(&report).contains("Blocked"));
}
