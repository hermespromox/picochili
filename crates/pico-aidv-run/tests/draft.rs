//! Tests du protocole draft : prompts et parsers JSON déterministes.

use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    AskAnswer, AskQuestion, Contract, Criterion, Decision, RequiredCheck, Ticket, TicketState,
};
use pico_aidv_run::draft::{
    ask_questions_prompt, contract_prompt, parse_contract, parse_questions, parse_tickets,
    tickets_prompt, DraftContext, DraftError,
};

fn sample_context() -> DraftContext {
    DraftContext {
        mission_id: "M-42".to_string(),
        repo: "acme/picohermes".to_string(),
        request: "Ajouter une commande `pico hello` qui imprime Bonjour".to_string(),
        repo_summary: "Workspace Rust, crate CLI pico, tests avec cargo test".to_string(),
    }
}

fn sample_contract() -> Contract {
    new_contract(
        "M-42",
        "Ajouter une commande pico hello",
        vec![Decision {
            id: "D1".to_string(),
            text: "Sortie sur stdout".to_string(),
        }],
        vec!["Pas de fichier de configuration".to_string()],
        vec!["Rust stable".to_string()],
        vec![
            Criterion {
                id: "AC-01".to_string(),
                text: "pico hello imprime Bonjour".to_string(),
            },
            Criterion {
                id: "AC-02".to_string(),
                text: "le code de sortie est 0".to_string(),
            },
        ],
        vec![RequiredCheck {
            id: "tests".to_string(),
            description: "Tests cargo".to_string(),
            command: Some("cargo test".to_string()),
        }],
    )
    .expect("contrat de base valide")
}

const SAMPLE_QUESTIONS_JSON: &str = r#"{"questions":[{"id":"Q1","text":"Quel format de sortie ?"},{"id":"Q2","text":"Quelle langue ?"}]}"#;

const SAMPLE_CONTRACT_JSON: &str = r#"{
  "goal": "Ajouter une commande pico hello",
  "decisions": [{"id": "D1", "text": "Sortie sur stdout"}],
  "exclusions": ["Pas de fichier de configuration"],
  "assumptions": ["Rust stable"],
  "criteria": [
    {"id": "AC-01", "text": "pico hello imprime Bonjour"},
    {"id": "AC-02", "text": "le code de sortie est 0"}
  ],
  "required_checks": [
    {"id": "tests", "description": "Tests cargo", "command": "cargo test"},
    {"id": "revue", "description": "Relecture manuelle", "command": null}
  ]
}"#;

const SAMPLE_TICKETS_JSON: &str = r#"{"tickets":[
  {"id":"T1","title":"Implémenter la commande pico hello","depends_on":[],"criteria_ids":["AC-01"]},
  {"id":"T2","title":"Vérifier le code de sortie de pico hello","depends_on":["T1"],"criteria_ids":["AC-02"]}
]}"#;

// (1) JSON pur nominal pour les trois parseurs.

#[test]
fn parse_questions_json_pur_nominal() {
    let questions = parse_questions(SAMPLE_QUESTIONS_JSON).expect("JSON nominal accepté");
    assert_eq!(
        questions,
        vec![
            AskQuestion {
                id: "Q1".to_string(),
                text: "Quel format de sortie ?".to_string(),
            },
            AskQuestion {
                id: "Q2".to_string(),
                text: "Quelle langue ?".to_string(),
            },
        ]
    );
}

