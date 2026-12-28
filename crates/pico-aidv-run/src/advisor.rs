//! Avis de **vérification** (arbitre LLM indépendant) : protocole de prompt et
//! de parsing déterministes. L'avis est consultatif : la décision finale reste
//! celle du moteur (`evaluate_mission` + `decide`) — un avis « approve » ne
//! remplace jamais des preuves valides sur le SHA intégré.

use pico_aidv::model::{Contract, Evidence};

use crate::draft::DraftError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyAdvisory {
    /// L'arbitre approuve-t-il le candidat au regard des critères et preuves ?
    pub approve: bool,
    /// Critères revus (ids AC-xx), dans l'ordre de la réponse.
    pub reviewed_criteria: Vec<String>,
    /// Critères jugés non couverts.
    pub uncovered_criteria: Vec<String>,
    /// Risques / réserves.
    pub risks: Vec<String>,
    pub summary: String,
}

/// Prompt de vérification : contrat (objectif, critères, contrôles), preuves
/// (check_id, sha, résultat), `diff_stat`, SHA candidat ; schéma JSON strict :
/// `{"approve":true,"reviewed_criteria":["AC-01"],"uncovered_criteria":[],
/// "risks":["…"],"summary":"…"}`. Consigne explicite : l'arbitre ne peut
/// approuver que si toutes les preuves sont `Passed` au SHA candidat.
pub fn verify_prompt(
    contract: &Contract,
    evidences: &[Evidence],
    diff_stat: &str,
    candidate_sha: &str,
) -> String {
    todo!("implémenté par le sous-agent advisor")
}

/// Parse la réponse de l'arbitre (tolérante aux fences ```json ```, même
/// logique que `draft`) : `approve` booléen obligatoire ; `reviewed_criteria`,
/// `uncovered_criteria`, `risks` : tableaux de chaînes non vides (absents →
/// vec vide ; `uncovered_criteria` peut contenir des ids) ; `summary` chaîne
/// non vide obligatoire. Erreurs : vide → `EmptyResponse`, pas de JSON →
/// `InvalidJson`, forme → `Schema`.
pub fn parse_verify_advisory(response: &str) -> Result<VerifyAdvisory, DraftError> {
    todo!("implémenté par le sous-agent advisor")
}