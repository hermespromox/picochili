//! Cycle Ask mécanique (sans modèle) : ouverture d'une mission en phase `Ask`,
//! enregistrement des questions posées et des réponses utilisateur,
//! clôture de l'Ask par un contrat version 1 + les tickets → `Itemize` → `Do`.
//!
//! Les événements sont ceux du cœur `pico-aidv` (`AskQuestionAsked`,
//! `AskAnswerRecorded`) : toute la validation (phase Ask, ids uniques, réponse
//! liée, une seule réponse par question) est faite par le replay du journal.

use pico_aidv::model::{AskAnswer, AskQuestion, Contract, MissionRecord, Ticket};

use crate::{MissionService, ServiceError};

impl MissionService {
    /// Ouvre une mission en phase **Ask** : exige un journal vierge pour
    /// `mission_id` (sinon `Protocol`), journalise
    /// `MissionCreated { repo, owner, mode: Aidv, base_sha }` et retourne le
    /// record rejoué (état `Ask`). Aucun contrat, aucun ticket.
    pub fn open_ask(
        &self,
        mission_id: &str,
        repo: &str,
        owner: &str,
        base_sha: &str,
    ) -> Result<MissionRecord, ServiceError> {
        todo!("implémenté par le sous-agent ask_flow")
    }

    /// Enregistre une question Ask (`AskQuestionAsked`). Exige l'état `Ask`
    /// (sinon `Protocol`). La validation d'id/text est faite par le replay.
    pub fn ask_question(
        &self,
        mission_id: &str,
        question: &AskQuestion,
    ) -> Result<(), ServiceError> {
        todo!("implémenté par le sous-agent ask_flow")
    }

    /// Enregistre la réponse utilisateur à une question Ask
    /// (`AskAnswerRecorded`). Exige l'état `Ask` (sinon `Protocol`).
    pub fn record_answer(
        &self,
        mission_id: &str,
        answer: &AskAnswer,
    ) -> Result<(), ServiceError> {
        todo!("implémenté par le sous-agent ask_flow")
    }

    /// Clôt l'Ask : valide **avant toute écriture** le contrat (mission_id
    /// attendu, `revision == 1`, `validate_contract`) et les tickets
    /// (`mission_id` attendu, tous `Planned`, `validate_graph(tickets,
    /// contract)`), puis journalise dans l'ordre `ContractRecorded`,
    /// `TicketUpserted` (chaque ticket), `MissionTransitioned(Itemize)`,
    /// `MissionTransitioned(Do)`. Exige l'état `Ask` (sinon `Protocol`).
    /// Retourne le record rejoué (état `Do`).
    pub fn close_ask(
        &self,
        mission_id: &str,
        contract: &Contract,
        tickets: &[Ticket],
    ) -> Result<MissionRecord, ServiceError> {
        todo!("implémenté par le sous-agent ask_flow")
    }
}