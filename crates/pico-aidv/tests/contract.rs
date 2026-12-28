//! Tests du contrat versionné AIDV (règles §3 A et §5).

use pico_aidv::contract::{
    new_contract, revise_contract, validate_contract, validate_criterion_id, ContractError,
};
use pico_aidv::model::{Contract, Criterion, Decision, RequiredCheck};

fn decision(id: &str, text: &str) -> Decision {
    Decision {
        id: id.to_string(),
        text: text.to_string(),
    }
}

fn criterion(id: &str, text: &str) -> Criterion {
    Criterion {
        id: id.to_string(),
        text: text.to_string(),
    }
}

fn check(id: &str, description: &str) -> RequiredCheck {
    RequiredCheck {
        id: id.to_string(),
        description: description.to_string(),
        command: Some("cargo test".to_string()),
    }
}

fn base_contract() -> Contract {
    new_contract(
        "M17",
        "Exporter tous les résultats filtrés en CSV",
        vec![decision("D-01", "Séparateur point-virgule")],
        vec!["Ne pas changer le tri de la liste".to_string()],
        vec!["La page par défaut est 50".to_string()],
        vec![criterion("AC-01", "51 lignes de données distinctes")],
        vec![check("qualite", "cargo test passe")],
    )
    .expect("contrat de base valide")
}

#[test]
fn nouveau_contrat_nominal() {
    let c = new_contract(
        "M17",
        "Exporter tous les résultats filtrés en CSV",
        vec![decision("D-01", "Séparateur point-virgule")],
        vec!["exclusion".to_string()],
        vec!["hypothèse".to_string()],
        vec![
            criterion("AC-01", "51 lignes de données distinctes"),
            criterion("AC-02", "BOM UTF-8"),
        ],
        vec![check("qualite", "cargo test passe")],
    )
    .expect("contrat valide");

    assert_eq!(c.mission_id, "M17");
    assert_eq!(c.revision, 1);
    assert_eq!(c.goal, "Exporter tous les résultats filtrés en CSV");
    assert_eq!(c.decisions.len(), 1);
    assert_eq!(c.decisions[0], decision("D-01", "Séparateur point-virgule"));
    assert_eq!(c.exclusions, vec!["exclusion".to_string()]);
    assert_eq!(c.assumptions, vec!["hypothèse".to_string()]);
    assert_eq!(c.criteria.len(), 2);
    assert_eq!(c.criteria[0].id, "AC-01");
    assert_eq!(c.criteria[1].id, "AC-02");
    assert_eq!(c.required_checks.len(), 1);
    assert_eq!(c.required_checks[0].id, "qualite");
    assert_eq!(validate_contract(&c), Ok(()));
}

#[test]
fn revise_remplace_le_contenu_et_incremente_la_revision() {
    let base = base_contract();
    assert_eq!(base.revision, 1);

    let revise = revise_contract(
        &base,
        "Nouvel objectif",
        vec![decision("D-02", "Nouvelle décision")],
        vec![],
        vec!["Nouvelle hypothèse".to_string()],
        vec![criterion("AC-07", "Nouveau critère")],
        vec![check("lints", "cargo clippy passe")],
    )
    .expect("révision valide");

    assert_eq!(revise.revision, 2);
    assert_eq!(revise.mission_id, base.mission_id);
    assert_eq!(revise.goal, "Nouvel objectif");
    assert_eq!(revise.decisions, vec![decision("D-02", "Nouvelle décision")]);
    assert!(revise.exclusions.is_empty());
    assert_eq!(revise.assumptions, vec!["Nouvelle hypothèse".to_string()]);
    assert_eq!(revise.criteria, vec![criterion("AC-07", "Nouveau critère")]);
    assert_eq!(revise.required_checks.len(), 1);
    assert_eq!(revise.required_checks[0].id, "lints");
    assert_eq!(validate_contract(&revise), Ok(()));
}

#[test]
fn ascendance_des_revisions_deux_puis_trois() {
    let rev1 = base_contract();
    let rev2 = revise_contract(
        &rev1,
        base_goal(),
        vec![decision("D-01", "décision")],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("qualite", "contrôle")],
    )
    .expect("révision 2 valide");
    assert_eq!(rev2.revision, 2);

    let rev3 = revise_contract(
        &rev2,
        base_goal(),
        vec![decision("D-01", "décision")],
        vec![],
        vec![],
        vec![criterion("AC-02", "critère évolué")],
        vec![check("qualite", "contrôle")],
    )
    .expect("révision 3 valide");
    assert_eq!(rev3.revision, 3);
    assert_eq!(rev3.mission_id, rev1.mission_id);
    assert_eq!(rev3.criteria[0].id, "AC-02");
}

fn base_goal() -> &'static str {
    "Objectif stable"
}

#[test]
fn objectif_vide_ou_espaces_refuse() {
    let result = new_contract(
        "M17",
        "",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("qualite", "contrôle")],
    );
    assert_eq!(result, Err(ContractError::EmptyGoal));

    let result = new_contract(
        "M17",
        "   \t\n ",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("qualite", "contrôle")],
    );
    assert_eq!(result, Err(ContractError::EmptyGoal));
}

#[test]
fn criteres_vides_refuses() {
    let result = new_contract(
        "M17",
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![],
        vec![check("qualite", "contrôle")],
    );
    assert_eq!(result, Err(ContractError::EmptyCriteria));
}

#[test]
fn controles_vides_refuses() {
    let result = new_contract(
        "M17",
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![],
    );
    assert_eq!(result, Err(ContractError::EmptyChecks));
}

