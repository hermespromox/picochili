//! Verification: evidence validity vs current contract/SHA, mission
//! evaluation, deterministic decision table (§3 V "Deterministic decision"
//! and §7 acceptance).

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

/// Validates evidence against the contract and the current candidate SHA.
///
/// Documented detection order (deterministic, first error returned):
/// 1. `EmptyId` (empty or blank identifier);
/// 2. `EmptySha` (empty or blank SHA);
/// 3. `EmptyArtifactRef` (empty or blank artifact reference);
/// 4. `EmptyCriteria` (no referenced criterion);
/// 5. `MissionMismatch` (evidence mission ≠ contract mission);
/// 6. `StaleRevision` (evidence contract revision ≠ contract revision);
/// 7. `StaleSha` (evidence SHA ≠ current SHA);
/// 8. `UnknownCriterion` (first criterion unknown to the contract, in
///    `criteria_ids` order);
/// 9. `UnknownCheck` (check_id absent from the contract's `required_checks`).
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

/// True if the evidence targets the current (mission, contract revision, SHA).
/// Used to invalidate old-candidate evidence without discarding it from the journal.
pub fn evidence_is_current(ev: &Evidence, contract: &Contract, current_sha: &str) -> bool {
    ev.mission_id == contract.mission_id
        && ev.contract_revision == contract.revision
        && ev.sha == current_sha
}

/// Result of the mission evaluation on the current candidate. All
/// vectors are sorted and deduplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub candidate_sha: String,
    pub contract_revision: u32,
    /// Contract criteria covered by at least one current Passed evidence.
    pub criteria_covered: Vec<CriteriaId>,
    /// Contract criteria without current Passed evidence.
    pub criteria_uncovered: Vec<CriteriaId>,
    /// check_ids having at least one current Failed evidence.
    pub failed_checks: Vec<String>,
    /// Contract required_checks having NO current evidence (neither Passed,
    /// nor Failed, nor NotRun). A Failed check is therefore NOT missing: it
    /// returns to Do (code failure), not to Blocked.
    pub missing_checks: Vec<String>,
    /// check_ids having a current NotRun evidence (check unavailable).
    pub not_run_checks: Vec<String>,
}

/// The decision the engine can infer from the evaluation alone. The
/// ReturnToItemize / ReturnToAsk outcomes are orchestration/planner decisions
/// (not inferable from evidence); `decide` never produces them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextStep {
    ReturnToDo { reason: String },
    ReturnToItemize { reason: String },
    ReturnToAsk { reason: String },
    Blocked { reason: String },
    Verified,
}

/// Evaluates a mission: only *current* evidence (same mission, same
/// contract revision, same SHA) counts. Evidence from an old SHA or
/// an old revision is ignored (it does not cause failure, it simply does not
/// count).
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

/// Deterministic decision table (spec §3 V), strict priority order:
/// 1. missing or not-run (NotRun) required check → Blocked;
/// 2. otherwise at least one current Failed evidence → ReturnToDo;
/// 3. otherwise at least one uncovered criterion → ReturnToDo;
/// 4. otherwise → Verified.
///
/// Never produces ReturnToItemize nor ReturnToAsk.
pub fn decide(evaluation: &Evaluation) -> NextStep {
    if !evaluation.missing_checks.is_empty() || !evaluation.not_run_checks.is_empty() {
        let mut detail = Vec::new();
        if !evaluation.missing_checks.is_empty() {
            detail.push(format!(
                "required checks without Passed evidence: {}",
                evaluation.missing_checks.join(", ")
            ));
        }
        if !evaluation.not_run_checks.is_empty() {
            detail.push(format!(
                "checks not run (NotRun): {}",
                evaluation.not_run_checks.join(", ")
            ));
        }
        return NextStep::Blocked {
            reason: detail.join("; "),
        };
    }
    if !evaluation.failed_checks.is_empty() {
        return NextStep::ReturnToDo {
            reason: format!(
                "Failed evidence on the current candidate: {}",
                evaluation.failed_checks.join(", ")
            ),
        };
    }
    if !evaluation.criteria_uncovered.is_empty() {
        return NextStep::ReturnToDo {
            reason: format!(
                "criterion/criteria not covered by current Passed evidence: {}",
                evaluation.criteria_uncovered.join(", ")
            ),
        };
    }
    NextStep::Verified
}
