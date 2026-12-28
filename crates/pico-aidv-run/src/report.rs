//! Rapport de mission AIDV (spec §4 « Rapport final ») : vue dérivée, en
//! lecture seule, construite depuis le `MissionRecord` (le journal rejoué).
//!
//! Le rapport distingue l'état technique (vérifié/…) de la livraison
//! (publié/fusionné/déployé) : en v1 la livraison s'arrête à la branche locale
//! vérifiée, donc `DeliveryState` ne produit que `None` ou `LocalBranchVerified`
//! tant que rien d'autre n'est journalisé.

use pico_aidv::model::{MissionRecord, MissionState};
use pico_aidv::verify::{decide, evaluate_mission, Evaluation, NextStep};

/// État de livraison, distinct de l'état technique de la mission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    /// Pas encore vérifié : rien n'est livrable.
    None,
    /// Branche locale vérifiée (mission `Verified`), pas de publication.
    LocalBranchVerified,
    /// Publié (branche poussée ou PR ouverte) — jamais produit par `build_report`.
    Published,
    /// Fusionné — jamais produit par `build_report`.
    Merged,
    /// Déployé — jamais produit par `build_report`.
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

/// Rapport d'une mission à un instant donné.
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

/// Construit le rapport d'un `MissionRecord`.
/// - `state` / `phase` : rendus lisibles (format Debug des enums suffit) ;
/// - `contract_revision` : `record.contract.as_ref().map(|c| c.revision)` ;
/// - SHA candidat : `candidate_sha` s'il est fourni, sinon
///   `record.candidate_sha`, sinon le SHA de la dernière preuve
///   (`record.evidences.last().map(|e| e.sha)`) ;
/// - si contrat ET SHA candidat présents : `evaluate_mission` puis `decide`
///   → `evaluation` / `decision` ; sinon tous deux `None` ;
/// - `delivery` : `LocalBranchVerified` si `record.state == MissionState::Verified`,
///   sinon `None` ;
/// - `tickets` : un `TicketSummary` par ticket, dans l'ordre du journal.
pub fn build_report(record: &MissionRecord, candidate_sha: Option<&str>) -> MissionReport {
    // Vue lisible de l'état technique : Debug de l'état et de sa phase.
    let state = format!("{:?}", record.state);
    let phase = format!("{:?}", record.state.phase());
    let contract_revision = record.contract.as_ref().map(|c| c.revision);

    // SHA candidat : paramètre explicite prioritaire, puis champ du record,
    // enfin la dernière preuve enregistrée dans le journal.
    let sha = candidate_sha
        .map(|s| s.to_string())
        .or_else(|| record.candidate_sha.clone())
        .or_else(|| record.evidences.last().map(|e| e.sha.clone()));

    // Évaluation et décision seulement si un contrat ET un SHA existent.
    let (evaluation, decision) = match (record.contract.as_ref(), sha.as_deref()) {
        (Some(contract), Some(sha)) => {
            let evaluation = evaluate_mission(contract, &record.evidences, sha);
            let decision = decide(&evaluation);
            (Some(evaluation), Some(decision))
        }
        _ => (None, None),
    };

    // La livraison v1 s'arrête à la branche locale vérifiée.
    let delivery = if record.state == MissionState::Verified {
        DeliveryState::LocalBranchVerified
    } else {
        DeliveryState::None
    };

    // Un résumé par ticket, dans l'ordre du journal (sans tri).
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

/// Joint une liste d'identifiants, ou « - » si elle est vide.
fn join_ids(items: &[String]) -> String {
    if items.is_empty() {
        "-".to_string()
    } else {
        items.join(", ")
    }
}

/// Rend le rapport en texte déterministe (une entrée = une ligne ou bloc),
/// obligatoirement : id de mission, état + phase, dépôt, révision du contrat,
/// lignes de tickets (id, état, tentative), critères couverts / non couverts,
/// décision si présente, état de livraison et nombre de preuves.
pub fn render_text(report: &MissionReport) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("Mission: {}", report.mission_id));
    lines.push(format!("État: {} (phase {})", report.state, report.phase));
    lines.push(format!("Dépôt: {} (owner: {})", report.repo, report.owner));
    lines.push(format!(
        "Contrat: révision {}",
        report
            .contract_revision
            .map(|r| r.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    lines.push(format!("SHA de base: {}", report.base_sha));
    lines.push(format!(
        "SHA candidat: {}",
        report.candidate_sha.as_deref().unwrap_or("-")
    ));

    lines.push(format!("Tickets ({}):", report.tickets.len()));
    if report.tickets.is_empty() {
        lines.push("  - aucun ticket".to_string());
    }
    for ticket in &report.tickets {
        lines.push(format!(
            "  - {}: état {}, tentative {} (critères: {} ; dépend de: {})",
            ticket.id,
            ticket.state,
            ticket.attempt,
            join_ids(&ticket.criteria_ids),
            join_ids(&ticket.depends_on)
        ));
    }

    match &report.evaluation {
        Some(evaluation) => {
            lines.push("Évaluation:".to_string());
            lines.push(format!(
                "  Critères couverts: {}",
                join_ids(&evaluation.criteria_covered)
            ));
            lines.push(format!(
                "  Critères non couverts: {}",
                join_ids(&evaluation.criteria_uncovered)
            ));
            // Contrôles en anomalie : imprimés seulement s'ils existent.
            if !evaluation.failed_checks.is_empty() {
                lines.push(format!(
                    "  Contrôles échoués: {}",
                    evaluation.failed_checks.join(", ")
                ));
            }
            if !evaluation.missing_checks.is_empty() {
                lines.push(format!(
                    "  Contrôles manquants: {}",
                    evaluation.missing_checks.join(", ")
                ));
            }
            if !evaluation.not_run_checks.is_empty() {
                lines.push(format!(
                    "  Contrôles non exécutés: {}",
                    evaluation.not_run_checks.join(", ")
                ));
            }
        }
        None => {
            lines.push("Évaluation: indisponible".to_string());
            lines.push("  Critères couverts: -".to_string());
            lines.push("  Critères non couverts: -".to_string());
        }
    }

    match &report.decision {
        Some(decision) => lines.push(format!("Décision: {decision:?}")),
        None => lines.push("Décision: -".to_string()),
    }
    lines.push(format!("Livraison: {:?}", report.delivery));
    lines.push(format!("Preuves: {}", report.evidence_count));

    let mut rendered = lines.join("\n");
    rendered.push('\n');
    rendered
}