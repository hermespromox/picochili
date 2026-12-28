//! Orchestration automatique AIDV : composition **modèle injecté** (`ModelClient`)
//! → `draft` → journal (`ask_flow`/`close_ask`) → exécution (`run_ticket_with_coder`)
//! → preuves finales sur le SHA intégré → `verify_mission` → rapport.
//!
//! Aucun réseau ici : le client de modèle est un trait ; les tests utilisent
//! des réponses JSON canées.

use pico_aidv::model::{AskQuestion, Contract, MissionRecord};
use pico_aidv::verify::NextStep;

use crate::coder::TicketCoder;
use crate::{CheckRun, MissionService, ServiceError};

/// Complétion texte unique (prompt → réponse texte du modèle).
pub trait ModelClient {
    fn complete(&self, prompt: &str) -> Result<String, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketRunSummary {
    pub ticket_id: String,
    pub passed: bool,
    pub attempts: u32,
    pub candidate_sha: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AutoRunOutcome {
    pub ticket_runs: Vec<TicketRunSummary>,
    /// SHA du dernier ticket accepté (candidat intégré).
    pub final_sha: Option<String>,
    /// Décision du moteur si la vérification a été lancée (tous tickets acceptés).
    pub next_step: Option<NextStep>,
    pub verified: bool,
    /// Rendu `report::render_text` du rapport final.
    pub report_text: String,
}

/// Construit les `CheckRun` depuis les `required_checks` du contrat : chaque
/// check avec `command: Some(cmd)` (non vide) devient
/// `argv = ["/bin/sh", "-c", cmd]`, `env = []`, `criteria_ids` = tous les
/// critères du contrat (dans l'ordre). Les checks sans commande sont omis.
pub fn checks_from_contract(contract: &Contract) -> Vec<CheckRun> {
    todo!("implémenté par le sous-agent auto")
}

impl MissionService {
    /// `open_ask` puis Ask par le modèle : `draft::ask_questions_prompt` →
    /// `model.complete` → `draft::parse_questions` → `ask_question` pour
    /// chacune. Erreurs modèle/draft → `ServiceError::Protocol`. Retourne les
    /// questions posées, dans l'ordre.
    #[allow(clippy::too_many_arguments)]
    pub fn auto_ask(
        &self,
        mission_id: &str,
        repo: &str,
        owner: &str,
        base_sha: &str,
        request: &str,
        repo_summary: &str,
        model: &dyn ModelClient,
    ) -> Result<Vec<AskQuestion>, ServiceError> {
        todo!("implémenté par le sous-agent auto")
    }

    /// Mission en phase `Ask` (avec `record.questions` / `record.answers` déjà
    /// journalisés) : contrat par le modèle (`contract_prompt` → `complete` →
    /// `parse_contract`), tickets par le modèle (`tickets_prompt` → `complete`
    /// → `parse_tickets`), puis `close_ask` → `MissionRecord` en phase `Do`.
    /// Erreurs modèle/draft → `Protocol`.
    pub fn auto_itemize(
        &self,
        mission_id: &str,
        request: &str,
        repo_summary: &str,
        model: &dyn ModelClient,
    ) -> Result<MissionRecord, ServiceError> {
        todo!("implémenté par le sous-agent auto")
    }

    /// Exécute tous les tickets d'une mission en phase `Do` :
    /// - ordre = `graph::topological_order(&record.tickets)` ;
    /// - contrat requis ; `checks = checks_from_contract(contract)` non vide
    ///   sinon `Protocol` ; au moins un ticket sinon `Protocol` ;
    /// - chaîne : `base = record.base_sha` ; pour chaque ticket dans l'ordre :
    ///   si déjà `Accepted`, on enchaîne sur son `candidate_sha` ;
    ///   sinon branche `aidv-<mission_id>-<ticket_id>` (noms de branche sûrs :
    ///   réutilise `pico_tools::git_ops::validate_branch_name` pour vérifier),
    ///   worktree `config.worktree_root.join(format!("{mission_id}-{ticket_id}"))`,
    ///   `run_ticket_with_coder(…, coder, max_attempts)` ; si non accepté
    ///   (échec/bloqué) → arrêt immédiat (les tickets suivants ne tournent pas) ;
    ///   sinon `base = candidate_sha` ;
    /// - si tous acceptés : preuves finales sur le SHA intégré (`base` final) :
    ///   exécute chaque `check` de `checks` dans le worktree du dernier ticket
    ///   accepté via `pico_tools::sandbox::{probe_sandbox, run_isolated}` et
    ///   journalise une `Evidence` **au niveau mission** (`ticket_id: None`,
    ///   `contract_revision` courant, `sha` = SHA intégré, `result`
    ///   Passed/Failed/NotRun, id unique, `artifact_ref = "log://<id>"`,
    ///   `timestamp = unix:<secs>`) ; puis `verify_mission(mission_id, &sha)`
    ///   → `next_step` / `verified` ; si l'isolation est indisponible →
    ///   preuves `NotRun` (le moteur décidera `Blocked`) ;
    /// - `report_text` = `report::render_text(&self.report(mission_id, Some(&sha))?)`.
    /// Sans tous les tickets acceptés : pas d'appel à `verify_mission`,
    /// `next_step: None`, `verified: false`, `report_text` du rapport courant
    /// (`self.report(mission_id, None)`).
    pub fn auto_run_tickets(
        &self,
        mission_id: &str,
        coder: &dyn TicketCoder,
        max_attempts: u32,
    ) -> Result<AutoRunOutcome, ServiceError> {
        todo!("implémenté par le sous-agent auto")
    }
}