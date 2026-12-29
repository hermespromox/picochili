//! Integration tests for the AIDV event journal.

use pico_aidv::journal::{
    append_event, next_sequence, replay, AppendError, AppendOutcome, ReplayError,
};
use pico_aidv::model::{
    Actor, CheckResult, Contract, Criterion, Decision, Event, EventKind, Evidence, MissionMode,
    MissionState, RequiredCheck, Ticket, TicketState,
};
use pico_aidv::state::TransitionError;

const MISSION: &str = "M1";

fn evt(sequence: u64, kind: EventKind) -> Event {
    Event {
        id: sequence,
        mission_id: MISSION.to_string(),
        sequence,
        actor: Actor::Agent("agent".to_string()),
        kind,
        operation_id: None,
    }
}

fn avec_op(mut event: Event, op: &str) -> Event {
    event.operation_id = Some(op.to_string());
    event
}

fn creation() -> EventKind {
    EventKind::MissionCreated {
        repo: "picohermes".to_string(),
        owner: "nous".to_string(),
        mode: MissionMode::Aidv,
        base_sha: "abc123".to_string(),
    }
}

fn transition(vers: MissionState) -> EventKind {
    EventKind::MissionTransitioned { to: vers }
}

fn contrat(mission_id: &str, revision: u32) -> Contract {
    Contract {
        mission_id: mission_id.to_string(),
        revision,
        goal: format!("objectif rev{revision}"),
        decisions: vec![Decision {
            id: "D1".to_string(),
            text: "décision".to_string(),
        }],
        exclusions: vec!["hors périmètre".to_string()],
        assumptions: vec!["hypothèse".to_string()],
        criteria: vec![Criterion {
            id: "AC-01".to_string(),
            text: "critère".to_string(),
        }],
        required_checks: vec![RequiredCheck {
            id: "check-1".to_string(),
            description: "vérifier".to_string(),
            command: Some("cargo test".to_string()),
        }],
    }
}

fn ticket(id: &str, state: TicketState) -> Ticket {
    Ticket {
        id: id.to_string(),
        mission_id: MISSION.to_string(),
        title: format!("ticket {id}"),
        external_ref: None,
        depends_on: vec![],
        criteria_ids: vec!["AC-01".to_string()],
        state,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }
}

fn preuve(id: &str, revision: u32, ticket_id: Option<&str>) -> Evidence {
    Evidence {
        id: id.to_string(),
        mission_id: MISSION.to_string(),
        ticket_id: ticket_id.map(|s| s.to_string()),
        contract_revision: revision,
        sha: "deadbeef".to_string(),
        check_id: "check-1".to_string(),
        criteria_ids: vec!["AC-01".to_string()],
        result: CheckResult::Passed,
        artifact_ref: "artefact.log".to_string(),
        timestamp: "2026-01-01T00:00:00Z".to_string(),
    }
}

/// Complete nominal journal:
/// Ask → Itemize → contract rev1 → tickets → Do → evidence → Verify → Verified.
fn journal_nominal() -> Vec<Event> {
    let mut ticket_ouvert = ticket("T01", TicketState::Open);
    ticket_ouvert.external_ref = Some("issue#41".to_string());
    vec![
        evt(1, creation()),
        evt(2, transition(MissionState::Itemize)),
        evt(
            3,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 1),
            },
        ),
        evt(
            4,
            EventKind::TicketUpserted {
                ticket: ticket("T01", TicketState::Planned),
            },
        ),
        evt(
            5,
            EventKind::TicketUpserted {
                ticket: ticket_ouvert,
            },
        ),
        evt(6, transition(MissionState::Do)),
        evt(
            7,
            EventKind::EvidenceRecorded {
                evidence: preuve("E1", 1, Some("T01")),
            },
        ),
        evt(8, transition(MissionState::Verify)),
        evt(9, transition(MissionState::Verified)),
    ]
}

