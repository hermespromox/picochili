//! Vérification : validité des preuves vs contrat/SHA courant, évaluation
//! d'une mission, table de décision déterministe (§3 V « Décision déterministe »
//! et §7 recette).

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
/// Échoue si l'identifiant/le sha/la référence d'artefact est vide, si le
/// critère ou le check est inconnu, si la révision de contrat est périmée ou
/// si le SHA n'est pas le SHA courant.
pub fn validate_evidence(
    _ev: &Evidence,
    _contract: &Contract,
    _current_sha: &str,
) -> Result<(), EvidenceError> {
    todo!("implémenter par le sous-agent vérification")
}

/// Vrai si la preuve porte sur (mission, révision de contrat, SHA) courants.
/// Sert à invalider les preuves d'un ancien candidat sans les jeter du journal.
pub fn evidence_is_current(_ev: &Evidence, _contract: &Contract, _current_sha: &str) -> bool {
    todo!("implémenter par le sous-agent vérification")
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
    /// required_checks du contrat n'ayant aucune preuve Passed courante.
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
    _contract: &Contract,
    _evidences: &[Evidence],
    _current_sha: &str,
) -> Evaluation {
    todo!("implémenter par le sous-agent vérification")
}

/// Table de décision déterministe (spec §3 V) :
/// 1. contrôle obligatoire manquant ou non exécuté (NotRun) → Blocked
/// 2. sinon au moins une preuve Failed courante → ReturnToDo
/// 3. sinon au moins un critère non couvert → ReturnToDo
/// 4. sinon → Verified
pub fn decide(_evaluation: &Evaluation) -> NextStep {
    todo!("implémenter par le sous-agent vérification")
}