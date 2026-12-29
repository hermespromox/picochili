//! Versioned contract produced by Ask (§3 A: goal, decisions, assumptions,
//! exclusions, observable criteria AC-XX, required checks).
//!
//! Rules:
//! - non-empty `goal`;
//! - at least one criterion and at least one required check;
//! - unique criterion identifiers, formatted as `AC-` followed by at least one
//!   digit (e.g. `AC-01`);
//! - unique and non-empty check identifiers;
//! - unique decision identifiers;
//! - `revision` >= 1; every revision strictly increases (handled at
//!   construction/revision, never backwards).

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

/// Validates a complete contract (rev ≥ 1 included).
///
/// Check priority order (deterministic):
/// 1. `revision >= 1` → `InvalidRevision`;
/// 2. non-empty `mission_id` (after `trim`) → `MissionMismatch` (the only
///    mission-specific variant in `ContractError`);
/// 3. non-empty `goal` (after `trim`) → `EmptyGoal`;
/// 4. non-empty `criteria` → `EmptyCriteria`;
/// 5. for each criterion, in order: `AC-` + ASCII digits format →
///    `InvalidCriterionId`, then identifier uniqueness →
///    `DuplicateCriterionId`;
/// 6. non-empty `required_checks` → `EmptyChecks`;
/// 7. for each check, in order: non-empty and unique identifier →
///    `DuplicateCheckId`;
/// 8. for each decision, in order: unique identifier →
///    `DuplicateDecisionId`.
pub fn validate_contract(contract: &Contract) -> Result<(), ContractError> {
    if contract.revision < 1 {
        return Err(ContractError::InvalidRevision(contract.revision));
    }
    if contract.mission_id.trim().is_empty() {
        return Err(ContractError::MissionMismatch {
            expected: "non-empty mission_id".to_string(),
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

/// Validates the shape of a criterion identifier: `AC-` + digits only.
///
/// The prefix is strictly `AC-` (uppercase, ASCII hyphen) and the remainder
/// must contain at least one ASCII digit (`0`..=`9`). Any other character
/// (letter, space, extra hyphen, non-ASCII digit such as `０`) is rejected.
pub fn validate_criterion_id(id: &str) -> Result<(), ContractError> {
    match id.strip_prefix("AC-") {
        Some(rest) if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) => Ok(()),
        _ => Err(ContractError::InvalidCriterionId(id.to_string())),
    }
}

/// Builds revision 1 of a contract (Ask's initial state).
///
/// The supplied content is kept as-is (no normalization) then validated with
/// `validate_contract`.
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

/// Produces the next contract revision (revision + 1), completely replacing
/// the supplied content. Error if mission_id differs or if the started
/// revision is not `base.revision + 1` (optional parameter: the function
/// must simply return revision = base.revision + 1 after validating the new
/// content).
///
/// Here `mission_id` is taken from `base` (no possibility of divergence),
/// and overflowing `u32::MAX` is rejected without panic via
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