#[test]
fn mission_nominale_complete_rejoue_correctement() {
    let events = journal_nominal();
    let rec = replay(&events).expect("the nominal journal must be valid");

    assert_eq!(rec.id, MISSION);
    assert_eq!(rec.repo, "picohermes");
    assert_eq!(rec.owner, "nous");
    assert_eq!(rec.mode, MissionMode::Aidv);
    assert_eq!(rec.base_sha, "abc123");
    assert_eq!(rec.state, MissionState::Verified);
    assert_eq!(rec.candidate_sha, None);
    assert_eq!(rec.contract.as_ref().map(|c| c.revision), Some(1));
    assert_eq!(rec.tickets.len(), 1);
    assert_eq!(rec.tickets[0].id, "T01");
    assert_eq!(rec.tickets[0].state, TicketState::Open);
    assert_eq!(rec.tickets[0].external_ref.as_deref(), Some("issue#41"));
    assert_eq!(rec.evidences.len(), 1);
    assert_eq!(rec.evidences[0].id, "E1");
    assert_eq!(rec.applied_ops, Vec::<String>::new());
    assert_eq!(rec.last_sequence, 9);
}

#[test]
fn rejouer_deux_fois_produit_le_meme_record() {
    let events = journal_nominal();
    let rec1 = replay(&events).expect("first replay");
    let rec2 = replay(&events).expect("second replay");
    assert_eq!(rec1, rec2);

    // Same property after adding an external-effect event.
    let mut events_apres = events.clone();
    let outcome = append_event(
        &mut events_apres,
        avec_op(
            evt(
                10,
                EventKind::ExternalEffectIntended {
                    description: "publier le commentaire".to_string(),
                },
            ),
            "op-10",
        ),
    )
    .expect("valid append");
    assert_eq!(outcome, AppendOutcome::Appended);
    let rec_a = replay(&events_apres).expect("replay after append");
    let rec_b = replay(&events_apres).expect("second replay after append");
    assert_eq!(rec_a, rec_b);
    assert_eq!(rec_a.last_sequence, 10);
    assert_eq!(rec_a.applied_ops, vec!["op-10".to_string()]);
}

#[test]
fn replay_journal_vide_renvoie_empty_journal() {
    assert_eq!(replay(&[]), Err(ReplayError::EmptyJournal));
}

#[test]
fn trou_de_sequence_detecte() {
    let mut events = journal_nominal();
    events[2].sequence = 4; // sequence 3 missing
    assert_eq!(
        replay(&events),
        Err(ReplayError::SequenceOutOfOrder {
            expected: 3,
            found: 4
        })
    );
}

#[test]
fn mission_id_melanges_refuses() {
    let mut events = journal_nominal();
    events[1].mission_id = "M2".to_string();
    assert_eq!(
        replay(&events),
        Err(ReplayError::MissionMismatch {
            expected: "M1".to_string(),
            found: "M2".to_string()
        })
    );
}

#[test]
fn premiere_transition_illegale_refusee() {
    let events = vec![
        evt(1, creation()),
        evt(2, transition(MissionState::Verified)),
    ];
    let err = replay(&events).expect_err("Ask → Verified must be illegal");
    assert_eq!(
        err,
        ReplayError::IllegalTransition(TransitionError::Illegal {
            from: "Ask".to_string(),
            to: "Verified".to_string()
        })
    );
}

#[test]
fn mission_created_en_position_deux_est_refuse() {
    let events = vec![evt(1, creation()), evt(2, creation())];
    let err = replay(&events).expect_err("MissionCreated outside position 1");
    assert!(matches!(err, ReplayError::Protocol(_)));
}

#[test]
fn premier_evenement_non_creation_est_refuse() {
    let events = vec![evt(1, transition(MissionState::Itemize))];
    let err = replay(&events).expect_err("the first event must create the mission");
    assert!(matches!(err, ReplayError::Protocol(_)));
}

#[test]
fn contrat_rev2_en_premier_est_refuse() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 2),
            },
        ),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::ContractRevisionOutOfOrder {
            expected: 1,
            found: 2
        })
    );
}

