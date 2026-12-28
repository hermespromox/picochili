//! Vérification : validité des preuves vs contrat/SHA courant, évaluation
//! d'une mission, table de décision déterministe (§3 V « Décision déterministe »
//! et §7 recette).

use std::collections::BTreeSet;

use crate::model::{CheckResult, Contract, CriteriaId, Evidence};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceError {
    MissionMismatch { expected: String, found: String },
    EmptyId,
    EmptySha,
    EmptyArtifactRef,
    EmptyCriteria,
    StaleRevision { expected: u32, found: u32 },
    StaleSha { current: String, found: String },
    UnknownCriterion(CriteriaId),
    UnknownCheck(String),
}

impl std::fmt::Display for EvidenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for EvidenceError {}

/// Valide une preuve contre le contrat et le SHA du candidat courant.
///
/// Ordre de détection documenté (déterministe, première erreur renvoyée) :
/// 1. `EmptyId` (identifiant vide ou blanc) ;
/// 2. `EmptySha` (SHA vide ou blanc) ;
/// 3. `EmptyArtifactRef` (référence d'artefact vide ou blanche) ;
/// 4. `EmptyCriteria` (aucun critère référencé) ;
/// 5. `MissionMismatch` (mission de la preuve ≠ mission du contrat) ;
/// 6. `StaleRevision` (révision de contrat ≠ révision du contrat) ;
/// 7. `StaleSha` (SHA de la preuve ≠ SHA courant) ;
/// 8. `UnknownCriterion` (premier critère inconnu du contrat, dans l'ordre de
///    `criteria_ids`) ;
/// 9. `UnknownCheck` (check_id absent des `required_checks` du contrat).
pub fn validate_evidence(
    ev: &Evidence,
    contract: &Contract,
    current_sha: &str,
) -> Result<(), EvidenceError> {
    if ev.id.trim().is_empty() {
        return Err(EvidenceError::EmptyId);
    }
    if ev.sha.trim().is_empty() {
        return Err(EvidenceError::EmptySha);
    }
    if ev.artifact_ref.trim().is_empty() {
        return Err(EvidenceError::EmptyArtifactRef);
    }
    if ev.criteria_ids.is_empty() {
        return Err(EvidenceError::EmptyCriteria);
    }
    if ev.mission_id != contract.mission_id {
        return Err(EvidenceError::MissionMismatch {
            expected: contract.mission_id.clone(),
            found: ev.mission_id.clone(),
        });
    }
    if ev.contract_revision != contract.revision {
        return Err(EvidenceError::StaleRevision {
            expected: contract.revision,
            found: ev.contract_revision,
        });
    }
    if ev.sha != current_sha {
        return Err(EvidenceError::StaleSha {
            current: current_sha.to_string(),
            found: ev.sha.clone(),
        });
    }
    for cid in &ev.criteria_ids {
        if !contract.criteria.iter().any(|c| &c.id == cid) {
            return Err(EvidenceError::UnknownCriterion(cid.clone()));
        }
    }
    if !contract.required_checks.iter().any(|c| c.id == ev.check_id) {
        return Err(EvidenceError::UnknownCheck(ev.check_id.clone()));
    }
    Ok(())
}

/// Vrai si la preuve porte sur (mission, révision de contrat, SHA) courants.
/// Sert à invalider les preuves d'un ancien candidat sans les jeter du journal.
pub fn evidence_is_current(ev: &Evidence, contract: &Contract, current_sha: &str) -> bool {
    ev.mission_id == contract.mission_id
        && ev.contract_revision == contract.revision
        && ev.sha == current_sha
}

/// Résultat de l'évaluation de la mission sur le candidat courant. Tous les
/// vecteurs sont triés et sans doublons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub candidate_sha: String,
    pub contract_revision: u32,
    /// Critères du contrat couverts par au moins une preuve Passed courante.
    pub criteria_covered: Vec<CriteriaId>,
    /// Critères du contrat sans preuve Passed courante.
    pub criteria_uncovered: Vec<CriteriaId>,
    /// check_id ayant au moins une preuve Failed courante.
    pub failed_checks: Vec<String>,
    /// required_checks du contrat n'ayant AUCUNE preuve courante (ni Passed,
    /// ni Failed, ni NotRun). Un check Failed n'est donc PAS missing : il
    /// renvoie en Do (échec de code), pas en Blocage.
    pub missing_checks: Vec<String>,
    /// check_id ayant une preuve NotRun courante (contrôle indisponible).
    pub not_run_checks: Vec<String>,
}

