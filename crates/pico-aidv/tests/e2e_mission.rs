//! End-to-end test of the AIDV engine: chains contract → graph → journal
//! → evaluation → decision, and replays the §7 acceptance scenarios of the RFC.

use pico_aidv::contract::new_contract;
use pico_aidv::graph::{ready_tickets, topological_order, validate_graph};
use pico_aidv::journal::{append_event, replay, AppendOutcome};
use pico_aidv::model::{
    Actor, CheckResult, Contract, Criterion, Decision, Event, EventKind, Evidence, MissionMode,
    RequiredCheck, Ticket, TicketState,
};
use pico_aidv::verify::{decide, evaluate_mission, NextStep};

const M: &str = "M17";
const SHA_BASE: &str = "base-111";
const SHA_CAND: &str = "cand-111";

fn contract() -> Contract {
    new_contract(
        M,
        "Exporter tous les résultats filtrés en CSV",
        vec![Decision {
            id: "D-01".into(),
            text: "Exporter tous les résultats filtrés, pas la page visible".into(),
        }],
        vec!["Ne pas changer le tri de la liste".into()],
        vec![],
        vec![
            Criterion {
                id: "AC-01".into(),
                text: "droits vérifiés côté serveur".into(),
            },
            Criterion {
                id: "AC-02".into(),
                text: "CSV UTF-8 BOM point-virgule".into(),
            },
            Criterion {
                id: "AC-03".into(),
                text: "parcours de téléchargement complet".into(),
            },
        ],
        vec![
            RequiredCheck {
                id: "tests".into(),
                description: "suite du projet".into(),
                command: Some("cargo test".into()),
            },
            RequiredCheck {
                id: "lint".into(),
                description: "qualité statique".into(),
                command: Some("cargo clippy".into()),
            },
        ],
    )
    .unwrap()
}

fn ticket(id: &str, deps: &[&str], criteria: &[&str]) -> Ticket {
    Ticket {
        id: id.into(),
        mission_id: M.into(),
        title: format!("Travail {id}"),
        external_ref: None,
        depends_on: deps.iter().map(|s| s.to_string()).collect(),
        criteria_ids: criteria.iter().map(|s| s.to_string()).collect(),
        state: TicketState::Planned,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }
}

fn set_state(t: &mut Ticket, state: TicketState) {
    t.state = state;
}

fn ev(seq: u64, kind: EventKind) -> Event {
    Event {
        id: seq,
        mission_id: M.into(),
        sequence: seq,
        actor: Actor::Engine,
        kind,
        operation_id: None,
    }
}

fn evidence(id: &str, check: &str, criteria: &[&str], sha: &str, result: CheckResult) -> Evidence {
    Evidence {
        id: id.into(),
        mission_id: M.into(),
        ticket_id: Some("T01".into()),
        contract_revision: 1,
        sha: sha.into(),
        check_id: check.into(),
        criteria_ids: criteria.iter().map(|s| s.to_string()).collect(),
        result,
        artifact_ref: format!("log://{id}"),
        timestamp: "2026-12-28T15:00:00Z".into(),
    }
}

