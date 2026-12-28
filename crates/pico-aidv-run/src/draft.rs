//! Protocole de drafting LLM : prompts et parsers **déterministes**.
//!
//! Ce module ne fait aucun appel réseau : il construit les textes de prompt à
//! envoyer au modèle et transforme la réponse texte du modèle (JSON, tolérant
//! aux blocs ```json …```) en types validés du moteur (`AskQuestion`,
//! `Contract`, `Ticket`). La validation finale est toujours celle du moteur
//! (`contract::validate_contract`, `graph::validate_graph`).

use std::fmt;

use pico_aidv::model::{AskAnswer, AskQuestion, Contract, Ticket};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftError {
    /// Réponse vide ou blanche.
    EmptyResponse,
    /// Le texte ne contient aucun JSON exploitable.
    InvalidJson(String),
    /// JSON valide mais forme/attendus non respectés (champ manquant, mauvais type…).
    Schema(String),
    /// Forme OK mais rejetée par la validation du moteur.
    Validation(String),
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DraftError::EmptyResponse => write!(f, "réponse vide"),
            DraftError::InvalidJson(d) => write!(f, "JSON invalide: {d}"),
            DraftError::Schema(d) => write!(f, "schéma invalide: {d}"),
            DraftError::Validation(d) => write!(f, "validation refusée: {d}"),
        }
    }
}
impl std::error::Error for DraftError {}

/// Contexte d'une demande de feature fourni au modèle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftContext {
    pub mission_id: String,
    pub repo: String,
    /// Demande brute de l'utilisateur.
    pub request: String,
    /// Résumé du dépôt (arborescence, README, langages…) construit par l'appelant.
    pub repo_summary: String,
}

/// Prompt « Ask » : demander au modèle 1 à 5 questions dont les réponses
/// changent le comportement. Réponse attendue (JSON strict, rien d'autre) :
/// `{"questions":[{"id":"Q1","text":"…"}]}`.
pub fn ask_questions_prompt(ctx: &DraftContext) -> String {
    todo!("implémenté par le sous-agent draft")
}

/// Parse la réponse Ask. Tolère un bloc ```json …```. Exige 1..=8 questions,
/// ids uniques non vides, textes non vides. Retourne les `AskQuestion` dans
/// l'ordre de la réponse. Mapping des erreurs : vide → `EmptyResponse`, pas de
/// JSON → `InvalidJson`, forme incorrecte → `Schema` (valeurs vides/id
/// dupliqué inclus).
pub fn parse_questions(response: &str) -> Result<Vec<AskQuestion>, DraftError> {
    todo!("implémenté par le sous-agent draft")
}

/// Prompt « contrat » : à partir de la demande, des questions et des réponses
/// utilisateur, produire le contrat JSON. Réponse attendue :
/// `{"goal":"…","decisions":[{"id":"D1","text":"…"}],"exclusions":["…"],
/// "assumptions":["…"],"criteria":[{"id":"AC-01","text":"…"}],
/// "required_checks":[{"id":"tests","description":"…","command":"cargo test"}]}`
/// (`command` optionnel ; au moins un critère et un required_check).
pub fn contract_prompt(ctx: &DraftContext, questions: &[AskQuestion], answers: &[AskAnswer]) -> String {
    todo!("implémenté par le sous-agent draft")
}

/// Parse la réponse contrat en `Contract` via `pico_aidv::contract::new_contract`
/// (mission_id, goal, decisions, exclusions, assumptions, criteria,
/// required_checks) puis `validate_contract`. Tout refus moteur
/// (`ContractError`) → `DraftError::Validation(format!("{e:?}"))`. Forme
/// incorrecte / champs manquants → `Schema`.
pub fn parse_contract(response: &str, mission_id: &str) -> Result<Contract, DraftError> {
    todo!("implémenté par le sous-agent draft")
}

/// Prompt « itemize » : à partir du contrat, produire les tickets JSON.
/// Réponse attendue : `{"tickets":[{"id":"T1","title":"…","depends_on":[],
/// "criteria_ids":["AC-01"]}]}`.
pub fn tickets_prompt(ctx: &DraftContext, contract: &Contract) -> String {
    todo!("implémenté par le sous-agent draft")
}

/// Parse la réponse itemize en `Vec<Ticket>` : chaque ticket a
/// `mission_id`, `title`, `external_ref: None`, `depends_on`, `criteria_ids`,
/// `state: TicketState::Planned`, `attempt: 0`, `worktree: None`,
/// `candidate_sha: None`. Valide ensuite le graphe complet via
/// `pico_aidv::graph::validate_graph(tickets, contract)` — rejet
/// (`GraphError`) → `DraftError::Validation(format!("{e:?}"))`.
pub fn parse_tickets(response: &str, mission_id: &str, contract: &Contract) -> Result<Vec<Ticket>, DraftError> {
    todo!("implémenté par le sous-agent draft")
}