//! Boucle **Coder** : un sous-agent (ou un faux en test) écrit le code dans le
//! worktree du ticket ; la façade commite, exécute les contrôles obligatoires,
//! journalise les preuves et, en cas d'échec, renvoie le retour des contrôles
//! au Coder pour une tentative suivante. Nombre de tentatives **borné**.

use std::fmt;
use std::path::{Path, PathBuf};

use pico_aidv::model::Ticket;

use crate::{CheckRun, MissionService, ServiceError, TicketRunOutcome};

/// Contexte transmis au Coder à chaque tentative.
#[derive(Debug, Clone)]
pub struct CoderContext {
    pub mission_id: String,
    pub ticket_id: String,
    /// Worktree du ticket (le Coder écrit ici uniquement).
    pub worktree: PathBuf,
    /// Snapshot du ticket à la tentative courante.
    pub ticket: Ticket,
    /// Objectif du contrat courant (None si absent).
    pub contract_goal: Option<String>,
    /// Numéro de tentative (1, 2, …).
    pub attempt: u32,
    /// Retour des contrôles en échec de la tentative précédente (None au 1er essai).
    pub feedback: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoderReport {
    pub summary: String,
}

impl fmt::Display for CoderReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

/// Le Coder est injecté : un sous-agent LLM en production, un faux en test.
pub trait TicketCoder {
    fn implement(&self, ctx: &CoderContext) -> Result<CoderReport, String>;
}

impl MissionService {
    /// Exécute un ticket avec la boucle Coder :
    /// 1. `max_attempts >= 1` (sinon `Protocol`) ;
    /// 2. mission en phase `Do`, ticket existant, état `Planned`/`Open`/`Ready`
    ///    (promotion `Planned → Open → Ready` par événements si besoin) ;
    /// 3. crée le worktree s'il n'existe pas déjà (`git_ops::add_worktree`),
    ///    sinon réutilise celui de la tentative précédente ;
    /// 4. pour chaque tentative (compteur global `attempt` du ticket incrémenté) :
    ///    a. `TicketUpserted(Running, attempt+1, worktree, candidate_sha)` ;
    ///    b. `coder.implement(&CoderContext{ attempt, feedback, … })` : si `Err(e)`
    ///       → `TicketUpserted(Blocked{reason: format!("coder: {e}")})`,
    ///       retour `TicketRunOutcome { passed: false, blocked: true, … }` ;
    ///    c. commit de tout le worktree (`GitWorkspace::new(worktree,
    ///       cfg).commit_all("aidv: <ticket_id> tentative N")`) ; si l'arbre est
    ///       propre (rien à committer), ne pas échouer : continuer ;
    ///    d. SHA candidat = `head_sha()` du worktree ; pour chaque `CheckRun`
    ///       (dans l'ordre) exécute `run_isolated` et journalise une `Evidence`
    ///       (même schéma que `run_ticket` : `Passed` si exit 0 sans timeout,
    ///       sinon `Failed{expected:"exit 0", observed}` ; `NotRun` +
    ///       `Blocked` si l'isolation est indisponible → retour immédiat
    ///       `blocked: true`) ;
    ///    e. `TicketUpserted(Checking, candidate_sha = sha)` puis
    ///       `TicketUpserted(Accepted)` si tous passent → retour
    ///       `TicketRunOutcome { passed: true, … }` ;
    ///       sinon `TicketUpserted(Ready)` et :
    ///       - s'il reste des tentatives : `feedback` = résumé déterministe des
    ///         échecs (une ligne par contrôle en échec : `"<check_id>: <observed>"`),
    ///         et tentative suivante ;
    ///       - sinon retour `TicketRunOutcome { passed: false, blocked: false, … }`.
    /// `evidence_ids` contient les preuves de TOUTES les tentatives.
    #[allow(clippy::too_many_arguments)]
    pub fn run_ticket_with_coder(
        &self,
        mission_id: &str,
        ticket_id: &str,
        branch: &str,
        worktree_path: &Path,
        base: &str,
        checks: &[CheckRun],
        coder: &dyn TicketCoder,
        max_attempts: u32,
    ) -> Result<TicketRunOutcome, ServiceError> {
        todo!("implémenté par le sous-agent coder")
    }
}