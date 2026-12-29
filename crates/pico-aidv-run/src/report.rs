//! AIDV mission report (spec §4 "Final report"): derived view, read-only,
//! built from the `MissionRecord` (the replayed journal).
//!
//! The report distinguishes the technical state (verified/...) from the delivery
//! (published/merged/deployed): in v1 delivery stops at the verified local
//! branch, so `DeliveryState` only produces `None` or `LocalBranchVerified`
//! as long as nothing else is journaled.

use pico_aidv::model::{MissionRecord, MissionState};
use pico_aidv::verify::{decide, evaluate_mission, Evaluation, NextStep};

/// Delivery state, distinct from the technical state of the mission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    /// Not verified yet: nothing is deliverable.
    None,
    /// Verified local branch (mission `Verified`), no publication.
    LocalBranchVerified,
    /// Published (branch pushed or PR opened) — never produced by `build_report`.
    Published,
    /// Merged — never produced by `build_report`.
    Merged,
    /// Deployed — never produced by `build_report`.
    Deployed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketSummary {
    pub id: String,
    pub state: String,
    pub attempt: u32,
    pub depends_on: Vec<String>,
    pub criteria_ids: Vec<String>,
}

/// Report of a mission at a given point in time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissionReport {
    pub mission_id: String,
    pub repo: String,
    pub owner: String,
    pub state: String,
    pub phase: String,
    pub contract_revision: Option<u32>,
    pub base_sha: String,
    pub candidate_sha: Option<String>,
    pub tickets: Vec<TicketSummary>,
    pub evaluation: Option<Evaluation>,
    pub decision: Option<NextStep>,
    pub evidence_count: usize,
    pub delivery: DeliveryState,
}

/// Builds the report of a `MissionRecord`.
/// - `state` / `phase`: readable renderings (Debug format of the enums suffices);
/// - `contract_revision`: `record.contract.as_ref().map(|c| c.revision)`;
/// - Candidate SHA: `candidate_sha` if provided, otherwise
///   `record.candidate_sha`, otherwise the SHA of the last evidence
///   (`record.evidences.last().map(|e| e.sha)`);
/// - if contract AND candidate SHA are present: `evaluate_mission` then `decide`
///   → `evaluation` / `decision`; otherwise both `None`;
/// - `delivery`: `LocalBranchVerified` if `record.state == MissionState::Verified`,
///   otherwise `None`;
/// - `tickets`: one `TicketSummary` per ticket, in journal order.
pub fn build_report(record: &MissionRecord, candidate_sha: Option<&str>) -> MissionReport {
    // Readable view of the technical state: Debug of the state and its phase.
    let state = format!("{:?}", record.state);
    let phase = format!("{:?}", record.state.phase());
    let contract_revision = record.contract.as_ref().map(|c| c.revision);

    // Candidate SHA: explicit parameter has priority, then the record field,
    // then the last evidence recorded in the journal.
    let sha = candidate_sha
        .map(|s| s.to_string())
        .or_else(|| record.candidate_sha.clone())
        .or_else(|| record.evidences.last().map(|e| e.sha.clone()));

    // Evaluation and decision only if a contract AND a SHA exist.
    let (evaluation, decision) = match (record.contract.as_ref(), sha.as_deref()) {
        (Some(contract), Some(sha)) => {
            let evaluation = evaluate_mission(contract, &record.evidences, sha);
            let decision = decide(&evaluation);
            (Some(evaluation), Some(decision))
        }
        _ => (None, None),
    };

    // v1 delivery stops at the verified local branch.
    let delivery = if record.state == MissionState::Verified {
        DeliveryState::LocalBranchVerified
    } else {
        DeliveryState::None
    };

    // One summary per ticket, in journal order (no sorting).
    let tickets = record
        .tickets
        .iter()
        .map(|ticket| TicketSummary {
            id: ticket.id.clone(),
            state: format!("{:?}", ticket.state),
            attempt: ticket.attempt,
            depends_on: ticket.depends_on.clone(),
            criteria_ids: ticket.criteria_ids.clone(),
        })
        .collect();

    MissionReport {
        mission_id: record.id.clone(),
        repo: record.repo.clone(),
        owner: record.owner.clone(),
        state,
        phase,
        contract_revision,
        base_sha: record.base_sha.clone(),
        candidate_sha: sha,
        tickets,
        evaluation,
        decision,
        evidence_count: record.evidences.len(),
        delivery,
    }
}

/// Joins a list of identifiers, or "-" if it is empty.
fn join_ids(items: &[String]) -> String {
    if items.is_empty() {
        "-".to_string()
    } else {
        items.join(", ")
    }
}

/// Renders the report as deterministic text (one entry = one line or block),
/// always including: mission id, state + phase, repository, contract revision,
/// ticket lines (id, state, attempt), covered / uncovered criteria,
/// decision if present, delivery state and number of evidences.
pub fn render_text(report: &MissionReport) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("Mission: {}", report.mission_id));
    lines.push(format!("State: {} (phase {})", report.state, report.phase));
    lines.push(format!("Repo: {} (owner: {})", report.repo, report.owner));
    lines.push(format!(
        "Contract: revision {}",
        report
            .contract_revision
            .map(|r| r.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!("Base SHA: {}", report.base_sha));
    lines.push(format!(
        "Candidate SHA: {}",
        report.candidate_sha.as_deref().unwrap_or("-")
    ));

    lines.push(format!("Tickets ({}):", report.tickets.len()));
    if report.tickets.is_empty() {
        lines.push("  - no ticket".to_string());
    }
    for ticket in &report.tickets {
        lines.push(format!(
            "  - {}: state {}, attempt {} (criteria: {}; depends on: {})",
            ticket.id,
            ticket.state,
            ticket.attempt,
            join_ids(&ticket.criteria_ids),
            join_ids(&ticket.depends_on)
        ));
    }

    match &report.evaluation {
        Some(evaluation) => {
            lines.push("Evaluation:".to_string());
            lines.push(format!(
                "  Criteria covered: {}",
                join_ids(&evaluation.criteria_covered)
            ));
            lines.push(format!(
                "  Criteria uncovered: {}",
                join_ids(&evaluation.criteria_uncovered)
            ));
            // Anomalous checks: printed only if they exist.
            if !evaluation.failed_checks.is_empty() {
                lines.push(format!(
                    "  Failed checks: {}",
                    evaluation.failed_checks.join(", ")
                ));
            }
            if !evaluation.missing_checks.is_empty() {
                lines.push(format!(
                    "  Missing checks: {}",
                    evaluation.missing_checks.join(", ")
                ));
            }
            if !evaluation.not_run_checks.is_empty() {
                lines.push(format!(
                    "  Not-run checks: {}",
                    evaluation.not_run_checks.join(", ")
                ));
            }
        }
        None => {
            lines.push("Evaluation: unavailable".to_string());
            lines.push("  Criteria covered: -".to_string());
            lines.push("  Criteria uncovered: -".to_string());
        }
    }

    match &report.decision {
        Some(decision) => lines.push(format!("Decision: {decision:?}")),
        None => lines.push("Decision: -".to_string()),
    }
    lines.push(format!("Delivery: {:?}", report.delivery));
    lines.push(format!("Evidences: {}", report.evidence_count));

    let mut rendered = lines.join("\n");
    rendered.push('\n');
    rendered
}
