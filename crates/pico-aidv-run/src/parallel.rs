//! Do **parallèle** par vagues : tous les tickets prêts à un instant donné
//! (dépendances `Accepted`) exécutent leur phase d'écriture de code en
//! parallèle (un thread + un worktree par ticket) ; la façade sérialise ensuite
//! commit → contrôles sandbox → preuves → transitions (journal à écrivain unique).

use pico_aidv::verify::NextStep;

use crate::coder::TicketCoder;
use crate::MissionService;
use crate::ServiceError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveOutcome {
    pub ticket_ids: Vec<String>,
    pub accepted: Vec<String>,
    /// Tickets revenus `Ready` (contrôles en échec, retry possible).
    pub failed: Vec<String>,
    /// Tickets `Blocked` (Coder en erreur ou isolation indisponible).
    pub blocked: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AutoParallelOutcome {
    pub waves: Vec<WaveOutcome>,
    /// SHA du dernier ticket accepté dans l'ordre topologique (candidat intégré).
    pub final_sha: Option<String>,
    pub next_step: Option<NextStep>,
    pub verified: bool,
    pub report_text: String,
}

impl MissionService {
    /// Voir doc de design `docs/aidv-mode-design.md` §4 et le détail ci-dessous.
    ///
    /// 1. valide : phase `Do`, contrat requis, `checks_from_contract` non vide,
    ///    ≥ 1 ticket, `max_attempts ≥ 1` (sinon `Protocol`) ;
    /// 2. `order = topological_order(tickets)` ;
    /// 3. boucle de vagues (garde : au plus `max_attempts * tickets.len()` vagues) :
    ///    - `prêts` = tickets (dans `order`) dont toutes les `depends_on` sont
    ///      `Accepted`, d'état `Planned|Open|Ready`, avec `attempt < max_attempts` ;
    ///    - s'il n'y a aucun prêt → fin de boucle ;
    ///    - préparation SÉRIELLE : promotions `Planned→Open→Ready`,
    ///      branche `aidv-<mission>-<ticket>` (validée), worktree
    ///      `worktree_root/<mission>-<ticket>` créé s'il n'existe pas
    ///      (`add_worktree` avec `base` : si `depends_on` vide → `record.base_sha`
    ///      sinon SHA du dernier (`order`) des dépendants `Accepted` — limite v1
    ///      documentée pour les dépendances multiples), puis
    ///      `TicketUpserted(Running, attempt+1, worktree, candidate_sha: None)` ;
    ///    - phase PARALLÈLE : `std::thread::scope` + un thread par ticket prêt ;
    ///      chaque thread construit un `CoderContext` (snapshot du ticket Running,
    ///      `attempt`, `feedback` = résumé des preuves `Failed` précédentes du
    ///      ticket sinon `None`) et appelle `coder.implement(&ctx)` ;
    ///    - finition SÉRIELLE par ticket (dans l'ordre de la vague) :
    ///      `Err(e)` → `TicketUpserted(Blocked{reason: format!("coder: {e}")})` ;
    ///      `Ok` → commit si nécessaire (`commit_all`), `sha = head_sha`, contrôles
    ///      `probe_sandbox`/`run_isolated` + `Evidence` par contrôle (même schéma
    ///      que `run_ticket_with_coder`, `contract_revision` courant),
    ///      `TicketUpserted(Checking, candidate_sha Some(sha))` puis `Accepted` si
    ///      tous passent sinon `Ready` ; isolation indisponible → `NotRun` +
    ///      `Blocked` (fail-closed) ;
    ///    - si aucune acceptation dans la vague et aucun changement d'état → fin ;
    /// 4. si TOUS les tickets sont `Accepted` : preuves mission-level
    ///    (`ticket_id: None`) de tous les `checks` sur le SHA final (worktree du
    ///    dernier ticket de `order`), puis `verify_mission(mission, &final)` ;
    ///    `next_step: Some(…)`, `verified`, `report_text`
    ///    (`render_text(&self.report(mission, Some(&final))?)`) ; sinon
    ///    `next_step: None`, `verified: false`, `report_text` du rapport courant.
    pub fn auto_run_tickets_parallel(
        &self,
        mission_id: &str,
        coder: &(dyn TicketCoder + Sync),
        max_attempts: u32,
    ) -> Result<AutoParallelOutcome, ServiceError> {
        todo!("implémenté par le sous-agent parallel")
    }
}