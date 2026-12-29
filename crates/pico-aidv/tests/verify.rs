//! Integration tests for the `verify` module (§7 acceptance).

use pico_aidv::model::{CheckResult, Contract, Criterion, Evidence, RequiredCheck};
use pico_aidv::verify::{
    decide, evaluate_mission, evidence_is_current, validate_evidence, EvidenceError, NextStep,
};

const SHA_COURANT: &str = "sha-courant-111";
const SHA_ANCIEN: &str = "sha-ancien-000";

fn contrat() -> Contract {
    Contract {
        mission_id: "m-1".to_string(),
        revision: 2,
        goal: "objectif".to_string(),
        decisions: vec![],
        exclusions: vec![],
        assumptions: vec![],
        criteria: vec![
            Criterion {
                id: "AC-01".to_string(),
                text: "critère 1".to_string(),
            },
            Criterion {
                id: "AC-02".to_string(),
                text: "critère 2".to_string(),
            },
            Criterion {
                id: "AC-03".to_string(),
                text: "critère 3".to_string(),
            },
        ],
        required_checks: vec![
            RequiredCheck {
                id: "tests".to_string(),
                description: "tests".to_string(),
                command: None,
            },
            RequiredCheck {
                id: "lint".to_string(),
                description: "lint".to_string(),
                command: None,
            },
        ],
    }
}

fn preuve(
    id: &str,
    sha: &str,
    check_id: &str,
    criteria_ids: &[&str],
    result: CheckResult,
) -> Evidence {
    Evidence {
        id: id.to_string(),
        mission_id: "m-1".to_string(),
        ticket_id: None,
        contract_revision: 2,
        sha: sha.to_string(),
        check_id: check_id.to_string(),
        criteria_ids: criteria_ids.iter().map(|s| s.to_string()).collect(),
        result,
        artifact_ref: format!("journal:{id}"),
        timestamp: "2026-01-01T00:00:00Z".to_string(),
    }
}

fn passe(id: &str, sha: &str, check_id: &str, criteria_ids: &[&str]) -> Evidence {
    preuve(id, sha, check_id, criteria_ids, CheckResult::Passed)
}

fn echec(id: &str, sha: &str, check_id: &str, criteria_ids: &[&str]) -> Evidence {
    preuve(
        id,
        sha,
        check_id,
        criteria_ids,
        CheckResult::Failed {
            expected: "ok".to_string(),
            observed: "ko".to_string(),
        },
    )
}

fn non_execute(id: &str, sha: &str, check_id: &str, criteria_ids: &[&str]) -> Evidence {
    preuve(
        id,
        sha,
        check_id,
        criteria_ids,
        CheckResult::NotRun {
            reason: "indisponible".to_string(),
        },
    )
}

fn preuves_vertes(sha: &str) -> Vec<Evidence> {
    vec![
        passe("e1", sha, "tests", &["AC-01", "AC-02"]),
        passe("e2", sha, "lint", &["AC-03"]),
    ]
}

#[test]
fn tous_criteres_couverts_et_checks_passed_au_sha_courant_verified() {
    let c = contrat();
    let evs = preuves_vertes(SHA_COURANT);
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert_eq!(eval.candidate_sha, SHA_COURANT);
    assert_eq!(eval.contract_revision, 2);
    assert_eq!(eval.criteria_covered, vec!["AC-01", "AC-02", "AC-03"]);
    assert!(eval.criteria_uncovered.is_empty());
    assert!(eval.failed_checks.is_empty());
    assert!(eval.missing_checks.is_empty());
    assert!(eval.not_run_checks.is_empty());
    assert_eq!(decide(&eval), NextStep::Verified);
}

#[test]
fn preuve_d_un_autre_sha_est_ignoree_et_mission_ne_passe_pas_au_vert() {
    let c = contrat();
    // Green evidence but targeting the old candidate.
    let evs = preuves_vertes(SHA_ANCIEN);
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert!(eval.criteria_covered.is_empty());
    assert_eq!(eval.criteria_uncovered, vec!["AC-01", "AC-02", "AC-03"]);
    assert_eq!(eval.missing_checks, vec!["lint", "tests"]);
    assert!(eval.failed_checks.is_empty());
    assert_ne!(decide(&eval), NextStep::Verified);
    // Required checks without current Passed evidence → Blocked.
    assert!(matches!(decide(&eval), NextStep::Blocked { .. }));
}

#[test]
fn changement_de_sha_invalide_les_preuves() {
    let c = contrat();
    let memes_preuves = preuves_vertes(SHA_COURANT);
    assert_eq!(
        decide(&evaluate_mission(&c, &memes_preuves, SHA_COURANT)),
        NextStep::Verified
    );

    let nouveau_sha = "sha-nouveau-222";
    let eval = evaluate_mission(&c, &memes_preuves, nouveau_sha);
    assert_eq!(eval.candidate_sha, nouveau_sha);
    assert_ne!(decide(&eval), NextStep::Verified);
    assert_eq!(eval.missing_checks, vec!["lint", "tests"]);
    assert!(eval.criteria_covered.is_empty());
}

