//! Rapport de mission AIDV (spec §4 « Rapport final ») : vue dérivée, en
//! lecture seule, construite depuis le `MissionRecord` (le journal rejoué).
//!
//! Le rapport distingue l'état technique (vérifié/…) de la livraison
//! (publié/fusionné/déployé) : en v1 la livraison s'arrête à la branche locale
//! vérifiée, donc `DeliveryState` ne produit que `None` ou `LocalBranchVerified`
//! tant que rien d'autre n'est journalisé.

use pico_aidv::model::MissionRecord;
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
    todo!("implémenter par le sous-agent report")
}

/// Rend le rapport en texte déterministe (une entrée = une ligne ou bloc),
/// obligatoirement : id de mission, état + phase, dépôt, révision du contrat,
/// lignes de tickets (id, état, tentative), critères couverts / non couverts,
/// décision si présente, état de livraison et nombre de preuves.
pub fn render_text(report: &MissionReport) -> String {
    todo!("implémenter par le sous-agent report")
}