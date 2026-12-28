//! Façade d'orchestration AIDV : relie le moteur pur (`pico-aidv`), la
//! persistance (`pico_store::missions::MissionStore`), les opérations git
//! (`pico_tools::git_ops`) et l'exécuteur isolé (`pico_tools::sandbox`).
//!
//! C'est ici que le protocole devient mécaniquement exécutable :
//! `start_mission` franchit la barrière Itemize, `run_ticket` fait tourner un
//! ticket dans son worktree sous isolation et journalise les preuves,
//! `verify_mission` applique la table de décision et fait les transitions.
//!
//! Aucun modèle, aucun réseau : uniquement du déterministe et testable.

#![forbid(unsafe_code)]

use std::fmt;
use std::path::{Path, PathBuf};

use pico_aidv::contract::{validate_contract, ContractError};
use pico_aidv::graph::{validate_graph, GraphError};
use pico_aidv::model::{
    Contract, CriteriaId, Evidence, MissionRecord, MissionState, MissionPhase, Ticket, TicketState,
};
use pico_aidv::verify::{decide, evaluate_mission, Evaluation, NextStep};
use pico_store::error::StoreError;
use pico_store::missions::MissionStore;
use pico_tools::git_ops::{GitOpError, GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::{probe_sandbox, run_isolated, SandboxConfig, SandboxError};

#[derive(Debug)]
pub enum ServiceError {
    Store(StoreError),
    Git(GitOpError),
    Sandbox(SandboxError),
    Contract(ContractError),
    Graph(GraphError),
    /// État ou paramètre incompatible avec la phase courante.
    Protocol(String),
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for ServiceError {}

impl From<StoreError> for ServiceError {
    fn from(e: StoreError) -> Self {
        ServiceError::Store(e)
    }
}
impl From<GitOpError> for ServiceError {
    fn from(e: GitOpError) -> Self {
        ServiceError::Git(e)
    }
}
impl From<SandboxError> for ServiceError {
    fn from(e: SandboxError) -> Self {
        ServiceError::Sandbox(e)
    }
}
impl From<ContractError> for ServiceError {
    fn from(e: ContractError) -> Self {
        ServiceError::Contract(e)
    }
}
impl From<GraphError> for ServiceError {
    fn from(e: GraphError) -> Self {
        ServiceError::Graph(e)
    }
}

/// Configuration du service.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// Dépôt principal (où créer branches/worktrees).
    pub repo_root: PathBuf,
    /// Répertoire racine où sont créés les worktrees des tickets.
    pub worktree_root: PathBuf,
    pub git: GitWriteConfig,
    pub sandbox: SandboxConfig,
}

/// Un contrôle obligatoire à exécuter pour un ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub check_id: String,
    /// argv direct (aucun shell) ; ex. ["/bin/sh", "-c", "test -f README.md"].
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Critères du contrat couverts par cette preuve.
    pub criteria_ids: Vec<CriteriaId>,
}

/// Résultat d'un run de ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketRunOutcome {
    pub ticket_state: TicketState,
    pub evidence_ids: Vec<String>,
    /// Tous les contrôles exécutés sont passés.
    pub passed: bool,
    /// Isolation indisponible : ticket bloqué, aucune exécution.
    pub blocked: bool,
}

pub struct MissionService {
    store: MissionStore,
    config: ServiceConfig,
}

impl MissionService {
    /// Ouvre le store de missions et prépare le service.
    pub fn open(store_root: impl AsRef<Path>, config: ServiceConfig) -> Result<Self, ServiceError> {
        let store = MissionStore::open(store_root)?;
        Ok(Self { store, config })
    }

    pub fn store(&self) -> &MissionStore {
        &self.store
    }

    pub fn config(&self) -> &ServiceConfig {
        &self.config
    }

    /// Charge et rejoue la mission.
    pub fn load(&self, mission_id: &str) -> Result<MissionRecord, ServiceError> {
        todo!("implémenter par le sous-agent orchestration")
    }