#[test]
fn contrat_rev1_puis_rev3_est_refuse() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 1),
            },
        ),
        evt(
            3,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 3),
            },
        ),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::ContractRevisionOutOfOrder {
            expected: 2,
            found: 3
        })
    );
}

#[test]
fn contrat_rev1_puis_rev2_est_accepte() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 1),
            },
        ),
        evt(
            3,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 2),
            },
        ),
    ];
    let rec = replay(&events).expect("rev1 then rev2 is valid");
    let contract = rec.contract.expect("contract present");
    assert_eq!(contract.revision, 2);
    assert_eq!(contract.goal, "objectif rev2");
}

#[test]
fn contrat_mauvaise_mission_refuse() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::ContractRecorded {
                contract: contrat("M2", 1),
            },
        ),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::ContractMissionMismatch {
            expected: "M1".to_string(),
            found: "M2".to_string()
        })
    );
}

#[test]
fn preuve_a_mauvaise_revision_refusee() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 1),
            },
        ),
        evt(
            3,
            EventKind::EvidenceRecorded {
                evidence: preuve("E1", 2, None),
            },
        ),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::StaleEvidence {
            revision: 2,
            expected: 1
        })
    );
}

#[test]
fn preuve_sans_contrat_refusee() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::EvidenceRecorded {
                evidence: preuve("E1", 1, None),
            },
        ),
    ];
    let err = replay(&events).expect_err("evidence without contract");
    assert!(matches!(err, ReplayError::Protocol(_)));
}

#[test]
fn preuve_avec_ticket_inexistant_refusee() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 1),
            },
        ),
        evt(
            3,
            EventKind::EvidenceRecorded {
                evidence: preuve("E1", 1, Some("T99")),
            },
        ),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::UnknownTicketForEvidence("T99".to_string()))
    );
}

#[test]
fn preuve_mauvaise_mission_refusee() {
    let mut evidence = preuve("E1", 1, None);
    evidence.mission_id = "M2".to_string();
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::ContractRecorded {
                contract: contrat(MISSION, 1),
            },
        ),
        evt(3, EventKind::EvidenceRecorded { evidence }),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::MissionMismatch {
            expected: "M1".to_string(),
            found: "M2".to_string()
        })
    );
}

#[test]
fn ticket_planned_vers_open_accepte() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::TicketUpserted {
                ticket: ticket("T01", TicketState::Planned),
            },
        ),
        evt(
            3,
            EventKind::TicketUpserted {
                ticket: ticket("T01", TicketState::Open),
            },
        ),
    ];
    let rec = replay(&events).expect("Planned → Open is legal");
    assert_eq!(rec.tickets.len(), 1);
    assert_eq!(rec.tickets[0].state, TicketState::Open);
}

#[test]
fn ticket_planned_vers_running_refuse() {
    let events = vec![
        evt(1, creation()),
        evt(
            2,
            EventKind::TicketUpserted {
                ticket: ticket("T01", TicketState::Planned),
            },
        ),
        evt(
            3,
            EventKind::TicketUpserted {
                ticket: ticket("T01", TicketState::Running),
            },
        ),
    ];
    let err = replay(&events).expect_err("Planned → Running is illegal");
    assert!(matches!(
        err,
        ReplayError::IllegalTransition(TransitionError::Illegal { .. })
    ));
}

#[test]
fn ticket_mauvaise_mission_refuse() {
    let mut t = ticket("T01", TicketState::Planned);
    t.mission_id = "M2".to_string();
    let events = vec![
        evt(1, creation()),
        evt(2, EventKind::TicketUpserted { ticket: t }),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::TicketMissionMismatch {
            expected: "M1".to_string(),
            found: "M2".to_string()
        })
    );
}

#[test]
fn append_mauvaise_sequence_echoue_sans_mutation() {
    let mut events = vec![evt(1, creation())];
    let avant = events.clone();

    let resultat = append_event(&mut events, evt(3, transition(MissionState::Itemize)));
    assert_eq!(
        resultat,
        Err(AppendError::SequenceOutOfOrder {
            expected: 2,
            found: 3
        })
    );
    assert_eq!(events, avant);
    assert_eq!(events.len(), 1);
}