#[test]
fn parse_contract_json_pur_nominal() {
    let contract = parse_contract(SAMPLE_CONTRACT_JSON, "M-42").expect("contrat nominal accepté");
    assert_eq!(contract.mission_id, "M-42");
    assert_eq!(contract.revision, 1);
    assert_eq!(contract.goal, "Ajouter une commande pico hello");
    assert_eq!(
        contract.decisions,
        vec![Decision {
            id: "D1".to_string(),
            text: "Sortie sur stdout".to_string(),
        }]
    );
    assert_eq!(
        contract.exclusions,
        vec!["Pas de fichier de configuration".to_string()]
    );
    assert_eq!(contract.assumptions, vec!["Rust stable".to_string()]);
    assert_eq!(
        contract.criteria,
        vec![
            Criterion {
                id: "AC-01".to_string(),
                text: "pico hello imprime Bonjour".to_string(),
            },
            Criterion {
                id: "AC-02".to_string(),
                text: "le code de sortie est 0".to_string(),
            },
        ]
    );
    assert_eq!(
        contract.required_checks,
        vec![
            RequiredCheck {
                id: "tests".to_string(),
                description: "Tests cargo".to_string(),
                command: Some("cargo test".to_string()),
            },
            RequiredCheck {
                id: "revue".to_string(),
                description: "Relecture manuelle".to_string(),
                command: None,
            },
        ]
    );
    // Le contrat produit est identique à celui construit via le moteur.
    let expected = new_contract(
        "M-42",
        "Ajouter une commande pico hello",
        vec![Decision {
            id: "D1".to_string(),
            text: "Sortie sur stdout".to_string(),
        }],
        vec!["Pas de fichier de configuration".to_string()],
        vec!["Rust stable".to_string()],
        vec![
            Criterion {
                id: "AC-01".to_string(),
                text: "pico hello imprime Bonjour".to_string(),
            },
            Criterion {
                id: "AC-02".to_string(),
                text: "le code de sortie est 0".to_string(),
            },
        ],
        vec![
            RequiredCheck {
                id: "tests".to_string(),
                description: "Tests cargo".to_string(),
                command: Some("cargo test".to_string()),
            },
            RequiredCheck {
                id: "revue".to_string(),
                description: "Relecture manuelle".to_string(),
                command: None,
            },
        ],
    )
    .expect("contrat attendu valide");
    assert_eq!(contract, expected);
}

#[test]
fn parse_tickets_json_pur_nominal() {
    let contract = sample_contract();
    let tickets = parse_tickets(SAMPLE_TICKETS_JSON, "M-42", &contract).expect("tickets nominaux");
    assert_eq!(tickets.len(), 2);
    assert_eq!(
        tickets[0],
        Ticket {
            id: "T1".to_string(),
            mission_id: "M-42".to_string(),
            title: "Implémenter la commande pico hello".to_string(),
            external_ref: None,
            depends_on: Vec::new(),
            criteria_ids: vec!["AC-01".to_string()],
            state: TicketState::Planned,
            attempt: 0,
            worktree: None,
            candidate_sha: None,
        }
    );
    assert_eq!(tickets[1].id, "T2");
    assert_eq!(tickets[1].title, "Vérifier le code de sortie de pico hello");
    assert_eq!(tickets[1].depends_on, vec!["T1".to_string()]);
    assert_eq!(tickets[1].criteria_ids, vec!["AC-02".to_string()]);
    assert_eq!(tickets[1].state, TicketState::Planned);
    assert_eq!(tickets[1].attempt, 0);
}

// (2) Bloc ```json fencé + texte bavard autour.

#[test]
fn parse_questions_bloc_fence_et_texte_bavard() {
    let response = format!(
        "Bien sûr ! Voici les questions demandées :\n\n```json\n{SAMPLE_QUESTIONS_JSON}\n```\n\nN'hésitez pas si vous voulez ajuster."
    );
    let questions = parse_questions(&response).expect("bloc ```json accepté");
    assert_eq!(questions.len(), 2);
    assert_eq!(questions[0].id, "Q1");
    assert_eq!(questions[1].text, "Quelle langue ?");
}

#[test]
fn parse_contract_bloc_fence_et_texte_bavard() {
    let response = format!(
        "Voici le contrat proposé.\n```json\n{SAMPLE_CONTRACT_JSON}\n```\nMerci !"
    );
    let contract = parse_contract(&response, "M-42").expect("bloc ```json accepté");
    assert_eq!(contract.revision, 1);
    assert_eq!(contract.goal, "Ajouter une commande pico hello");
    assert_eq!(contract.criteria.len(), 2);
    assert_eq!(contract.required_checks.len(), 2);
    assert_eq!(
        contract.required_checks[0].command.as_deref(),
        Some("cargo test")
    );
    assert_eq!(contract.required_checks[1].command, None);
}

#[test]
fn parse_tickets_bloc_fence_et_texte_bavard() {
    let contract = sample_contract();
    let response = format!(
        "Proposition d'itemize :\n```\n{SAMPLE_TICKETS_JSON}\n```\nFin."
    );
    let tickets = parse_tickets(&response, "M-42", &contract).expect("bloc ``` accepté");
    assert_eq!(tickets.len(), 2);
    assert_eq!(tickets[0].id, "T1");
    assert_eq!(tickets[1].depends_on, vec!["T1".to_string()]);
}