#[test]
fn check_obligatoire_notrun_bloque_jamais_verified() {
    let c = contrat();
    let evs = vec![
        passe("e1", SHA_COURANT, "tests", &["AC-01", "AC-02", "AC-03"]),
        non_execute("e2", SHA_COURANT, "lint", &["AC-03"]),
    ];
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert_eq!(eval.not_run_checks, vec!["lint"]);
    // "lint" has evidence (NotRun): it is no longer "missing", it is "not_run".
    assert!(eval.missing_checks.is_empty());
    assert_eq!(eval.criteria_covered, vec!["AC-01", "AC-02", "AC-03"]);
    let step = decide(&eval);
    match step {
        NextStep::Blocked { reason } => {
            assert!(!reason.is_empty());
            assert!(
                reason.contains("lint"),
                "reason must mention lint: {reason}"
            );
        }
        autre => panic!("expected Blocked, got {autre:?}"),
    }
}

#[test]
fn check_obligatoire_sans_preuve_bloque() {
    let c = contrat();
    // Only "tests" is proven; "lint" has no evidence.
    let evs = vec![passe(
        "e1",
        SHA_COURANT,
        "tests",
        &["AC-01", "AC-02", "AC-03"],
    )];
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert_eq!(eval.missing_checks, vec!["lint"]);
    assert!(eval.criteria_uncovered.is_empty());
    match decide(&eval) {
        NextStep::Blocked { reason } => assert!(reason.contains("lint")),
        autre => panic!("expected Blocked, got {autre:?}"),
    }
}

#[test]
fn preuve_failed_renvoie_en_do_meme_si_criteres_couverts_ailleurs() {
    let c = contrat();
    // "lint" has a Passed evidence and a Failed evidence: all criteria covered
    // and all checks Passed somewhere, but a failure to fix.
    let evs = vec![
        passe("e1", SHA_COURANT, "tests", &["AC-01", "AC-02", "AC-03"]),
        passe("e2", SHA_COURANT, "lint", &["AC-03"]),
        echec("e3", SHA_COURANT, "lint", &["AC-03"]),
    ];
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert_eq!(eval.failed_checks, vec!["lint"]);
    assert!(eval.criteria_uncovered.is_empty());
    assert!(eval.missing_checks.is_empty());
    match decide(&eval) {
        NextStep::ReturnToDo { reason } => {
            assert!(!reason.is_empty());
            assert!(reason.contains("lint"));
        }
        autre => panic!("expected ReturnToDo, got {autre:?}"),
    }
}

#[test]
fn ordre_de_priorite_blocked_puis_failed_puis_uncovered_puis_verified() {
    let c = contrat();

    // 1. Blocked takes priority over Failed and Uncovered.
    let eval_blocked = evaluate_mission(
        &c,
        &[echec("e1", SHA_COURANT, "tests", &["AC-01"])],
        SHA_COURANT,
    );
    assert!(!eval_blocked.failed_checks.is_empty());
    assert!(!eval_blocked.criteria_uncovered.is_empty());
    assert!(matches!(decide(&eval_blocked), NextStep::Blocked { .. }));

    // 2. Failed takes priority over Uncovered (checks complete elsewhere).
    let eval_failed = evaluate_mission(
        &c,
        &[
            passe("e1", SHA_COURANT, "tests", &["AC-01"]),
            passe("e2", SHA_COURANT, "lint", &["AC-02"]),
            echec("e3", SHA_COURANT, "tests", &["AC-03"]),
        ],
        SHA_COURANT,
    );
    assert!(eval_failed.missing_checks.is_empty());
    assert!(!eval_failed.failed_checks.is_empty());
    assert_eq!(eval_failed.criteria_uncovered, vec!["AC-03"]);
    assert!(matches!(decide(&eval_failed), NextStep::ReturnToDo { .. }));

    // 3. Uncovered without Failed and without missing check.
    let eval_uncovered = evaluate_mission(
        &c,
        &[
            passe("e1", SHA_COURANT, "tests", &["AC-01", "AC-02"]),
            passe("e2", SHA_COURANT, "lint", &["AC-01"]),
        ],
        SHA_COURANT,
    );
    assert!(eval_uncovered.failed_checks.is_empty());
    assert!(eval_uncovered.missing_checks.is_empty());
    assert_eq!(eval_uncovered.criteria_uncovered, vec!["AC-03"]);
    assert!(matches!(
        decide(&eval_uncovered),
        NextStep::ReturnToDo { .. }
    ));

    // 4. Everything is covered and successful → Verified.
    let eval_ok = evaluate_mission(&c, &preuves_vertes(SHA_COURANT), SHA_COURANT);
    assert_eq!(decide(&eval_ok), NextStep::Verified);
}