#[test]
fn append_mauvaise_mission_echoue_sans_mutation() {
    let mut events = vec![evt(1, creation())];
    let avant = events.clone();

    let mut mauvais = evt(2, transition(MissionState::Itemize));
    mauvais.mission_id = "M2".to_string();
    let resultat = append_event(&mut events, mauvais);
    assert_eq!(
        resultat,
        Err(AppendError::MissionMismatch {
            expected: "M1".to_string(),
            found: "M2".to_string()
        })
    );
    assert_eq!(events, avant);
}

#[test]
fn append_operation_id_duplique_ignore_sans_mutation() {
    let mut events = vec![
        evt(1, creation()),
        avec_op(
            evt(
                2,
                EventKind::ExternalEffectIntended {
                    description: "créer le ticket".to_string(),
                },
            ),
            "op-1",
        ),
    ];
    let avant = events.clone();

    let resultat = append_event(
        &mut events,
        avec_op(
            evt(
                3,
                EventKind::ExternalEffectFailed {
                    error: "doublon".to_string(),
                },
            ),
            "op-1",
        ),
    );
    assert_eq!(resultat, Ok(AppendOutcome::DuplicateIgnored));
    assert_eq!(events, avant);
    assert_eq!(events.len(), 2);

    // A new operation_id with the correct sequence is accepted.
    let resultat = append_event(
        &mut events,
        avec_op(
            evt(
                3,
                EventKind::ExternalEffectConfirmed {
                    reference: "issue#41".to_string(),
                },
            ),
            "op-2",
        ),
    );
    assert_eq!(resultat, Ok(AppendOutcome::Appended));
    assert_eq!(events.len(), 3);
}

#[test]
fn next_sequence_vide_et_non_vide() {
    assert_eq!(next_sequence(&[]), 1);
    let un = vec![evt(1, creation())];
    assert_eq!(next_sequence(&un), 2);
    let deux = vec![
        evt(1, creation()),
        evt(2, transition(MissionState::Itemize)),
    ];
    assert_eq!(next_sequence(&deux), 3);
}

#[test]
fn replay_doublon_operation_id_externe_est_ignore() {
    let events = vec![
        evt(1, creation()),
        avec_op(
            evt(
                2,
                EventKind::ExternalEffectIntended {
                    description: "créer l'issue".to_string(),
                },
            ),
            "op-issue",
        ),
        avec_op(
            evt(
                3,
                EventKind::ExternalEffectIntended {
                    description: "doublon de la même intention".to_string(),
                },
            ),
            "op-issue",
        ),
        avec_op(
            evt(
                4,
                EventKind::ExternalEffectConfirmed {
                    reference: "issue#41".to_string(),
                },
            ),
            "op-confirme",
        ),
    ];
    let rec = replay(&events).expect("the duplicate must be ignored");
    assert_eq!(
        rec.applied_ops,
        vec!["op-confirme".to_string(), "op-issue".to_string()]
    );
    assert_eq!(rec.last_sequence, 4);
}

#[test]
fn replay_doublon_operation_id_ticket_est_ignore() {
    // The second event carries the same operation_id and a transition that
    // would be illegal if applied: it must be ignored.
    let events = vec![
        evt(1, creation()),
        avec_op(
            evt(
                2,
                EventKind::TicketUpserted {
                    ticket: ticket("T01", TicketState::Planned),
                },
            ),
            "op-upsert",
        ),
        avec_op(
            evt(
                3,
                EventKind::TicketUpserted {
                    ticket: ticket("T01", TicketState::Running),
                },
            ),
            "op-upsert",
        ),
    ];
    let rec = replay(&events).expect("the second event must be ignored");
    assert_eq!(rec.tickets.len(), 1);
    assert_eq!(rec.tickets[0].state, TicketState::Planned);
    assert_eq!(rec.applied_ops, vec!["op-upsert".to_string()]);
}
