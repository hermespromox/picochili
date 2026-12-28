//! Tests du protocole d'avis de vérification : prompt et parser JSON déterministes.

use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    CheckResult, Contract, Criterion, Decision, Evidence, RequiredCheck,
};
use pico_aidv_run::advisor::{parse_verify_advisory, verify_prompt, VerifyAdvisory};
use pico_aidv_run::draft::DraftError;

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

fn sample_evidence(
    id: &str,
    check_id: &str,
    sha: &str,
    revision: u32,
    result: CheckResult,
    criteria_ids: Vec<&str>,
) -> Evidence {
    Evidence {
        id: id.to_string(),
        mission_id: "M-42".to_string(),
        ticket_id: Some("T1".to_string()),
        contract_revision: revision,
        sha: sha.to_string(),
        check_id: check_id.to_string(),
        criteria_ids: criteria_ids.into_iter().map(|s| s.to_string()).collect(),
        result,
        artifact_ref: "artifacts/run-1.log".to_string(),
        timestamp: "2026-12-28T10:00:00Z".to_string(),
    }
}

const CANDIDATE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

const SAMPLE_ADVISORY_JSON: &str = r#"{
  "approve": true,
  "reviewed_criteria": ["AC-01", "AC-02"],
  "uncovered_criteria": [],
  "risks": ["couverture des commandes CLI à surveiller"],
  "summary": "Toutes les preuves sont Passed au SHA candidat."
}"#;

#[test]
fn verify_prompt_contains_contract_evidence_and_instructions() {
    let contract = sample_contract();
    let evidences = vec![
        sample_evidence(
            "E-1",
            "tests",
            CANDIDATE_SHA,
            1,
            CheckResult::Passed,
            vec!["AC-01"],
        ),
        sample_evidence(
            "E-2",
            "clippy",
            CANDIDATE_SHA,
            1,
            CheckResult::Failed {
                expected: "aucun avertissement".to_string(),
                observed: "warning: unused variable".to_string(),
            },
            vec!["AC-02"],
        ),
    ];
    let diff_stat = "2 files changed, 10 insertions(+), 3 deletions(-)";

    let prompt = verify_prompt(&contract, &evidences, diff_stat, CANDIDATE_SHA);

    assert!(prompt.contains("Ajouter une commande pico hello"));
    assert!(prompt.contains("AC-01"));
    assert!(prompt.contains("tests"));
    assert!(prompt.contains(CANDIDATE_SHA));
    assert!(prompt.contains(diff_stat));
    assert!(prompt.contains("Passed"));
    assert!(prompt.contains("Failed"));
    assert!(prompt.contains("warning: unused variable"));
    assert!(prompt.contains("\"approve\""));
}

#[test]
fn parse_advisory_nominal_json() {
    let advisory = parse_verify_advisory(SAMPLE_ADVISORY_JSON).expect("JSON nominal valide");
    assert_eq!(
        advisory,
        VerifyAdvisory {
            approve: true,
            reviewed_criteria: vec!["AC-01".to_string(), "AC-02".to_string()],
            uncovered_criteria: Vec::new(),
            risks: vec!["couverture des commandes CLI à surveiller".to_string()],
            summary: "Toutes les preuves sont Passed au SHA candidat.".to_string(),
        }
    );
}

#[test]
fn parse_advisory_accepts_fences_and_surrounding_text() {
    let response = format!(
        "Voici mon avis :\n```json\n{SAMPLE_ADVISORY_JSON}\n```\nFin de l'avis."
    );
    let advisory = parse_verify_advisory(&response).expect("fences tolérées");
    assert!(advisory.approve);
    assert_eq!(advisory.reviewed_criteria, vec!["AC-01", "AC-02"]);
    assert_eq!(advisory.summary, "Toutes les preuves sont Passed au SHA candidat.");

    let inline = format!("Avis : {SAMPLE_ADVISORY_JSON} merci");
    let advisory = parse_verify_advisory(&inline).expect("texte autour toléré");
    assert!(advisory.approve);
}

#[test]
fn parse_advisory_empty_response() {
    assert_eq!(parse_verify_advisory(""), Err(DraftError::EmptyResponse));
    assert_eq!(
        parse_verify_advisory("   \n\t "),
        Err(DraftError::EmptyResponse)
    );
}

#[test]
fn parse_advisory_non_json_text() {
    match parse_verify_advisory("je refuse, pas de JSON ici") {
        Err(DraftError::InvalidJson(_)) => {}
        other => panic!("InvalidJson attendu, obtenu {other:?}"),
    }
}

#[test]
fn parse_advisory_approve_missing_or_non_bool() {
    let missing = r#"{"summary":"ok"}"#;
    match parse_verify_advisory(missing) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }

    let string_bool = r#"{"approve":"true","summary":"ok"}"#;
    match parse_verify_advisory(string_bool) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }

    let null_approve = r#"{"approve":null,"summary":"ok"}"#;
    match parse_verify_advisory(null_approve) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }
}

#[test]
fn parse_advisory_empty_summary_is_schema_error() {
    let empty = r#"{"approve":true,"summary":"   "}"#;
    match parse_verify_advisory(empty) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }

    let missing = r#"{"approve":true}"#;
    match parse_verify_advisory(missing) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }

    let wrong_type = r#"{"approve":true,"summary":42}"#;
    match parse_verify_advisory(wrong_type) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }
}

#[test]
fn parse_advisory_absent_lists_become_empty_vecs() {
    let minimal = r#"{"approve":false,"summary":"refusé faute de preuves"}"#;
    let advisory = parse_verify_advisory(minimal).expect("listes absentes acceptées");
    assert!(!advisory.approve);
    assert!(advisory.reviewed_criteria.is_empty());
    assert!(advisory.uncovered_criteria.is_empty());
    assert!(advisory.risks.is_empty());
    assert_eq!(advisory.summary, "refusé faute de preuves");
}

#[test]
fn parse_advisory_list_items_must_be_non_empty_strings() {
    let bad_item_type = r#"{"approve":true,"summary":"ok","risks":[42]}"#;
    match parse_verify_advisory(bad_item_type) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }

    let empty_item = r#"{"approve":true,"summary":"ok","reviewed_criteria":[""]}"#;
    match parse_verify_advisory(empty_item) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }

    let blank_risk = r#"{"approve":true,"summary":"ok","risks":["   "]}"#;
    match parse_verify_advisory(blank_risk) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }

    let not_array = r#"{"approve":true,"summary":"ok","uncovered_criteria":"AC-02"}"#;
    match parse_verify_advisory(not_array) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }
}

#[test]
fn parse_advisory_with_uncovered_criteria() {
    let response = r#"{
      "approve": false,
      "reviewed_criteria": [" AC-01 "],
      "uncovered_criteria": ["AC-02"],
      "risks": [],
      "summary": "Critère AC-02 non couvert."
    }"#;
    let advisory = parse_verify_advisory(response).expect("uncovered_criteria accepté");
    assert!(!advisory.approve);
    assert_eq!(advisory.reviewed_criteria, vec!["AC-01"]);
    assert_eq!(advisory.uncovered_criteria, vec!["AC-02"]);
    assert!(advisory.risks.is_empty());
}