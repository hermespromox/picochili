//! Contrat versionné produit par Ask (§3 A : objectif, décisions,
//! hypothèses, exclusions, critères observables AC-XX, contrôles obligatoires).
//!
//! Règles :
//! - `goal` non vide ;
//! - au moins un critère et au moins un contrôle obligatoire ;
//! - identifiants de critère uniques, au format `AC-` suivi d'au moins un
//!   chiffre (ex. `AC-01`) ;
//! - identifiants de contrôle uniques et non vides ;
//! - identifiants de décision uniques ;
//! - `revision` >= 1 ; toute révision est strictement croissante (gérée à la
//!   construction/révision, jamais de retour arrière).

use crate::model::{Contract, Criterion, Decision, RequiredCheck};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractError {
    EmptyGoal,
    EmptyCriteria,
    EmptyChecks,
    DuplicateCriterionId(String),
    InvalidCriterionId(String),
    DuplicateCheckId(String),
    DuplicateDecisionId(String),
    InvalidRevision(u32),
    MissionMismatch { expected: String, found: String },
}

impl std::fmt::Display for ContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for ContractError {}

/// Valide un contrat complet (rev ≥ 1 comprise).
pub fn validate_contract(_contract: &Contract) -> Result<(), ContractError> {
    todo!("implémenter par le sous-agent contrat")
}

/// Valide la forme d'un identifiant de critère : `AC-` + chiffres uniquement.
pub fn validate_criterion_id(_id: &str) -> Result<(), ContractError> {
    todo!("implémenter par le sous-agent contrat")
}

/// Construit la révision 1 d'un contrat (état initial d'Ask).
pub fn new_contract(
    _mission_id: &str,
    _goal: &str,
    _decisions: Vec<Decision>,
    _exclusions: Vec<String>,
    _assumptions: Vec<String>,
    _criteria: Vec<Criterion>,
    _required_checks: Vec<RequiredCheck>,
) -> Result<Contract, ContractError> {
    todo!("implémenter par le sous-agent contrat")
}

/// Produit la révision suivante du contrat (revision + 1), en remplaçant
/// intégralement le contenu fourni. Erreur si mission_id diffère ou si la
/// révision amorcée n'est pas `base.revision + 1` (paramètre optionnel :
/// la fonction doit simplement retourner revision = base.revision + 1 après
/// validation du nouveau contenu).
pub fn revise_contract(
    _base: &Contract,
    _goal: &str,
    _decisions: Vec<Decision>,
    _exclusions: Vec<String>,
    _assumptions: Vec<String>,
    _criteria: Vec<Criterion>,
    _required_checks: Vec<RequiredCheck>,
) -> Result<Contract, ContractError> {
    todo!("implémenter par le sous-agent contrat")
}