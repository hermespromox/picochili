//! AIDV orchestration facade: connects the pure engine (`pico-aidv`), the
//! persistence layer (`pico_store::missions::MissionStore`), the git operations
//! (`pico_tools::git_ops`) and the isolated executor (`pico_tools::sandbox`).
//!
//! This is where the protocol becomes mechanically executable:
//! `start_mission` crosses the Itemize gate, `run_ticket` runs a ticket in its
//! worktree under isolation and records the evidences, `verify_mission` applies
//! the decision table and performs the transitions.
//!
//! No model, no network: purely deterministic and testable.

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
    /// State or parameter incompatible with the current phase.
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

/// Service configuration.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// Main repository (where branches/worktrees are created).
    pub repo_root: PathBuf,
    /// Root directory where the ticket worktrees are created.
    pub worktree_root: PathBuf,
    pub git: GitWriteConfig,
    pub sandbox: SandboxConfig,
}

/// A mandatory check to execute for a ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub check_id: String,
    /// Direct argv (no shell); e.g. ["/bin/sh", "-c", "test -f README.md"].
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Contract criteria covered by this evidence.
    pub criteria_ids: Vec<CriteriaId>,
}

/// Result of a ticket run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketRunOutcome {
    pub ticket_state: TicketState,
    pub evidence_ids: Vec<String>,
    /// All executed checks passed.
    pub passed: bool,
    /// Isolation unavailable: ticket blocked, no execution.
    pub blocked: bool,
}

pub struct MissionService {
    store: MissionStore,
    config: ServiceConfig,
}

/// Appends an engine event to the journal, advancing the sequence.
/// Any outcome other than `Appended` (duplicate ignored) is a protocol
/// violation for the facade: the expected event was not written.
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
            "event ignored as duplicate at sequence {sequence} for {mission_id}"
        ))),
    }
}

/// Unique evidence identifier in the journal: stable prefix
/// `ev:<mission>:<ticket>:<check>:<sha8>`, suffix `-N` in case of collision.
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

/// `unix:<secs>` timestamp (never panics if the clock is before the
/// epoch: falls back to 0).
fn now_unix_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