#[test]
fn parse_questions_texte_brut_avec_accolades_autour() {
    let response = format!("Réponse: {SAMPLE_QUESTIONS_JSON} merci");
    let questions = parse_questions(&response).expect("extraction premier {{ dernier }}");
    assert_eq!(questions.len(), 2);
    assert_eq!(questions[0].id, "Q1");
}

// (3) Réponse vide → EmptyResponse.

#[test]
fn reponse_vide_ou_blanche_est_empty_response() {
    assert_eq!(
        parse_questions("   \n\t  ").unwrap_err(),
        DraftError::EmptyResponse
    );
    assert_eq!(
        parse_contract("", "M-42").unwrap_err(),
        DraftError::EmptyResponse
    );
    assert_eq!(
        parse_tickets("\n\n   ", "M-42", &sample_contract()).unwrap_err(),
        DraftError::EmptyResponse
    );
}

// (4) Pas de JSON → InvalidJson.

#[test]
fn reponse_sans_json_est_invalid_json() {
    let err = parse_questions("Bien sûr !").unwrap_err();
    assert!(matches!(err, DraftError::InvalidJson(_)), "got {err:?}");

    let err = parse_contract("bien sûr !", "M-42").unwrap_err();
    assert!(matches!(err, DraftError::InvalidJson(_)), "got {err:?}");

    let err = parse_tickets("pas de json ici", "M-42", &sample_contract()).unwrap_err();
    assert!(matches!(err, DraftError::InvalidJson(_)), "got {err:?}");

    // JSON tronqué/inexploitable → InvalidJson également.
    let err = parse_questions("{\"questions\": [").unwrap_err();
    assert!(matches!(err, DraftError::InvalidJson(_)), "got {err:?}");
}

// (5) Questions : 0 → Schema, id dupliqué → Schema, text vide → Schema.