/// La décision que le moteur peut déduire de l'évaluation seule. Les retours
/// ReturnToItemize / ReturnToAsk sont des décisions d'orchestration/planner
/// (pas déductibles des preuves) ; `decide` ne les produit pas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextStep {
    ReturnToDo { reason: String },
    ReturnToItemize { reason: String },
    ReturnToAsk { reason: String },
    Blocked { reason: String },
    Verified,
}

/// Évalue une mission : seules les preuves *courantes* (même mission, même
/// révision de contrat, même SHA) comptent. Une preuve d'un ancien SHA ou
/// d'une ancienne révision est ignorée (elle ne fait pas échouer, elle ne
/// compte pas).
pub fn evaluate_mission(
    contract: &Contract,
    evidences: &[Evidence],
    current_sha: &str,
) -> Evaluation {
    let mut criteria_covered: BTreeSet<CriteriaId> = BTreeSet::new();
    let mut failed_checks: BTreeSet<String> = BTreeSet::new();
    let mut not_run_checks: BTreeSet<String> = BTreeSet::new();
    let mut passed_checks: BTreeSet<String> = BTreeSet::new();
    let mut seen_checks: BTreeSet<String> = BTreeSet::new();

    for ev in evidences {
        if !evidence_is_current(ev, contract, current_sha) {
            continue;
        }
        seen_checks.insert(ev.check_id.clone());
        match &ev.result {
            CheckResult::Passed => {
                passed_checks.insert(ev.check_id.clone());
                for cid in &ev.criteria_ids {
                    if contract.criteria.iter().any(|c| &c.id == cid) {
                        criteria_covered.insert(cid.clone());
                    }
                }
            }
            CheckResult::Failed { .. } => {
                failed_checks.insert(ev.check_id.clone());
            }
            CheckResult::NotRun { .. } => {
                not_run_checks.insert(ev.check_id.clone());
            }
        }
    }

    let criteria_all: BTreeSet<CriteriaId> =
        contract.criteria.iter().map(|c| c.id.clone()).collect();
    let criteria_uncovered: Vec<CriteriaId> = criteria_all
        .iter()
        .filter(|cid| !criteria_covered.contains(*cid))
        .cloned()
        .collect();
    let criteria_covered: Vec<CriteriaId> = criteria_covered.into_iter().collect();

    let mut missing_checks: BTreeSet<String> = BTreeSet::new();
    for rc in &contract.required_checks {
        if !seen_checks.contains(&rc.id) {
            missing_checks.insert(rc.id.clone());
        }
    }
    let _ = passed_checks;

    Evaluation {
        candidate_sha: current_sha.to_string(),
        contract_revision: contract.revision,
        criteria_covered,
        criteria_uncovered,
        failed_checks: failed_checks.into_iter().collect(),
        missing_checks: missing_checks.into_iter().collect(),
        not_run_checks: not_run_checks.into_iter().collect(),
    }
}

/// Table de décision déterministe (spec §3 V), ordre de priorité strict :
/// 1. contrôle obligatoire manquant ou non exécuté (NotRun) → Blocked ;
/// 2. sinon au moins une preuve Failed courante → ReturnToDo ;
/// 3. sinon au moins un critère non couvert → ReturnToDo ;
/// 4. sinon → Verified.
///
/// Ne produit jamais ReturnToItemize ni ReturnToAsk.
pub fn decide(evaluation: &Evaluation) -> NextStep {
    if !evaluation.missing_checks.is_empty() || !evaluation.not_run_checks.is_empty() {
        let mut detail = Vec::new();
        if !evaluation.missing_checks.is_empty() {
            detail.push(format!(
                "contrôles obligatoires sans preuve Passed: {}",
                evaluation.missing_checks.join(", ")
            ));
        }
        if !evaluation.not_run_checks.is_empty() {
            detail.push(format!(
                "contrôles non exécutés (NotRun): {}",
                evaluation.not_run_checks.join(", ")
            ));
        }
        return NextStep::Blocked {
            reason: detail.join(" ; "),
        };
    }
    if !evaluation.failed_checks.is_empty() {
        return NextStep::ReturnToDo {
            reason: format!(
                "preuve(s) Failed sur le candidat courant: {}",
                evaluation.failed_checks.join(", ")
            ),
        };
    }
    if !evaluation.criteria_uncovered.is_empty() {
        return NextStep::ReturnToDo {
            reason: format!(
                "critère(s) non couvert(s) par une preuve Passed courante: {}",
                evaluation.criteria_uncovered.join(", ")
            ),
        };
    }
    NextStep::Verified
}