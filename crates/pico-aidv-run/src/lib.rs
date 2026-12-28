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

pub mod advisor;
pub mod ask_flow;
pub mod auto;
pub mod coder;
pub mod draft;
pub mod llmcoder;
pub mod parallel;
pub mod report;

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use pico_aidv::contract::{validate_contract, ContractError};
use pico_aidv::graph::{validate_graph, GraphError};
use pico_aidv::journal::{next_sequence, AppendOutcome};
use pico_aidv::model::{
    Actor, CheckResult, Contract, CriteriaId, Event, EventKind, Evidence, MissionMode,
    MissionPhase, MissionRecord, MissionState, Ticket, TicketState,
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

/// Ajoute un événement moteur au journal en avançant la séquence.
/// Tout autre résultat que `Appended` (doublon ignoré) est une violation du
/// protocole pour la façade : l'événement attendu n'a pas été écrit.
fn append_engine_event(
    store: &MissionStore,
    mission_id: &str,
    next_seq: &mut u64,
    kind: EventKind,
) -> Result<(), ServiceError> {
    let sequence = *next_seq;
    let event = Event {
        id: sequence,
        mission_id: mission_id.to_string(),
        sequence,
        actor: Actor::Engine,
        kind,
        operation_id: None,
    };
    match store.append(event)? {
        AppendOutcome::Appended => {
            *next_seq += 1;
            Ok(())
        }
        AppendOutcome::DuplicateIgnored => Err(ServiceError::Protocol(format!(
            "événement ignoré comme doublon à la séquence {sequence} pour {mission_id}"
        ))),
    }
}

/// Identifiant de preuve unique dans le journal : préfixe stable
/// `ev:<mission>:<ticket>:<check>:<sha8>`, suffixe `-N` en cas de collision.
fn unique_evidence_id(
    used: &mut BTreeSet<String>,
    mission_id: &str,
    ticket_id: &str,
    check_id: &str,
    sha: &str,
) -> String {
    let sha8: String = sha.chars().take(8).collect();
    let base = format!("ev:{mission_id}:{ticket_id}:{check_id}:{sha8}");
    let mut candidate = base.clone();
    let mut suffix: u64 = 2;
    while used.contains(&candidate) {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    used.insert(candidate.clone());
    candidate
}

/// Horodatage `unix:<secs>` (jamais de panique si l'horloge est antérieure à
/// l'epoch : on retombe alors sur 0).
fn now_unix_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

/// Construit une preuve complète pour un contrôle d'un ticket.
fn build_evidence(
    id: String,
    mission_id: &str,
    ticket_id: &str,
    contract_revision: u32,
    sha: &str,
    check: &CheckRun,
    result: CheckResult,
) -> Evidence {
    Evidence {
        artifact_ref: format!("log://{id}"),
        id,
        mission_id: mission_id.to_string(),
        ticket_id: Some(ticket_id.to_string()),
        contract_revision,
        sha: sha.to_string(),
        check_id: check.check_id.clone(),
        criteria_ids: check.criteria_ids.clone(),
        result,
        timestamp: now_unix_timestamp(),
    }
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
        Ok(self.store.replay(mission_id)?)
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
        // (a) Validation complète AVANT toute écriture : la barrière Itemize
        // est franchie tout ou rien, le journal reste intact si elle échoue.
        if contract.mission_id != mission_id {
            return Err(ServiceError::Protocol(format!(
                "mission_id du contrat ({}) différent de la mission ({mission_id})",
                contract.mission_id
            )));
        }
        if contract.revision != 1 {
            return Err(ServiceError::Protocol(format!(
                "un démarrage de mission exige la révision 1 du contrat, trouvé {}",
                contract.revision
            )));
        }
        validate_contract(contract)?;

        for ticket in tickets {
            if ticket.mission_id != mission_id {
                return Err(ServiceError::Protocol(format!(
                    "ticket {} rattaché à la mission {} au lieu de {mission_id}",
                    ticket.id, ticket.mission_id
                )));
            }
            if ticket.state != TicketState::Planned {
                return Err(ServiceError::Protocol(format!(
                    "ticket {} doit être Planned au démarrage, trouvé {:?}",
                    ticket.id, ticket.state
                )));
            }
        }
        validate_graph(tickets, contract)?;

        // (b) Journal vierge exigé : un démarrage ne réécrit pas une mission.
        let events = self.store.load(mission_id)?;
        if !events.is_empty() {
            return Err(ServiceError::Protocol(format!(
                "la mission {mission_id} possède déjà un journal ({} événements)",
                events.len()
            )));
        }
        let mut next_seq = next_sequence(&events);

        // (c) Écriture ordonnée du démarrage complet.
        append_engine_event(
            &self.store,
            mission_id,
            &mut next_seq,
            EventKind::MissionCreated {
                repo: repo.to_string(),
                owner: owner.to_string(),
                mode: MissionMode::Aidv,
                base_sha: base_sha.to_string(),
            },
        )?;
        append_engine_event(
            &self.store,
            mission_id,
            &mut next_seq,
            EventKind::MissionTransitioned {
                to: MissionState::Itemize,
            },
        )?;
        append_engine_event(
            &self.store,
            mission_id,
            &mut next_seq,
            EventKind::ContractRecorded {
                contract: contract.clone(),
            },
        )?;
        for ticket in tickets {
            append_engine_event(
                &self.store,
                mission_id,
                &mut next_seq,
                EventKind::TicketUpserted {
                    ticket: ticket.clone(),
                },
            )?;
        }
        append_engine_event(
            &self.store,
            mission_id,
            &mut next_seq,
            EventKind::MissionTransitioned {
                to: MissionState::Do,
            },
        )?;

        // (d) Rejeu pour retourner l'état réellement persisté.
        Ok(self.store.replay(mission_id)?)
    }

    /// Exécute un ticket prêt (`TicketState::Ready`) dans un worktree isolé :
    /// 1. la mission doit être en phase `Do`, le ticket exister ; un ticket
    ///    `Planned` ou `Open` (issu d'Itemize) est promu par les transitions
    ///    légales `Planned → Open → Ready` ; tout autre état que `Ready` (hors
    ///    promotion) est refusé (`Protocol`) ;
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
        // (a) Préconditions protocolaires.
        let record = self.store.replay(mission_id)?;
        if record.state != MissionState::Do {
            return Err(ServiceError::Protocol(format!(
                "run_ticket exige la phase Do, état courant {:?}",
                record.state
            )));
        }
        let ticket = record
            .tickets
            .iter()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| {
                ServiceError::Protocol(format!("ticket inconnu dans la mission {mission_id}: {ticket_id}"))
            })?;
        // Un ticket est exécutable s'il est déjà `Ready`, ou s'il est encore
        // `Planned`/`Open` (issu d'Itemize) : la façade le promeut alors par
        // les transitions légales Planned → Open → Ready avant de le lancer.
        // Tout autre état est refusé (Protocol).
        if !matches!(
            ticket.state,
            TicketState::Planned | TicketState::Open | TicketState::Ready
        ) {
            return Err(ServiceError::Protocol(format!(
                "ticket {ticket_id} non prêt (état {:?}, attendu Planned, Open ou Ready)",
                ticket.state
            )));
        }
        let contract = record.contract.as_ref().ok_or_else(|| {
            ServiceError::Protocol(format!(
                "mission {mission_id} sans contrat : impossible d'enregistrer des preuves"
            ))
        })?;
        let worktree_str = worktree_path.to_str().ok_or_else(|| {
            ServiceError::Protocol("chemin de worktree non UTF-8".to_string())
        })?;

        // (b) Worktree et SHA candidat.
        let repo = GitWorkspace::new(&self.config.repo_root, self.config.git.clone());
        repo.add_worktree(worktree_path, branch, Some(base))?;
        let workspace = GitWorkspace::new(worktree_path, self.config.git.clone());
        let sha = workspace.head_sha()?;

        let mut next_seq = record.last_sequence + 1;

        // Promotion éventuelle vers Ready, en respectant les transitions
        // légales (Planned → Open → Ready).
        let mut current = ticket.clone();
        if current.state == TicketState::Planned {
            current.state = TicketState::Open;
            append_engine_event(
                &self.store,
                mission_id,
                &mut next_seq,
                EventKind::TicketUpserted {
                    ticket: current.clone(),
                },
            )?;
        }
        if current.state == TicketState::Open {
            current.state = TicketState::Ready;
            append_engine_event(
                &self.store,
                mission_id,
                &mut next_seq,
                EventKind::TicketUpserted {
                    ticket: current.clone(),
                },
            )?;
        }

        // (d) Ticket → Running (tous les champs recopiés, attempt incrémenté).
        let mut running = current.clone();
        running.state = TicketState::Running;
        running.attempt = running.attempt.saturating_add(1);
        running.worktree = Some(worktree_str.to_string());
        running.candidate_sha = Some(sha.clone());
        append_engine_event(
            &self.store,
            mission_id,
            &mut next_seq,
            EventKind::TicketUpserted {
                ticket: running.clone(),
            },
        )?;

        // (e) Exécution des contrôles sous isolation et journalisation des preuves.
        let mut used_ids: BTreeSet<String> =
            record.evidences.iter().map(|ev| ev.id.clone()).collect();
        let mut evidence_ids: Vec<String> = Vec::new();
        let mut all_passed = true;

        for check in checks {
            let probe = probe_sandbox();
            if !probe.available {
                // Fail-closed : aucune exécution, preuve NotRun puis ticket
                // bloqué, retour immédiat.
                let reason = probe.detail.clone();
                let id = unique_evidence_id(
                    &mut used_ids,
                    mission_id,
                    ticket_id,
                    &check.check_id,
                    &sha,
                );
                let evidence = build_evidence(
                    id.clone(),
                    mission_id,
                    ticket_id,
                    contract.revision,
                    &sha,
                    check,
                    CheckResult::NotRun {
                        reason: reason.clone(),
                    },
                );
                append_engine_event(
                    &self.store,
                    mission_id,
                    &mut next_seq,
                    EventKind::EvidenceRecorded { evidence },
                )?;
                evidence_ids.push(id);

                let mut blocked = running.clone();
                blocked.state = TicketState::Blocked {
                    reason: reason.clone(),
                };
                append_engine_event(
                    &self.store,
                    mission_id,
                    &mut next_seq,
                    EventKind::TicketUpserted {
                        ticket: blocked.clone(),
                    },
                )?;
                return Ok(TicketRunOutcome {
                    ticket_state: blocked.state,
                    evidence_ids,
                    passed: false,
                    blocked: true,
                });
            }

            let output = run_isolated(worktree_path, &check.argv, &check.env, &self.config.sandbox)?;
            let result = if output.timed_out {
                CheckResult::Failed {
                    expected: "exit 0".to_string(),
                    observed: "timeout".to_string(),
                }
            } else if output.exit_code == Some(0) {
                CheckResult::Passed
            } else {
                CheckResult::Failed {
                    expected: "exit 0".to_string(),
                    observed: format!("exit {:?}", output.exit_code),
                }
            };
            if !matches!(result, CheckResult::Passed) {
                all_passed = false;
            }

            let id = unique_evidence_id(
                &mut used_ids,
                mission_id,
                ticket_id,
                &check.check_id,
                &sha,
            );
            let evidence = build_evidence(
                id.clone(),
                mission_id,
                ticket_id,
                contract.revision,
                &sha,
                check,
                result,
            );
            append_engine_event(
                &self.store,
                mission_id,
                &mut next_seq,
                EventKind::EvidenceRecorded { evidence },
            )?;
            evidence_ids.push(id);
        }

        // Ticket → Checking puis Accepté / Retour Ready selon les résultats.
        let mut checking = running.clone();
        checking.state = TicketState::Checking;
        append_engine_event(
            &self.store,
            mission_id,
            &mut next_seq,
            EventKind::TicketUpserted {
                ticket: checking.clone(),
            },
        )?;

        let final_state = if all_passed {
            TicketState::Accepted
        } else {
            TicketState::Ready
        };
        let mut finished = checking;
        finished.state = final_state;
        append_engine_event(
            &self.store,
            mission_id,
            &mut next_seq,
            EventKind::TicketUpserted {
                ticket: finished.clone(),
            },
        )?;

        Ok(TicketRunOutcome {
            ticket_state: finished.state,
            evidence_ids,
            passed: all_passed,
            blocked: false,
        })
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
        let record = self.store.replay(mission_id)?;
        let contract = record.contract.as_ref().ok_or_else(|| {
            ServiceError::Protocol(format!(
                "mission {mission_id} sans contrat : Verify impossible"
            ))
        })?;

        let mut next_seq = record.last_sequence + 1;
        match &record.state {
            MissionState::Do => {
                append_engine_event(
                    &self.store,
                    mission_id,
                    &mut next_seq,
                    EventKind::MissionTransitioned {
                        to: MissionState::Verify,
                    },
                )?;
            }
            MissionState::Verify => {}
            other => {
                return Err(ServiceError::Protocol(format!(
                    "Verify exige une mission en phase Do ou Verify, état courant {:?}",
                    other
                )));
            }
        }

        let evaluation = evaluate_mission(contract, &record.evidences, candidate_sha);
        let next_step = decide(&evaluation);

        let target = match &next_step {
            NextStep::Verified => MissionState::Verified,
            NextStep::ReturnToDo { .. } => MissionState::Do,
            NextStep::Blocked { reason } => MissionState::Blocked {
                phase: MissionPhase::Verify,
                reason: reason.clone(),
            },
            NextStep::ReturnToItemize { reason } => {
                return Err(ServiceError::Protocol(format!(
                    "décision ReturnToItemize non prise en charge par la façade: {reason}"
                )));
            }
            NextStep::ReturnToAsk { reason } => {
                return Err(ServiceError::Protocol(format!(
                    "décision ReturnToAsk non prise en charge par la façade: {reason}"
                )));
            }
        };

        append_engine_event(
            &self.store,
            mission_id,
            &mut next_seq,
            EventKind::MissionTransitioned { to: target },
        )?;

        Ok((evaluation, next_step))
    }

    /// Construit le rapport d'une mission (lecture seule) via
    /// `report::build_report`. `candidate_sha` None → SHA par défaut du
    /// rapport (dernière preuve / record).
    pub fn report(
        &self,
        mission_id: &str,
        candidate_sha: Option<&str>,
    ) -> Result<report::MissionReport, ServiceError> {
        let record = self.load(mission_id)?;
        Ok(report::build_report(&record, candidate_sha))
    }
}