#[test]
fn questions_zero_element_est_schema() {
    let err = parse_questions(r#"{"questions":[]}"#).unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

#[test]
fn questions_id_duplique_est_schema() {
    let err = parse_questions(
        r#"{"questions":[{"id":"Q1","text":"a"},{"id":"Q1","text":"b"}]}"#,
    )
    .unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

#[test]
fn questions_text_vide_est_schema() {
    let err = parse_questions(r#"{"questions":[{"id":"Q1","text":"   "}]}"#).unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");

    let err = parse_questions(r#"{"questions":[{"id":"Q1"}]}"#).unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");

    let err = parse_questions(r#"{"questions":[{"id":"","text":"x"}]}"#).unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

#[test]
fn questions_plus_de_huit_est_schema() {
    let items: Vec<String> = (1..=9)
        .map(|i| format!(r#"{{"id":"Q{i}","text":"question {i}"}}"#))
        .collect();
    let response = format!(r#"{{"questions":[{}]}}"#, items.join(","));
    let err = parse_questions(&response).unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

#[test]
fn questions_sans_cle_questions_est_schema() {
    let err = parse_questions(r#"{"autres":[]}"#).unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

// (6) Contrat : sans criteria → Schema, sans required_checks → Schema, goal vide → Schema.

#[test]
fn contrat_sans_criteria_est_schema() {
    let sans = r#"{"goal":"G","criteria":[],"required_checks":[{"id":"tests","description":"Tests"}]}"#;
    let err = parse_contract(sans, "M-42").unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");

    let absent = r#"{"goal":"G","required_checks":[{"id":"tests","description":"Tests"}]}"#;
    let err = parse_contract(absent, "M-42").unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

#[test]
fn contrat_sans_required_checks_est_schema() {
    let sans = r#"{"goal":"G","criteria":[{"id":"AC-01","text":"t"}],"required_checks":[]}"#;
    let err = parse_contract(sans, "M-42").unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");

    let absent = r#"{"goal":"G","criteria":[{"id":"AC-01","text":"t"}]}"#;
    let err = parse_contract(absent, "M-42").unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

#[test]
fn contrat_goal_vide_est_schema() {
    let vide = r#"{"goal":"   ","criteria":[{"id":"AC-01","text":"t"}],"required_checks":[{"id":"tests","description":"Tests"}]}"#;
    let err = parse_contract(vide, "M-42").unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");

    let absent = r#"{"criteria":[{"id":"AC-01","text":"t"}],"required_checks":[{"id":"tests","description":"Tests"}]}"#;
    let err = parse_contract(absent, "M-42").unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

#[test]
fn contrat_champs_optionnels_absents_acceptes() {
    let minimal = r#"{"goal":"G","criteria":[{"id":"AC-01","text":"t"}],"required_checks":[{"id":"tests","description":"Tests"}]}"#;
    let contract = parse_contract(minimal, "M-42").expect("champs optionnels absents");
    assert_eq!(contract.revision, 1);
    assert_eq!(contract.mission_id, "M-42");
    assert!(contract.decisions.is_empty());
    assert!(contract.exclusions.is_empty());
    assert!(contract.assumptions.is_empty());
    assert_eq!(contract.required_checks[0].command, None);
}

// (7) Critère dupliqué → Validation (refus du moteur).

#[test]
fn contrat_critere_duplique_est_validation() {
    let response = r#"{
      "goal": "G",
      "criteria": [
        {"id": "AC-01", "text": "premier"},
        {"id": "AC-01", "text": "doublon"}
      ],
      "required_checks": [{"id": "tests", "description": "Tests"}]
    }"#;
    let err = parse_contract(response, "M-42").unwrap_err();
    match &err {
        DraftError::Validation(message) => {
            assert!(
                message.contains("DuplicateCriterionId"),
                "message inattendu: {message}"
            );
        }
        other => panic!("attendu Validation, got {other:?}"),
    }
}

#[test]
fn contrat_critere_id_invalide_est_validation() {
    let response = r#"{
      "goal": "G",
      "criteria": [{"id": "AC-1x", "text": "mauvais format"}],
      "required_checks": [{"id": "tests", "description": "Tests"}]
    }"#;
    let err = parse_contract(response, "M-42").unwrap_err();
    match &err {
        DraftError::Validation(message) => {
            assert!(
                message.contains("InvalidCriterionId"),
                "message inattendu: {message}"
            );
        }
        other => panic!("attendu Validation, got {other:?}"),
    }
}

// (8) Tickets : vide → Schema ; dépendance inconnue, cycle, critère non couvert → Validation.

#[test]
fn tickets_vide_est_schema() {
    let contract = sample_contract();
    let err = parse_tickets(r#"{"tickets":[]}"#, "M-42", &contract).unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");

    let err = parse_tickets(r#"{"tickets":[{"id":"T1"}]}"#, "M-42", &contract).unwrap_err();
    assert!(matches!(err, DraftError::Schema(_)), "got {err:?}");
}

#[test]
fn tickets_dependance_inconnue_est_validation() {
    let contract = sample_contract();
    let response = r#"{"tickets":[
      {"id":"T1","title":"Faire AC-01","depends_on":["T99"],"criteria_ids":["AC-01"]},
      {"id":"T2","title":"Faire AC-02","depends_on":[],"criteria_ids":["AC-02"]}
    ]}"#;
    let err = parse_tickets(response, "M-42", &contract).unwrap_err();
    match &err {
        DraftError::Validation(message) => {
            assert!(
                message.contains("UnknownDependency"),
                "message inattendu: {message}"
            );
        }
        other => panic!("attendu Validation, got {other:?}"),
    }
}

#[test]
fn tickets_cycle_est_validation() {
    let contract = sample_contract();
    let response = r#"{"tickets":[
      {"id":"T1","title":"Faire AC-01","depends_on":["T2"],"criteria_ids":["AC-01"]},
      {"id":"T2","title":"Faire AC-02","depends_on":["T1"],"criteria_ids":["AC-02"]}
    ]}"#;
    let err = parse_tickets(response, "M-42", &contract).unwrap_err();
    match &err {
        DraftError::Validation(message) => {
            assert!(message.contains("Cycle"), "message inattendu: {message}");
        }
        other => panic!("attendu Validation, got {other:?}"),
    }
}

#[test]
fn tickets_critere_non_couvert_est_validation() {
    let contract = sample_contract();
    let response = r#"{"tickets":[
      {"id":"T1","title":"Faire AC-01","depends_on":[],"criteria_ids":["AC-01"]}
    ]}"#;
    let err = parse_tickets(response, "M-42", &contract).unwrap_err();
    match &err {
        DraftError::Validation(message) => {
            assert!(
                message.contains("UncoveredCriteria"),
                "message inattendu: {message}"
            );
            assert!(
                message.contains("AC-02"),
                "critère manquant absent du message: {message}"
            );
        }
        other => panic!("attendu Validation, got {other:?}"),
    }
}

#[test]
fn tickets_critere_inconnu_est_validation() {
    let contract = sample_contract();
    let response = r#"{"tickets":[
      {"id":"T1","title":"Faire tout","depends_on":[],"criteria_ids":["AC-01","AC-02","AC-99"]}
    ]}"#;
    let err = parse_tickets(response, "M-42", &contract).unwrap_err();
    match &err {
        DraftError::Validation(message) => {
            assert!(
                message.contains("UnknownCriterion"),
                "message inattendu: {message}"
            );
        }
        other => panic!("attendu Validation, got {other:?}"),
    }
}

// (9) Ticket produit : état initial et métadonnées attendus.

#[test]
fn ticket_produit_etat_initial_et_metadonnees() {
    let contract = sample_contract();
    let tickets = parse_tickets(SAMPLE_TICKETS_JSON, "mission-test", &contract).expect("tickets");
    for ticket in &tickets {
        assert_eq!(ticket.mission_id, "mission-test");
        assert_eq!(ticket.state, TicketState::Planned);
        assert_eq!(ticket.attempt, 0);
        assert_eq!(ticket.external_ref, None);
        assert_eq!(ticket.worktree, None);
        assert_eq!(ticket.candidate_sha, None);
    }
}

// (10) Prompts : contenu requis.

#[test]
fn prompt_ask_contient_contexte_et_schema() {
    let ctx = sample_context();
    let prompt = ask_questions_prompt(&ctx);
    assert!(prompt.contains("M-42"));
    assert!(prompt.contains("acme/picohermes"));
    assert!(prompt.contains(&ctx.request));
    assert!(prompt.contains(&ctx.repo_summary));
    assert!(prompt.contains("\"questions\""));
    assert!(prompt.contains("\"Q1\""));
    assert!(prompt.contains("JSON"));
}

#[test]
fn prompt_contrat_contient_questions_reponses_et_schema() {
    let ctx = sample_context();
    let questions = vec![
        AskQuestion {
            id: "Q1".to_string(),
            text: "Quel format de sortie ?".to_string(),
        },
        AskQuestion {
            id: "Q2".to_string(),
            text: "Quelle langue ?".to_string(),
        },
    ];
    let answers = vec![
        AskAnswer {
            question_id: "Q1".to_string(),
            answer: "texte brut".to_string(),
        },
        AskAnswer {
            question_id: "Q2".to_string(),
            answer: "français".to_string(),
        },
    ];
    let prompt = contract_prompt(&ctx, &questions, &answers);
    assert!(prompt.contains(&ctx.request));
    assert!(prompt.contains(&ctx.repo_summary));
    assert!(prompt.contains("Q1 → texte brut"));
    assert!(prompt.contains("Q2 → français"));
    assert!(prompt.contains("AC-01"));
    assert!(prompt.contains("\"goal\""));
    assert!(prompt.contains("\"decisions\""));
    assert!(prompt.contains("\"exclusions\""));
    assert!(prompt.contains("\"assumptions\""));
    assert!(prompt.contains("\"criteria\""));
    assert!(prompt.contains("\"required_checks\""));
    assert!(prompt.contains("\"command\""));
}

#[test]
fn prompt_tickets_contient_objectif_criteres_checks_et_schema() {
    let ctx = sample_context();
    let contract = sample_contract();
    let prompt = tickets_prompt(&ctx, &contract);
    assert!(prompt.contains(&contract.goal));
    assert!(prompt.contains("AC-01"));
    assert!(prompt.contains("AC-02"));
    assert!(prompt.contains("tests"));
    assert!(prompt.contains("cargo test"));
    assert!(prompt.contains("\"tickets\""));
    assert!(prompt.contains("\"depends_on\""));
    assert!(prompt.contains("\"criteria_ids\""));
}