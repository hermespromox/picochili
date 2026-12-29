//! Integration tests for Ask events (questions / answers) in the AIDV journal.

use pico_aidv::journal::{replay, ReplayError};
use pico_aidv::model::{
    Actor, AskAnswer, AskQuestion, Event, EventKind, MissionMode, MissionPhase, MissionState,
};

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

fn question(id: &str, text: &str) -> EventKind {
    EventKind::AskQuestionAsked {
        question: AskQuestion {
            id: id.to_string(),
            text: text.to_string(),
        },
    }
}

fn answer(question_id: &str, texte: &str) -> EventKind {
    EventKind::AskAnswerRecorded {
        answer: AskAnswer {
            question_id: question_id.to_string(),
            answer: texte.to_string(),
        },
    }
}

/// Nominal Ask journal: 2 questions, 2 answers, then phase exit.
fn journal_ask_nominal() -> Vec<Event> {
    vec![
        evt(1, creation()),
        evt(2, question("Q1", "Quel périmètre ?")),
        evt(3, question("Q2", "Quel format de sortie ?")),
        evt(4, answer("Q1", "Le module Ask uniquement")),
        evt(5, answer("Q2", "JSON")),
        evt(6, transition(MissionState::Itemize)),
        evt(7, transition(MissionState::Do)),
    ]
}

// (a) Nominal case: questions and answers present in order, correct state.
#[test]
fn ask_nominal_rejoue_questions_et_reponses_dans_l_ordre() {
    let events = journal_ask_nominal();
    let rec = replay(&events).expect("nominal Ask journal must be valid");

    assert_eq!(
        rec.questions,
        vec![
            AskQuestion {
                id: "Q1".to_string(),
                text: "Quel périmètre ?".to_string(),
            },
            AskQuestion {
                id: "Q2".to_string(),
                text: "Quel format de sortie ?".to_string(),
            },
        ]
    );
    assert_eq!(
        rec.answers,
        vec![
            AskAnswer {
                question_id: "Q1".to_string(),
                answer: "Le module Ask uniquement".to_string(),
            },
            AskAnswer {
                question_id: "Q2".to_string(),
                answer: "JSON".to_string(),
            },
        ]
    );
    assert_eq!(rec.state, MissionState::Do);
    assert_eq!(rec.state.phase(), MissionPhase::Do);
    assert_eq!(rec.last_sequence, 7);
}

// (b) Duplicate question identifier → error.
#[test]
fn doublon_d_identifiant_de_question_refuse() {
    let events = vec![
        evt(1, creation()),
        evt(2, question("Q1", "Première")),
        evt(3, question("Q1", "Deuxième")),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::DuplicateQuestionId("Q1".to_string()))
    );
}

// (c) Question with empty id or text → error.
#[test]
fn question_avec_id_ou_texte_vides_refusee() {
    let id_vide = vec![evt(1, creation()), evt(2, question("", "Texte"))];
    assert_eq!(replay(&id_vide), Err(ReplayError::EmptyQuestionId));

    let id_espaces = vec![evt(1, creation()), evt(2, question("   ", "Texte"))];
    assert_eq!(replay(&id_espaces), Err(ReplayError::EmptyQuestionId));

    let texte_vide = vec![evt(1, creation()), evt(2, question("Q1", ""))];
    assert_eq!(
        replay(&texte_vide),
        Err(ReplayError::EmptyQuestionText("Q1".to_string()))
    );

    let texte_espaces = vec![evt(1, creation()), evt(2, question("Q1", "  \t "))];
    assert_eq!(
        replay(&texte_espaces),
        Err(ReplayError::EmptyQuestionText("Q1".to_string()))
    );
}

// Empty answer → error (same trim rule as question text).
#[test]
fn reponse_vide_refusee() {
    let events = vec![
        evt(1, creation()),
        evt(2, question("Q1", "Question")),
        evt(3, answer("Q1", "   ")),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::EmptyAnswer("Q1".to_string()))
    );
}