/// Builds a complete evidence for a check of a ticket.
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
    /// Opens the mission store and prepares the service.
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

    /// Loads and replays the mission.
    pub fn load(&self, mission_id: &str) -> Result<MissionRecord, ServiceError> {
        Ok(self.store.replay(mission_id)?)
    }

    /// Starts an AIDV mission and crosses the Itemize gate:
    /// 1. validates `contract` (mission_id must be `mission_id`, revision == 1,
    ///    `validate_contract`); all tickets must have
    ///    `mission_id == mission_id` and be `TicketState::Planned`;
    /// 2. validates the complete graph (`validate_graph(tickets, contract)` —
    ///    cycles, unknown deps, uncovered criteria) — **before any
    ///    write**: if validation fails, the journal stays intact;
    /// 3. journals in order: MissionCreated (mode Aidv, repo, owner,
    ///    base_sha), MissionTransitioned(Itemize), ContractRecorded,
    ///    TicketUpserted for each ticket, MissionTransitioned(Do);
    /// 4. returns the replayed `MissionRecord`.
    pub fn start_mission(
        &self,
        mission_id: &str,
        repo: &str,
        owner: &str,
        base_sha: &str,
        contract: &Contract,
        tickets: &[Ticket],
    ) -> Result<MissionRecord, ServiceError> {
        // (a) Full validation BEFORE any write: the Itemize gate
        // is crossed all-or-nothing, the journal stays intact if it fails.
        if contract.mission_id != mission_id {
            return Err(ServiceError::Protocol(format!(
                "contract mission_id ({}) differs from the mission ({mission_id})",
                contract.mission_id
            )));
        }
        if contract.revision != 1 {
            return Err(ServiceError::Protocol(format!(
                "starting a mission requires contract revision 1, found {}",
                contract.revision
            )));
        }
        validate_contract(contract)?;

        for ticket in tickets {
            if ticket.mission_id != mission_id {
                return Err(ServiceError::Protocol(format!(
                    "ticket {} attached to mission {} instead of {mission_id}",
                    ticket.id, ticket.mission_id
                )));
            }
            if ticket.state != TicketState::Planned {
                return Err(ServiceError::Protocol(format!(
                    "ticket {} must be Planned at startup, found {:?}",
                    ticket.id, ticket.state
                )));
            }
        }
        validate_graph(tickets, contract)?;

        // (b) Blank journal required: a startup never rewrites a mission.
        let events = self.store.load(mission_id)?;
        if !events.is_empty() {
            return Err(ServiceError::Protocol(format!(
                "mission {mission_id} already has a journal ({} events)",
                events.len()
            )));
        }
        let mut next_seq = next_sequence(&events);

        // (c) Ordered write of the complete startup.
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

        // (d) Replay to return the actually persisted state.
        Ok(self.store.replay(mission_id)?)
    }

    /// Runs a ready ticket (`TicketState::Ready`) in an isolated worktree:
    /// 1. the mission must be in phase `Do`, the ticket must exist; a ticket
    ///    that is `Planned` or `Open` (coming from Itemize) is promoted via
    ///    the legal transitions `Planned → Open → Ready`; any state other than
    ///    `Ready` (outside promotion) is refused (`Protocol`);
    /// 2. `git add_worktree(worktree_path, branch, Some(base))` (branch created
    ///    from `base`); candidate SHA = worktree head;
    /// 3. journals TicketUpserted(Running, attempt+1, worktree=path,
    ///    candidate_sha=sha);
    /// 4. for each `CheckRun` in order:
    ///    - if `probe_sandbox().available == false`: `NotRun` evidence for this
    ///      check, ticket → `Blocked`, `blocked = true`, immediate return
    ///      without executing the rest (fail-closed);
    ///    - otherwise `run_isolated(worktree, argv, env, sandbox)`: exit 0
    ///      without timeout → `Passed`; timeout or exit != 0 → `Failed{expected:
    ///      "exit 0", observed: ...}`;
    ///    - `Evidence`: unique id in the journal (stable prefix, suffix on
    ///      collision), mission_id, ticket_id Some, contract_revision =
    ///      current contract, sha = candidate SHA, check_id, criteria_ids,
    ///      artifact_ref = `log://<evidence_id>`, timestamp = `unix:<secs>`
    ///      (SystemTime since epoch), `EvidenceRecorded`;
    ///    - journals TicketUpserted(Checking, candidate_sha=sha) before the
    ///      final transition;
    /// 5. ticket: `Checking` → `Accepted` if all checks passed, otherwise
    ///    `Ready` (the diagnostic lives in the Failed evidences);
    ///    returns `TicketRunOutcome`.
    pub fn run_ticket(
        &self,
        mission_id: &str,
        ticket_id: &str,
        branch: &str,
        worktree_path: &Path,
        base: &str,
        checks: &[CheckRun],
    ) -> Result<TicketRunOutcome, ServiceError> {
        // (a) Protocol preconditions.
        let record = self.store.replay(mission_id)?;
        if record.state != MissionState::Do {
            return Err(ServiceError::Protocol(format!(
                "run_ticket requires phase Do, current state {:?}",
                record.state
            )));
        }
        let ticket = record
            .tickets
            .iter()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| {
                ServiceError::Protocol(format!("unknown ticket in mission {mission_id}: {ticket_id}"))
            })?;
        // A ticket is executable if it is already `Ready`, or still
        // `Planned`/`Open` (coming from Itemize): the facade then promotes it
        // via the legal transitions Planned → Open → Ready before launching it.
        // Any other state is refused (Protocol).
        if !matches!(
            ticket.state,
            TicketState::Planned | TicketState::Open | TicketState::Ready
        ) {
            return Err(ServiceError::Protocol(format!(
                "ticket {ticket_id} not ready (state {:?}, expected Planned, Open or Ready)",
                ticket.state
            )));
        }
        let contract = record.contract.as_ref().ok_or_else(|| {
            ServiceError::Protocol(format!(
                "mission {mission_id} without contract: cannot record evidences"
            ))
        })?;
        let worktree_str = worktree_path.to_str().ok_or_else(|| {
            ServiceError::Protocol("non-UTF-8 worktree path".to_string())
        })?;

        // (b) Worktree and candidate SHA.
        let repo = GitWorkspace::new(&self.config.repo_root, self.config.git.clone());
        repo.add_worktree(worktree_path, branch, Some(base))?;
        let workspace = GitWorkspace::new(worktree_path, self.config.git.clone());
        let sha = workspace.head_sha()?;

        let mut next_seq = record.last_sequence + 1;

        // Possible promotion to Ready, respecting the legal
        // transitions (Planned → Open → Ready).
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

        // (d) Ticket → Running (all fields copied, attempt incremented).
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

        // (e) Execution of checks under isolation and recording of evidences.
        let mut used_ids: BTreeSet<String> =
            record.evidences.iter().map(|ev| ev.id.clone()).collect();
        let mut evidence_ids: Vec<String> = Vec::new();
        let mut all_passed = true;

        for check in checks {
            let probe = probe_sandbox();
            if !probe.available {
                // Fail-closed: no execution, NotRun evidence then blocked
                // ticket, immediate return.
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

        // Ticket → Checking then Accepted / Back to Ready according to results.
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

    /// Applies the decision table to candidate `candidate_sha` and performs
    /// the transitions:
    /// 1. loads the mission (contract required, otherwise `Protocol`);
    /// 2. if the current state is `Do`, transitions to `Verify`;
    /// 3. `evaluate_mission(contract, evidences, candidate_sha)` then `decide`;
    /// 4. `Verified` → transition `Verify` → `Verified`;
    ///    `ReturnToDo{..}` → transition `Verify` → `Do`;
    ///    `Blocked{reason}` → transition `Verify` → `Blocked{phase: Verify, ..}`;
    ///    other (`ReturnToItemize`/`ReturnToAsk`, never produced by `decide`)
    ///    → `Protocol(...)`;
    /// 5. returns `(Evaluation, NextStep)`.
    pub fn verify_mission(
        &self,
        mission_id: &str,
        candidate_sha: &str,
    ) -> Result<(Evaluation, NextStep), ServiceError> {
        let record = self.store.replay(mission_id)?;
        let contract = record.contract.as_ref().ok_or_else(|| {
            ServiceError::Protocol(format!(
                "mission {mission_id} without contract: Verify impossible"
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
                    "Verify requires a mission in phase Do or Verify, current state {:?}",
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
                    "ReturnToItemize decision not supported by the facade: {reason}"
                )));
            }
            NextStep::ReturnToAsk { reason } => {
                return Err(ServiceError::Protocol(format!(
                    "ReturnToAsk decision not supported by the facade: {reason}"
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

    /// Builds a mission report (read-only) via
    /// `report::build_report`. `candidate_sha` None → default report SHA
    /// (last evidence / record).
    pub fn report(
        &self,
        mission_id: &str,
        candidate_sha: Option<&str>,
    ) -> Result<report::MissionReport, ServiceError> {
        let record = self.load(mission_id)?;
        Ok(report::build_report(&record, candidate_sha))
    }
}