    /// Démarre une mission AIDV et franchit la barrière Itemize :
    /// 1. valide `contract` (mission_id doit être `mission_id`, revision == 1,
    ///    `validate_contract`) ; tous les tickets doivent avoir
    ///    `mission_id == mission_id` et être `TicketState::Planned` ;
    /// 2. valide le graphe complet (`validate_graph(tickets, contract)` —
    ///    cycles, deps inconnues, critères non couverts) — **avant toute
    ///    écriture** : si la validation échoue, le journal reste intact ;
    /// 3. journalise dans l'ordre : MissionCreated (mode Aidv, repo, owner,
    ///    base_sha), MissionTransitioned(Itemize), ContractRecorded,
    ///    TicketUpserted pour chaque ticket, MissionTransitioned(Do) ;
    /// 4. retourne le `MissionRecord` rejoué.
    pub fn start_mission(
        &self,
        mission_id: &str,
        repo: &str,
        owner: &str,
        base_sha: &str,
        contract: &Contract,
        tickets: &[Ticket],
    ) -> Result<MissionRecord, ServiceError> {
        todo!("implémenter par le sous-agent orchestration")
    }

    /// Exécute un ticket prêt (`TicketState::Ready`) dans un worktree isolé :
    /// 1. la mission doit être en phase `Do`, le ticket exister et être `Ready` ;
    /// 2. `git add_worktree(worktree_path, branch, Some(base))` (branche créée
    ///    depuis `base`) ; SHA candidat = head du worktree ;
    /// 3. journalise TicketUpserted(Running, attempt+1, worktree=path,
    ///    candidate_sha=sha) ;
    /// 4. pour chaque `CheckRun` dans l'ordre :
    ///    - si `probe_sandbox().available == false` : preuve `NotRun` pour ce
    ///      check, ticket → `Blocked`, `blocked = true`, retour immédiat sans
    ///      exécuter la suite (fail-closed) ;
    ///    - sinon `run_isolated(worktree, argv, env, sandbox)` : exit 0 sans
    ///      timeout → `Passed` ; timeout ou exit != 0 → `Failed{expected:
    ///      "exit 0", observed: ...}` ;
    ///    - `Evidence` : id unique dans le journal (préfixe stable, suffixe si
    ///      collision), mission_id, ticket_id Some, contract_revision =
    ///      contrat courant, sha = SHA candidat, check_id, criteria_ids,
    ///      artifact_ref = `log://<evidence_id>`, timestamp = `unix:<secs>`
    ///      (SystemTime depuis epoch), `EvidenceRecorded` ;
    ///    - journalise TicketUpserted(Checking, candidate_sha=sha) avant la
    ///      transition finale ;
    /// 5. ticket : `Checking` → `Accepted` si tous les contrôles sont passés,
    ///    sinon `Ready` (le diagnostic vit dans les preuves Failed) ;
    ///    retourne `TicketRunOutcome`.
    pub fn run_ticket(
        &self,
        mission_id: &str,
        ticket_id: &str,
        branch: &str,
        worktree_path: &Path,
        base: &str,
        checks: &[CheckRun],
    ) -> Result<TicketRunOutcome, ServiceError> {
        todo!("implémenter par le sous-agent orchestration")
    }

    /// Applique la table de décision sur le candidat `candidate_sha` et fait
    /// les transitions :
    /// 1. charge la mission (contrat requis, sinon `Protocol`) ;
    /// 2. si l'état courant est `Do`, transition vers `Verify` ;
    /// 3. `evaluate_mission(contract, evidences, candidate_sha)` puis `decide` ;
    /// 4. `Verified` → transition `Verify` → `Verified` ;
    ///    `ReturnToDo{..}` → transition `Verify` → `Do` ;
    ///    `Blocked{reason}` → transition `Verify` → `Blocked{phase: Verify, ..}` ;
    ///    autre (`ReturnToItemize`/`ReturnToAsk`, jamais produits par `decide`)
    ///    → `Protocol(...)` ;
    /// 5. retourne `(Evaluation, NextStep)`.
    pub fn verify_mission(
        &self,
        mission_id: &str,
        candidate_sha: &str,
    ) -> Result<(Evaluation, NextStep), ServiceError> {
        todo!("implémenter par le sous-agent orchestration")
    }
}