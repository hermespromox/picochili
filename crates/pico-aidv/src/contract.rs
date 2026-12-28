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
///
/// Ordre de priorité des vérifications (déterministe) :
/// 1. `revision >= 1` → `InvalidRevision` ;
/// 2. `mission_id` non vide (après `trim`) → `MissionMismatch` (seule variante
///    dédiée à la mission dans `ContractError`) ;
/// 3. `goal` non vide (après `trim`) → `EmptyGoal` ;
/// 4. `criteria` non vide → `EmptyCriteria` ;
/// 5. pour chaque critère, dans l'ordre : format `AC-` + chiffres ASCII →
///    `InvalidCriterionId`, puis unicité de l'identifiant →
///    `DuplicateCriterionId` ;
/// 6. `required_checks` non vide → `EmptyChecks` ;
/// 7. pour chaque contrôle, dans l'ordre : identifiant non vide et unique →
///    `DuplicateCheckId` ;
/// 8. pour chaque décision, dans l'ordre : identifiant unique →
///    `DuplicateDecisionId`.
pub fn validate_contract(contract: &Contract) -> Result<(), ContractError> {
    if contract.revision < 1 {
        return Err(ContractError::InvalidRevision(contract.revision));
    }
    if contract.mission_id.trim().is_empty() {
        return Err(ContractError::MissionMismatch {
            expected: "mission_id non vide".to_string(),
            found: contract.mission_id.clone(),
        });
    }
    if contract.goal.trim().is_empty() {
        return Err(ContractError::EmptyGoal);
    }
    if contract.criteria.is_empty() {
        return Err(ContractError::EmptyCriteria);
    }
    let mut seen_criteria: Vec<&str> = Vec::with_capacity(contract.criteria.len());
    for criterion in &contract.criteria {
        validate_criterion_id(&criterion.id)?;
        if seen_criteria.contains(&criterion.id.as_str()) {
            return Err(ContractError::DuplicateCriterionId(criterion.id.clone()));
        }
        seen_criteria.push(criterion.id.as_str());
    }
    if contract.required_checks.is_empty() {
        return Err(ContractError::EmptyChecks);
    }
    let mut seen_checks: Vec<&str> = Vec::with_capacity(contract.required_checks.len());
    for check in &contract.required_checks {
        if check.id.trim().is_empty() || seen_checks.contains(&check.id.as_str()) {
            return Err(ContractError::DuplicateCheckId(check.id.clone()));
        }
        seen_checks.push(check.id.as_str());
    }
    let mut seen_decisions: Vec<&str> = Vec::with_capacity(contract.decisions.len());
    for decision in &contract.decisions {
        if seen_decisions.contains(&decision.id.as_str()) {
            return Err(ContractError::DuplicateDecisionId(decision.id.clone()));
        }
        seen_decisions.push(decision.id.as_str());
    }
    Ok(())
}

/// Valide la forme d'un identifiant de critère : `AC-` + chiffres uniquement.
///
/// Le préfixe est strictement `AC-` (majuscules, tiret ASCII) et la suite doit
/// comporter au moins un chiffre ASCII (`0`..=`9`). Tout autre caractère
/// (lettre, espace, tiret supplémentaire, chiffre non ASCII comme `０`) est
/// refusé.
pub fn validate_criterion_id(id: &str) -> Result<(), ContractError> {
    match id.strip_prefix("AC-") {
        Some(rest) if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) => Ok(()),
        _ => Err(ContractError::InvalidCriterionId(id.to_string())),
    }
}

/// Construit la révision 1 d'un contrat (état initial d'Ask).
///
/// Le contenu fourni est conservé tel quel (aucune normalisation) puis validé
/// avec `validate_contract`.
pub fn new_contract(
    mission_id: &str,
    goal: &str,
    decisions: Vec<Decision>,
    exclusions: Vec<String>,
    assumptions: Vec<String>,
    criteria: Vec<Criterion>,
    required_checks: Vec<RequiredCheck>,
) -> Result<Contract, ContractError> {
    let contract = Contract {
        mission_id: mission_id.to_string(),
        revision: 1,
        goal: goal.to_string(),
        decisions,
        exclusions,
        assumptions,
        criteria,
        required_checks,
    };
    validate_contract(&contract)?;
    Ok(contract)
}

/// Produit la révision suivante du contrat (revision + 1), en remplaçant
/// intégralement le contenu fourni. Erreur si mission_id diffère ou si la
/// révision amorcée n'est pas `base.revision + 1` (paramètre optionnel : la
/// fonction doit simplement retourner revision = base.revision + 1 après
/// validation du nouveau contenu).
///
/// Ici le `mission_id` est repris de `base` (aucune possibilité de divergence),
/// et le dépassement de `u32::MAX` est refusé sans panique via
/// `checked_add` (`InvalidRevision`).
pub fn revise_contract(
    base: &Contract,
    goal: &str,
    decisions: Vec<Decision>,
    exclusions: Vec<String>,
    assumptions: Vec<String>,
    criteria: Vec<Criterion>,
    required_checks: Vec<RequiredCheck>,
) -> Result<Contract, ContractError> {
    let next_revision = base
        .revision
        .checked_add(1)
        .ok_or(ContractError::InvalidRevision(base.revision))?;
    let contract = Contract {
        mission_id: base.mission_id.clone(),
        revision: next_revision,
        goal: goal.to_string(),
        decisions,
        exclusions,
        assumptions,
        criteria,
        required_checks,
    };
    validate_contract(&contract)?;
    Ok(contract)
}