#[test]
fn critere_duplique_refuse() {
    let result = new_contract(
        "M17",
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![
            criterion("AC-01", "premier"),
            criterion("AC-01", "second"),
        ],
        vec![check("qualite", "contrôle")],
    );
    assert_eq!(
        result,
        Err(ContractError::DuplicateCriterionId("AC-01".to_string()))
    );
}

#[test]
fn identifiants_de_critere_invalides_refuses() {
    let invalides = [
        ("AC-", "préfixe sans chiffre"),
        ("ac-01", "préfixe minuscule"),
        ("AC-01x", "suffixe non numérique"),
        ("", "vide"),
        ("AC 01", "espace au lieu du tiret"),
        ("AC-０1", "chiffre non ASCII"),
    ];
    for (id, _cas) in invalides {
        let result = new_contract(
            "M17",
            "Objectif",
            vec![],
            vec![],
            vec![],
            vec![criterion(id, "critère")],
            vec![check("qualite", "contrôle")],
        );
        assert_eq!(
            result,
            Err(ContractError::InvalidCriterionId(id.to_string())),
            "identifiant attendu invalide: {id:?}"
        );
    }
}

#[test]
fn revision_zero_refusee() {
    let mut contrat = base_contract();
    contrat.revision = 0;
    assert_eq!(
        validate_contract(&contrat),
        Err(ContractError::InvalidRevision(0))
    );
}

#[test]
fn check_id_duplique_ou_vide_refuse() {
    let duplique = new_contract(
        "M17",
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("qualite", "premier"), check("qualite", "second")],
    );
    assert_eq!(
        duplique,
        Err(ContractError::DuplicateCheckId("qualite".to_string()))
    );

    let vide = new_contract(
        "M17",
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("", "contrôle sans identifiant")],
    );
    assert_eq!(vide, Err(ContractError::DuplicateCheckId(String::new())));

    let espaces = new_contract(
        "M17",
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("   ", "contrôle sans identifiant")],
    );
    assert_eq!(
        espaces,
        Err(ContractError::DuplicateCheckId("   ".to_string()))
    );
}

#[test]
fn decision_id_duplique_refuse() {
    let result = new_contract(
        "M17",
        "Objectif",
        vec![
            decision("D-01", "première"),
            decision("D-01", "seconde"),
        ],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("qualite", "contrôle")],
    );
    assert_eq!(
        result,
        Err(ContractError::DuplicateDecisionId("D-01".to_string()))
    );
}

#[test]
fn validate_criterion_id_cas_valides_et_invalides() {
    for valide in ["AC-01", "AC-1", "AC-123456", "AC-000"] {
        assert_eq!(
            validate_criterion_id(valide),
            Ok(()),
            "identifiant attendu valide: {valide:?}"
        );
    }
    for invalide in [
        "AC-",
        "ac-01",
        "AC-01x",
        "",
        "AC 01",
        "AC-０1",
        "AC-01 ",
        " AC-01",
        "AC-01-02",
        "AC-١٢",
        "XC-01",
        "AC_01",
        "AC‑01",
    ] {
        assert_eq!(
            validate_criterion_id(invalide),
            Err(ContractError::InvalidCriterionId(invalide.to_string())),
            "identifiant attendu invalide: {invalide:?}"
        );
    }
}

#[test]
fn exclusions_vides_acceptees() {
    let result = new_contract(
        "M17",
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("qualite", "contrôle")],
    );
    let contrat = result.expect("les listes vides de décisions/exclusions/hypothèses sont acceptées");
    assert!(contrat.exclusions.is_empty());
    assert!(contrat.decisions.is_empty());
    assert!(contrat.assumptions.is_empty());

    // Les mêmes listes vides restent acceptées lors d'une révision.
    let revise = revise_contract(
        &contrat,
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-02", "critère")],
        vec![check("qualite", "contrôle")],
    )
    .expect("révision avec exclusions vides acceptée");
    assert!(revise.exclusions.is_empty());
    assert_eq!(revise.revision, 2);
}

#[test]
fn mission_id_vide_refuse() {
    let result = new_contract(
        "",
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("qualite", "contrôle")],
    );
    assert_eq!(
        result,
        Err(ContractError::MissionMismatch {
            expected: "mission_id non vide".to_string(),
            found: String::new(),
        })
    );
}

#[test]
fn priorite_des_erreurs_de_validation() {
    // revision prioritaire sur goal vide.
    let mut contrat = base_contract();
    contrat.revision = 0;
    contrat.goal = String::new();
    assert_eq!(
        validate_contract(&contrat),
        Err(ContractError::InvalidRevision(0))
    );

    // goal prioritaire sur criteria vide.
    let mut contrat = base_contract();
    contrat.goal = "  ".to_string();
    contrat.criteria.clear();
    assert_eq!(validate_contract(&contrat), Err(ContractError::EmptyGoal));

    // criteria vide prioritaire sur checks vide.
    let mut contrat = base_contract();
    contrat.criteria.clear();
    contrat.required_checks.clear();
    assert_eq!(validate_contract(&contrat), Err(ContractError::EmptyCriteria));

    // format de critère prioritaire sur doublon.
    let mut contrat = base_contract();
    contrat.criteria = vec![criterion("AC-", "a"), criterion("AC-", "b")];
    assert_eq!(
        validate_contract(&contrat),
        Err(ContractError::InvalidCriterionId("AC-".to_string()))
    );
}

#[test]
fn revise_refuse_un_contenu_invalide() {
    let base = base_contract();
    let result = revise_contract(
        &base,
        "   ",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![check("qualite", "contrôle")],
    );
    assert_eq!(result, Err(ContractError::EmptyGoal));

    let result = revise_contract(
        &base,
        "Objectif",
        vec![],
        vec![],
        vec![],
        vec![criterion("AC-01", "critère")],
        vec![],
    );
    assert_eq!(result, Err(ContractError::EmptyChecks));
}