#[test]
fn mission_complete_bout_en_bout() {
    let c = contract();
    let t1 = ticket("T01", &[], &["AC-01"]);
    let t2 = ticket("T02", &["T01"], &["AC-02"]);
    let t3 = ticket("T03", &["T02"], &["AC-03"]);

    // 1. Itemize gate: valid graph, deterministic order, first ticket ready.
    validate_graph(&[t1.clone(), t2.clone(), t3.clone()], &c).unwrap();
    assert_eq!(
        topological_order(&[t1.clone(), t2.clone(), t3.clone()]).unwrap(),
        vec!["T01", "T02", "T03"]
    );
    assert_eq!(
        ready_tickets(&[t1.clone(), t2.clone(), t3.clone()]),
        vec!["T01"]
    );

    // 2. Journal: unrolls the complete mission.
    let mut events: Vec<Event> = Vec::new();
    let push = |events: &mut Vec<Event>, mut event: Event| {
        event.sequence = pico_aidv::journal::next_sequence(events);
        event.id = event.sequence;
        assert_eq!(
            append_event(events, event).unwrap(),
            AppendOutcome::Appended
        );
    };

    push(
        &mut events,
        ev(
            0,
            EventKind::MissionCreated {
                repo: "hermespromox/picochili".into(),
                owner: "H".into(),
                mode: MissionMode::Aidv,
                base_sha: SHA_BASE.into(),
            },
        ),
    );
    push(
        &mut events,
        ev(
            0,
            EventKind::MissionTransitioned {
                to: pico_aidv::MissionState::Itemize,
            },
        ),
    );
    push(
        &mut events,
        ev(
            0,
            EventKind::ContractRecorded {
                contract: c.clone(),
            },
        ),
    );
    push(
        &mut events,
        ev(0, EventKind::TicketUpserted { ticket: t1.clone() }),
    );
    push(
        &mut events,
        ev(0, EventKind::TicketUpserted { ticket: t2.clone() }),
    );
    push(
        &mut events,
        ev(0, EventKind::TicketUpserted { ticket: t3.clone() }),
    );
    push(
        &mut events,
        ev(
            0,
            EventKind::MissionTransitioned {
                to: pico_aidv::MissionState::Do,
            },
        ),
    );

    // Lifecycle of ticket T01 up to integration.
    let mut cur = t1.clone();
    for st in [
        TicketState::Open,
        TicketState::Ready,
        TicketState::Running,
        TicketState::Checking,
        TicketState::Accepted,
        TicketState::Integrated,
    ] {
        set_state(&mut cur, st);
        push(
            &mut events,
            ev(
                0,
                EventKind::TicketUpserted {
                    ticket: cur.clone(),
                },
            ),
        );
    }

    // 3. Evidence on the current candidate (both required checks pass).
    push(
        &mut events,
        ev(
            0,
            EventKind::EvidenceRecorded {
                evidence: evidence(
                    "e1",
                    "tests",
                    &["AC-01", "AC-02"],
                    SHA_CAND,
                    CheckResult::Passed,
                ),
            },
        ),
    );
    push(
        &mut events,
        ev(
            0,
            EventKind::EvidenceRecorded {
                evidence: evidence(
                    "e2",
                    "lint",
                    &["AC-02", "AC-03"],
                    SHA_CAND,
                    CheckResult::Passed,
                ),
            },
        ),
    );
    push(
        &mut events,
        ev(
            0,
            EventKind::MissionTransitioned {
                to: pico_aidv::MissionState::Verify,
            },
        ),
    );
    push(
        &mut events,
        ev(
            0,
            EventKind::MissionTransitioned {
                to: pico_aidv::MissionState::Verified,
            },
        ),
    );

    // 4. Deterministic replay.
    let rec = replay(&events).unwrap();
    let rec2 = replay(&events).unwrap();
    assert_eq!(
        rec, rec2,
        "replaying the same journal twice yields the same state"
    );
    assert_eq!(rec.state, pico_aidv::MissionState::Verified);
    assert_eq!(rec.contract.as_ref().unwrap().revision, 1);
    assert_eq!(rec.tickets.len(), 3);
    assert_eq!(rec.evidences.len(), 2);
    assert_eq!(rec.last_sequence, events.len() as u64);

    // T01 integrated → T02 becomes ready, T03 still waits.
    assert_eq!(ready_tickets(&rec.tickets), vec!["T02"]);

    // 5. Evaluation: everything is covered and green on the candidate.
    let eval = evaluate_mission(&c, &rec.evidences, SHA_CAND);
    assert_eq!(eval.criteria_covered, vec!["AC-01", "AC-02", "AC-03"]);
    assert!(eval.criteria_uncovered.is_empty());
    assert!(eval.failed_checks.is_empty());
    assert!(eval.missing_checks.is_empty());
    assert_eq!(decide(&eval), NextStep::Verified);

    // 6. §7 acceptance: "The candidate changes after its tests" → evidence
    //    invalidated, the mission can no longer be verified on the new SHA.
    let eval_nouveau = evaluate_mission(&c, &rec.evidences, "cand-999");
    assert_ne!(decide(&eval_nouveau), NextStep::Verified);
    assert_eq!(
        eval_nouveau.criteria_uncovered,
        vec!["AC-01", "AC-02", "AC-03"]
    );
    assert_eq!(eval_nouveau.missing_checks, vec!["lint", "tests"]);

    // 7. A failure on the current candidate → return to Do (not Blocked).
    let mut evs_avec_echec = rec.evidences.clone();
    evs_avec_echec.push(evidence(
        "e3",
        "tests",
        &["AC-01"],
        SHA_CAND,
        CheckResult::Failed {
            expected: "51 lignes".into(),
            observed: "50 lignes".into(),
        },
    ));
    let eval_echec = evaluate_mission(&c, &evs_avec_echec, SHA_CAND);
    assert_eq!(eval_echec.failed_checks, vec!["tests"]);
    assert!(eval_echec.missing_checks.is_empty());
    assert!(matches!(decide(&eval_echec), NextStep::ReturnToDo { .. }));
}

#[test]
fn itemize_refuse_un_critere_oublie() {
    let c = contract();
    // T03 (AC-03) forgotten → the graph is incomplete, the gate blocks.
    let t1 = ticket("T01", &[], &["AC-01"]);
    let t2 = ticket("T02", &["T01"], &["AC-02"]);
    let err = validate_graph(&[t1, t2], &c).unwrap_err();
    assert_eq!(
        err,
        pico_aidv::graph::GraphError::UncoveredCriteria(vec!["AC-03".into()])
    );
}