// (d) Answer to an unknown question → error.
#[test]
fn reponse_a_question_inconnue_refusee() {
    let events = vec![
        evt(1, creation()),
        evt(2, question("Q1", "Question")),
        evt(3, answer("Q99", "Réponse")),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::UnknownQuestion("Q99".to_string()))
    );
}

// (e) Double answer to the same question → error.
#[test]
fn double_reponse_a_la_meme_question_refusee() {
    let events = vec![
        evt(1, creation()),
        evt(2, question("Q1", "Question")),
        evt(3, answer("Q1", "Première réponse")),
        evt(4, answer("Q1", "Seconde réponse")),
    ];
    assert_eq!(
        replay(&events),
        Err(ReplayError::DuplicateAnswer("Q1".to_string()))
    );
}

// (f) Question or answer outside the Ask phase (after moving to Itemize/Do) → error.
#[test]
fn question_hors_phase_ask_refusee() {
    let apres_itemize = vec![
        evt(1, creation()),
        evt(2, transition(MissionState::Itemize)),
        evt(3, question("Q1", "Trop tard")),
    ];
    assert_eq!(
        replay(&apres_itemize),
        Err(ReplayError::AskOutsidePhase {
            phase: "Itemize".to_string(),
        })
    );

    let apres_do = vec![
        evt(1, creation()),
        evt(2, transition(MissionState::Itemize)),
        evt(3, transition(MissionState::Do)),
        evt(4, question("Q1", "Encore plus tard")),
    ];
    assert_eq!(
        replay(&apres_do),
        Err(ReplayError::AskOutsidePhase {
            phase: "Do".to_string(),
        })
    );
}

#[test]
fn reponse_hors_phase_ask_refusee() {
    let apres_itemize = vec![
        evt(1, creation()),
        evt(2, question("Q1", "Question")),
        evt(3, transition(MissionState::Itemize)),
        evt(4, answer("Q1", "Réponse tardive")),
    ];
    assert_eq!(
        replay(&apres_itemize),
        Err(ReplayError::AskOutsidePhase {
            phase: "Itemize".to_string(),
        })
    );

    let apres_do = vec![
        evt(1, creation()),
        evt(2, question("Q1", "Question")),
        evt(3, transition(MissionState::Itemize)),
        evt(4, transition(MissionState::Do)),
        evt(5, answer("Q1", "Réponse tardive")),
    ];
    assert_eq!(
        replay(&apres_do),
        Err(ReplayError::AskOutsidePhase {
            phase: "Do".to_string(),
        })
    );
}

// (g) Determinism: the same journal produces the same record.
#[test]
fn rejouer_le_meme_journal_ask_produit_le_meme_record() {
    let events = journal_ask_nominal();
    let rec1 = replay(&events).expect("first replay");
    let rec2 = replay(&events).expect("second replay");
    assert_eq!(rec1, rec2);

    let rec3 = replay(&events.clone()).expect("replay on copy");
    assert_eq!(rec1, rec3);
}

// (h) Contiguous sequence and MissionCreated at position 1.
#[test]
fn sequence_contigue_exigee_pour_les_evenements_ask() {
    let mut events = journal_ask_nominal();
    // Sequence gap: event 3 becomes 4.
    events[2].sequence = 4;
    assert_eq!(
        replay(&events),
        Err(ReplayError::SequenceOutOfOrder {
            expected: 3,
            found: 4,
        })
    );
}

#[test]
fn mission_created_doit_etre_en_position_1() {
    let premier_ask = vec![evt(1, question("Q1", "Question sans mission"))];
    let err = replay(&premier_ask).expect_err("the first event must be MissionCreated");
    assert!(matches!(err, ReplayError::Protocol(_)));

    let mission_created_en_position_2 = vec![evt(1, creation()), evt(2, creation())];
    assert!(matches!(
        replay(&mission_created_en_position_2),
        Err(ReplayError::Protocol(_))
    ));
}