#[test]
fn critere_couvert_seulement_par_preuve_failed_est_uncovered_et_failed() {
    let c = contrat();
    // AC-03 appears only in a Failed evidence; "lint" also has a Passed one
    // so as not to trigger Blocked via missing_checks.
    let evs = vec![
        passe("e1", SHA_COURANT, "tests", &["AC-01", "AC-02"]),
        passe("e2", SHA_COURANT, "lint", &["AC-01"]),
        echec("e3", SHA_COURANT, "lint", &["AC-03"]),
    ];
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert_eq!(eval.criteria_covered, vec!["AC-01", "AC-02"]);
    assert_eq!(eval.criteria_uncovered, vec!["AC-03"]);
    assert_eq!(eval.failed_checks, vec!["lint"]);
    assert!(eval.missing_checks.is_empty());
    match decide(&eval) {
        NextStep::ReturnToDo { reason } => assert!(reason.contains("lint")),
        autre => panic!("expected ReturnToDo, got {autre:?}"),
    }
}

#[test]
fn preuve_d_ancienne_revision_de_contrat_est_ignoree() {
    let c = contrat();
    let mut evs = preuves_vertes(SHA_COURANT);
    for ev in &mut evs {
        ev.contract_revision = 1;
    }
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert!(eval.criteria_covered.is_empty());
    assert_eq!(eval.missing_checks, vec!["lint", "tests"]);
    assert_ne!(decide(&eval), NextStep::Verified);

    // Evidence from a different mission is also ignored.
    let mut evs_mission = preuves_vertes(SHA_COURANT);
    for ev in &mut evs_mission {
        ev.mission_id = "m-autre".to_string();
    }
    let eval2 = evaluate_mission(&c, &evs_mission, SHA_COURANT);
    assert!(eval2.criteria_covered.is_empty());
    assert_eq!(eval2.missing_checks, vec!["lint", "tests"]);
}

#[test]
fn listes_triees_et_sans_doublons() {
    let c = contrat();
    let evs = vec![
        // Duplicate criteria and checks in the evidence.
        passe("e1", SHA_COURANT, "tests", &["AC-03", "AC-01", "AC-01"]),
        passe("e2", SHA_COURANT, "tests", &["AC-01"]),
        echec("e3", SHA_COURANT, "lint", &["AC-02"]),
        echec("e4", SHA_COURANT, "lint", &["AC-02"]),
        non_execute("e5", SHA_COURANT, "fmt", &["AC-02"]),
        non_execute("e6", SHA_COURANT, "fmt", &["AC-02"]),
    ];
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert_eq!(eval.criteria_covered, vec!["AC-01", "AC-03"]);
    assert_eq!(eval.criteria_uncovered, vec!["AC-02"]);
    assert_eq!(eval.failed_checks, vec!["lint"]);
    // "lint" (Failed) and "fmt" (NotRun) have evidence: missing = empty.
    assert!(eval.missing_checks.is_empty());
    assert_eq!(eval.not_run_checks, vec!["fmt"]);
    for v in [
        &eval.criteria_covered,
        &eval.criteria_uncovered,
        &eval.missing_checks,
        &eval.not_run_checks,
    ] {
        let mut trie = v.clone();
        trie.sort();
        trie.dedup();
        assert_eq!(v, &trie, "unsorted list or with duplicates: {v:?}");
    }
}

#[test]
fn validate_evidence_accepte_une_preuve_valide() {
    let c = contrat();
    let ev = passe("e1", SHA_COURANT, "tests", &["AC-01"]);
    assert_eq!(validate_evidence(&ev, &c, SHA_COURANT), Ok(()));
}

#[test]
fn validate_evidence_chaque_erreur_et_son_ordre() {
    let c = contrat();
    let valide = passe("e1", SHA_COURANT, "tests", &["AC-01"]);

    let mut ev = valide.clone();
    ev.id = "   ".to_string();
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::EmptyId)
    );

    let mut ev = valide.clone();
    ev.sha = "".to_string();
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::EmptySha)
    );

    let mut ev = valide.clone();
    ev.artifact_ref = " ".to_string();
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::EmptyArtifactRef)
    );

    let mut ev = valide.clone();
    ev.criteria_ids = vec![];
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::EmptyCriteria)
    );

    let mut ev = valide.clone();
    ev.mission_id = "m-autre".to_string();
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::MissionMismatch {
            expected: "m-1".to_string(),
            found: "m-autre".to_string(),
        })
    );

    let mut ev = valide.clone();
    ev.contract_revision = 1;
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::StaleRevision {
            expected: 2,
            found: 1
        })
    );

    let mut ev = valide.clone();
    ev.sha = SHA_ANCIEN.to_string();
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::StaleSha {
            current: SHA_COURANT.to_string(),
            found: SHA_ANCIEN.to_string(),
        })
    );

    let mut ev = valide.clone();
    ev.criteria_ids = vec!["AC-01".to_string(), "AC-99".to_string()];
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::UnknownCriterion("AC-99".to_string()))
    );

    let mut ev = valide.clone();
    ev.check_id = "inconnu".to_string();
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::UnknownCheck("inconnu".to_string()))
    );

    // Priority order: empty fields take precedence over mission/revision/SHA.
    let mut ev = valide.clone();
    ev.id = "".to_string();
    ev.mission_id = "m-autre".to_string();
    ev.contract_revision = 1;
    ev.sha = SHA_ANCIEN.to_string();
    ev.check_id = "inconnu".to_string();
    assert_eq!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::EmptyId)
    );

    // Then mission before revision, revision before SHA, unknowns after SHA.
    let mut ev = valide.clone();
    ev.mission_id = "m-autre".to_string();
    ev.contract_revision = 1;
    assert!(matches!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::MissionMismatch { .. })
    ));

    let mut ev = valide.clone();
    ev.contract_revision = 1;
    ev.sha = SHA_ANCIEN.to_string();
    assert!(matches!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::StaleRevision { .. })
    ));

    let mut ev = valide.clone();
    ev.sha = SHA_ANCIEN.to_string();
    ev.check_id = "inconnu".to_string();
    assert!(matches!(
        validate_evidence(&ev, &c, SHA_COURANT),
        Err(EvidenceError::StaleSha { .. })
    ));
}

#[test]
fn evidence_is_current_verifie_mission_revision_et_sha() {
    let c = contrat();
    let ev = passe("e1", SHA_COURANT, "tests", &["AC-01"]);
    assert!(evidence_is_current(&ev, &c, SHA_COURANT));
    assert!(!evidence_is_current(&ev, &c, SHA_ANCIEN));

    let mut mauvais_sha = ev.clone();
    mauvais_sha.sha = SHA_ANCIEN.to_string();
    assert!(!evidence_is_current(&mauvais_sha, &c, SHA_COURANT));

    let mut vieille_rev = ev.clone();
    vieille_rev.contract_revision = 1;
    assert!(!evidence_is_current(&vieille_rev, &c, SHA_COURANT));

    let mut autre_mission = ev.clone();
    autre_mission.mission_id = "m-2".to_string();
    assert!(!evidence_is_current(&autre_mission, &c, SHA_COURANT));
}

#[test]
fn decide_ne_renvoie_jamais_return_to_itemize_ni_return_to_ask() {
    let c = contrat();
    let scenarios: Vec<Vec<Evidence>> = vec![
        vec![],
        preuves_vertes(SHA_COURANT),
        preuves_vertes(SHA_ANCIEN),
        vec![passe("e1", SHA_COURANT, "tests", &["AC-01"])],
        vec![echec("e1", SHA_COURANT, "tests", &["AC-01"])],
        vec![non_execute("e1", SHA_COURANT, "tests", &["AC-01"])],
    ];
    for evs in scenarios {
        let eval = evaluate_mission(&c, &evs, SHA_COURANT);
        let step = decide(&eval);
        assert!(
            !matches!(
                step,
                NextStep::ReturnToItemize { .. } | NextStep::ReturnToAsk { .. }
            ),
            "decide must never return Itemize/Ask, got {step:?}"
        );
        if let NextStep::Blocked { reason } | NextStep::ReturnToDo { reason } = &step {
            assert!(!reason.is_empty(), "empty reason for {step:?}");
        }
    }
}

#[test]
fn check_failed_sans_passed_renvoie_en_do_pas_en_blocage() {
    // Semantic regression: a required check whose ONLY current evidence
    // is Failed must not be classified "missing" (otherwise decide
    // would return Blocked instead of ReturnToDo, contrary to "Code failure
    // → return to Do").
    let c = contrat();
    let evs = vec![
        passe("e1", SHA_COURANT, "tests", &["AC-01", "AC-02", "AC-03"]),
        echec("e2", SHA_COURANT, "lint", &["AC-03"]),
    ];
    let eval = evaluate_mission(&c, &evs, SHA_COURANT);
    assert_eq!(eval.failed_checks, vec!["lint"]);
    assert!(eval.missing_checks.is_empty());
    match decide(&eval) {
        NextStep::ReturnToDo { reason } => assert!(reason.contains("lint")),
        autre => panic!("expected ReturnToDo, got {autre:?}"),
    }
}
