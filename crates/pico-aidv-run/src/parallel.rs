//! **Parallel** Do by waves: all tickets ready at a given time
//! (dependencies `Accepted`) execute their code-writing phase in
//! parallel (one thread + one worktree per ticket); the facade then serializes
//! commit → sandbox checks → evidences → transitions (single-writer journal).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;

use pico_aidv::graph::topological_order;
use pico_aidv::model::{
    CheckResult, Evidence, EventKind, MissionRecord, MissionState, Ticket, TicketState,
};
use pico_aidv::verify::NextStep;
use pico_tools::git_ops::{validate_branch_name, GitWorkspace};
use pico_tools::sandbox::{probe_sandbox, run_isolated};

use crate::auto::checks_from_contract;
use crate::coder::{CoderContext, CoderReport, TicketCoder};
use crate::report::render_text;
use crate::{
    append_engine_event, build_evidence, now_unix_timestamp, unique_evidence_id, CheckRun,
    MissionService, ServiceError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveOutcome {
    pub ticket_ids: Vec<String>,
    pub accepted: Vec<String>,
    /// Tickets back to `Ready` (failed checks, retry possible).
    pub failed: Vec<String>,
    /// Tickets `Blocked` (Coder error or isolation unavailable).
    pub blocked: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AutoParallelOutcome {
    pub waves: Vec<WaveOutcome>,
    /// SHA of the last accepted ticket in topological order (integrated candidate).
    pub final_sha: Option<String>,
    pub next_step: Option<NextStep>,
    pub verified: bool,
    pub report_text: String,
}

/// State of a ticket prepared for a wave: snapshot before the wave (to
/// detect progress), journaled `Running` ticket, and Coder context.
struct PreparedTicket {
    ticket_id: String,
    worktree: PathBuf,
    running: Ticket,
    attempt: u32,
    original: Ticket,
    ctx: CoderContext,
}

/// Deterministic summary of the `Failed` evidences already journaled for a
/// ticket (in journal order): one `<check_id>: <observed>` line per evidence.
/// `None` if there is no `Failed` evidence for this ticket.
fn feedback_for_ticket(record: &MissionRecord, ticket_id: &str) -> Option<String> {
    let lines: Vec<String> = record
        .evidences
        .iter()
        .filter(|ev| ev.ticket_id.as_deref() == Some(ticket_id))
        .filter_map(|ev| match &ev.result {
            CheckResult::Failed { observed, .. } => {
                Some(format!("{}: {observed}", ev.check_id))
            }
            CheckResult::Passed | CheckResult::NotRun { .. } => None,
        })
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

/// Base of a ticket: `record.base_sha` if it has no dependency, otherwise the
/// candidate SHA of the last `Accepted` dependency in topological order
/// (v1 limitation documented for multiple dependencies: no multi-branch
/// merge, the base is the last accepted dependent).
fn base_for_ticket(
    record: &MissionRecord,
    order: &[String],
    ticket: &Ticket,
) -> Result<String, ServiceError> {
    if ticket.depends_on.is_empty() {
        return Ok(record.base_sha.clone());
    }
    let dependencies: BTreeSet<&str> = ticket.depends_on.iter().map(String::as_str).collect();
    let mut base: Option<String> = None;
    for dependency_id in order {
        if !dependencies.contains(dependency_id.as_str()) {
            continue;
        }
        let Some(dependency) = record.tickets.iter().find(|t| &t.id == dependency_id) else {
            continue;
        };
        if dependency.state == TicketState::Accepted {
            let sha = dependency.candidate_sha.clone().ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "ticket {}: dependency {dependency_id} accepted without candidate SHA",
                    ticket.id
                ))
            })?;
            base = Some(sha);
        }
    }
    base.ok_or_else(|| {
        ServiceError::Protocol(format!(
            "ticket {}: no accepted dependency provides a base",
            ticket.id
        ))
    })
}

/// Result of an isolated check in `CheckResult` format (same schema as
/// `run_ticket` / `run_ticket_with_coder`).
fn evaluate_check_output(
    worktree: &std::path::Path,
    check: &CheckRun,
    sandbox: &pico_tools::sandbox::SandboxConfig,
) -> Result<CheckResult, ServiceError> {
    let output = run_isolated(worktree, &check.argv, &check.env, sandbox)?;
    Ok(if output.timed_out {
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
    })
}

impl MissionService {
    /// See design doc `docs/aidv-mode-design.md` §4 and the detail below.
    ///
    /// 1. validates: phase `Do`, contract required, `checks_from_contract` non-empty,
    ///    ≥ 1 ticket, `max_attempts ≥ 1` (otherwise `Protocol`);
    /// 2. `order = topological_order(tickets)`;
    /// 3. wave loop (guard: at most `max_attempts * tickets.len()` waves):
    ///    - `ready` = tickets (in `order`) whose `depends_on` are all
    ///      `Accepted`, state `Planned|Open|Ready`, with `attempt < max_attempts`;
    ///    - if there are no ready tickets → end of loop;
    ///    - SERIAL preparation: promotions `Planned→Open→Ready`,
    ///      branch `aidv-<mission>-<ticket>` (validated), worktree
    ///      `worktree_root/<mission>-<ticket>` created if it does not exist
    ///      (`add_worktree` with `base`: if `depends_on` empty → `record.base_sha`
    ///      otherwise SHA of the last (`order`) `Accepted` dependent — v1
    ///      limitation documented for multiple dependencies), then
    ///      `TicketUpserted(Running, attempt+1, worktree, candidate_sha: None)`;
    ///    - PARALLEL phase: `std::thread::scope` + one thread per ready ticket;
    ///      each thread builds a `CoderContext` (Running ticket snapshot,
    ///      `attempt`, `feedback` = summary of the ticket's previous `Failed`
    ///      evidences otherwise `None`) and calls `coder.implement(&ctx)`;
    ///    - SERIAL finishing per ticket (in wave order):
    ///      `Err(e)` → `TicketUpserted(Blocked{reason: format!("coder: {e}")})`;
    ///      `Ok` → commit if necessary (`commit_all`), `sha = head_sha`, checks
    ///      `probe_sandbox`/`run_isolated` + `Evidence` per check (same schema
    ///      as `run_ticket_with_coder`, current `contract_revision`),
    ///      `TicketUpserted(Checking, candidate_sha Some(sha))` then `Accepted` if
    ///      all pass otherwise `Ready`; isolation unavailable → `NotRun` +
    ///      `Blocked` (fail-closed);
    ///    - if no acceptance in the wave and no state change (neither
    ///      `TicketState`, nor `attempt` counter of a wave ticket) → end;
    /// 4. if ALL tickets are `Accepted`: mission-level evidences
    ///    (`ticket_id: None`) of all `checks` on the final SHA (worktree of the
    ///    last ticket of `order`), then `verify_mission(mission, &final)`;
    ///    `next_step: Some(...)`, `verified`, `report_text`
    ///    (`render_text(&self.report(mission, Some(&final))?)`); otherwise
    ///    `next_step: None`, `verified: false`, `report_text` of the current report.
    ///
    /// The Coder is borrowed via `&(dyn TicketCoder + Sync)`: the trait object
    /// carries the `Sync` auto-trait, which makes the borrow `Send` and allows
    /// sharing it between the wave threads without modifying `coder.rs`. All
    /// journal writes and all reloads happen in the main thread; the threads
    /// only call `coder.implement`.
    pub fn auto_run_tickets_parallel(
        &self,
        mission_id: &str,
        coder: &(dyn TicketCoder + Sync),
        max_attempts: u32,
    ) -> Result<AutoParallelOutcome, ServiceError> {
        // 1. Protocol preconditions (in documented order).
        let record = self.load(mission_id)?;
        if record.state != MissionState::Do {
            return Err(ServiceError::Protocol(format!(
                "auto_run_tickets_parallel requires phase Do, current state {:?}",
                record.state
            )));
        }
        let contract = record.contract.as_ref().ok_or_else(|| {
            ServiceError::Protocol(format!(
                "mission {mission_id} without contract: cannot execute the tickets"
            ))
        })?;
        let checks = checks_from_contract(contract);
        if checks.is_empty() {
            return Err(ServiceError::Protocol(format!(
                "mission {mission_id}: no executable check in the contract"
            )));
        }
        if record.tickets.is_empty() {
            return Err(ServiceError::Protocol(format!(
                "mission {mission_id}: no ticket to execute"
            )));
        }
        if max_attempts == 0 {
            return Err(ServiceError::Protocol(
                "auto_run_tickets_parallel requires max_attempts >= 1".to_string(),
            ));
        }

        // 2. Deterministic topological order.
        let order = topological_order(&record.tickets)?;
        let max_waves = (max_attempts as usize).saturating_mul(order.len());
        let mut waves: Vec<WaveOutcome> = Vec::new();

        // 3. Wave loop.
        while waves.len() < max_waves {
            let record = self.load(mission_id)?;

            // Ready tickets: all dependencies `Accepted`, executable state,
            // remaining attempts.
            let ready: Vec<Ticket> = order
                .iter()
                .filter_map(|ticket_id| {
                    let ticket = record.tickets.iter().find(|t| &t.id == ticket_id)?;
                    if !matches!(
                        ticket.state,
                        TicketState::Planned | TicketState::Open | TicketState::Ready
                    ) {
                        return None;
                    }
                    if ticket.attempt >= max_attempts {
                        return None;
                    }
                    let dependencies_accepted = ticket.depends_on.iter().all(|dependency| {
                        record
                            .tickets
                            .iter()
                            .find(|t| &t.id == dependency)
                            .map(|t| t.state == TicketState::Accepted)
                            .unwrap_or(false)
                    });
                    if !dependencies_accepted {
                        return None;
                    }
                    Some(ticket.clone())
                })
                .collect();
            if ready.is_empty() {
                break;
            }

            let contract_revision = record
                .contract
                .as_ref()
                .ok_or_else(|| {
                    ServiceError::Protocol(format!(
                        "mission {mission_id} without contract: cannot record evidences"
                    ))
                })?
                .revision;
            let contract_goal = record.contract.as_ref().map(|c| c.goal.clone());
            let mut next_seq = record.last_sequence + 1;
            let mut used_ids: BTreeSet<String> =
                record.evidences.iter().map(|ev| ev.id.clone()).collect();
            let mut prepared: Vec<PreparedTicket> = Vec::with_capacity(ready.len());

            // SERIAL preparation: promotions, worktree, TicketUpserted(Running).
            for ticket in &ready {
                let base = base_for_ticket(&record, &order, ticket)?;
                let branch = format!("aidv-{mission_id}-{}", ticket.id);
                validate_branch_name(&branch)?;
                let worktree = self
                    .config
                    .worktree_root
                    .join(format!("{mission_id}-{}", ticket.id));
                let worktree_str = worktree
                    .to_str()
                    .ok_or_else(|| {
                        ServiceError::Protocol("non-UTF-8 worktree path".to_string())
                    })?
                    .to_string();

                // Legal promotions Planned → Open → Ready.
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

                // Worktree created on first attempt, reused on retry.
                if !worktree.exists() {
                    let repo =
                        GitWorkspace::new(&self.config.repo_root, self.config.git.clone());
                    repo.add_worktree(&worktree, &branch, Some(&base))?;
                }

                let mut running = current;
                running.state = TicketState::Running;
                running.attempt = running.attempt.saturating_add(1);
                running.worktree = Some(worktree_str);
                running.candidate_sha = None;
                append_engine_event(
                    &self.store,
                    mission_id,
                    &mut next_seq,
                    EventKind::TicketUpserted {
                        ticket: running.clone(),
                    },
                )?;

                let attempt = running.attempt;
                let feedback = feedback_for_ticket(&record, &ticket.id);
                let ctx = CoderContext {
                    mission_id: mission_id.to_string(),
                    ticket_id: ticket.id.clone(),
                    worktree: worktree.clone(),
                    ticket: running.clone(),
                    contract_goal: contract_goal.clone(),
                    attempt,
                    feedback,
                };
                prepared.push(PreparedTicket {
                    ticket_id: ticket.id.clone(),
                    worktree,
                    running,
                    attempt,
                    original: ticket.clone(),
                    ctx,
                });
            }

            // PARALLEL phase: one thread per ticket, results stored by index.
            let results: Mutex<Vec<Option<Result<CoderReport, String>>>> =
                Mutex::new((0..prepared.len()).map(|_| None).collect());
            std::thread::scope(|scope| {
                for (index, item) in prepared.iter().enumerate() {
                    let results = &results;
                    let ctx = &item.ctx;
                    scope.spawn(move || {
                        let outcome = coder.implement(ctx);
                        if let Ok(mut slots) = results.lock() {
                            slots[index] = Some(outcome);
                        }
                    });
                }
            });
            let mut results = results
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            // SERIAL finishing in wave order: commit, checks,
            // evidences and transitions — the journal has a single writer.
            let mut wave = WaveOutcome {
                ticket_ids: prepared
                    .iter()
                    .map(|item| item.ticket_id.clone())
                    .collect(),
                accepted: Vec::new(),
                failed: Vec::new(),
                blocked: Vec::new(),
            };
            let mut state_changed = false;

            for (index, item) in prepared.iter().enumerate() {
                let coder_result = results[index].take().ok_or_else(|| {
                    ServiceError::Protocol(format!(
                        "auto_run_tickets_parallel: no Coder result for {}",
                        item.ticket_id
                    ))
                })?;

                match coder_result {
                    Err(error) => {
                        let reason = format!("coder: {error}");
                        let mut blocked = item.running.clone();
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
                        wave.blocked.push(item.ticket_id.clone());
                        if blocked.state != item.original.state
                            || blocked.attempt != item.original.attempt
                        {
                            state_changed = true;
                        }
                    }
                    Ok(_report) => {
                        let workspace =
                            GitWorkspace::new(&item.worktree, self.config.git.clone());
                        if !workspace.is_clean()? {
                            workspace.commit_all(&format!(
                                "aidv: {} attempt {}",
                                item.ticket_id, item.attempt
                            ))?;
                        }
                        let sha = workspace.head_sha()?;

                        // Checks under isolation, one evidence per check.
                        let mut all_passed = true;
                        let mut sandbox_failure: Option<String> = None;
                        for check in &checks {
                            let probe = probe_sandbox();
                            if !probe.available {
                                // Fail-closed: no execution, NotRun evidence.
                                let reason = probe.detail.clone();
                                let id = unique_evidence_id(
                                    &mut used_ids,
                                    mission_id,
                                    &item.ticket_id,
                                    &check.check_id,
                                    &sha,
                                );
                                let evidence = build_evidence(
                                    id,
                                    mission_id,
                                    &item.ticket_id,
                                    contract_revision,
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
                                sandbox_failure = Some(reason);
                                break;
                            }

                            let result = evaluate_check_output(
                                &item.worktree,
                                check,
                                &self.config.sandbox,
                            )?;
                            if !matches!(result, CheckResult::Passed) {
                                all_passed = false;
                            }
                            let id = unique_evidence_id(
                                &mut used_ids,
                                mission_id,
                                &item.ticket_id,
                                &check.check_id,
                                &sha,
                            );
                            let evidence = build_evidence(
                                id,
                                mission_id,
                                &item.ticket_id,
                                contract_revision,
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
                        }

                        if let Some(reason) = sandbox_failure {
                            let mut blocked = item.running.clone();
                            blocked.state = TicketState::Blocked {
                                reason: reason.clone(),
                            };
                            blocked.candidate_sha = Some(sha);
                            append_engine_event(
                                &self.store,
                                mission_id,
                                &mut next_seq,
                                EventKind::TicketUpserted {
                                    ticket: blocked.clone(),
                                },
                            )?;
                            wave.blocked.push(item.ticket_id.clone());
                            state_changed = true;
                            continue;
                        }

                        // Ticket → Checking (candidate SHA), then Accepted or Ready.
                        let mut checking = item.running.clone();
                        checking.state = TicketState::Checking;
                        checking.candidate_sha = Some(sha.clone());
                        append_engine_event(
                            &self.store,
                            mission_id,
                            &mut next_seq,
                            EventKind::TicketUpserted {
                                ticket: checking.clone(),
                            },
                        )?;

                        if all_passed {
                            let mut accepted = checking;
                            accepted.state = TicketState::Accepted;
                            append_engine_event(
                                &self.store,
                                mission_id,
                                &mut next_seq,
                                EventKind::TicketUpserted {
                                    ticket: accepted.clone(),
                                },
                            )?;
                            wave.accepted.push(item.ticket_id.clone());
                            state_changed = true;
                        } else {
                            let mut ready_ticket = checking;
                            ready_ticket.state = TicketState::Ready;
                            append_engine_event(
                                &self.store,
                                mission_id,
                                &mut next_seq,
                                EventKind::TicketUpserted {
                                    ticket: ready_ticket.clone(),
                                },
                            )?;
                            wave.failed.push(item.ticket_id.clone());
                            if ready_ticket.state != item.original.state
                                || ready_ticket.attempt != item.original.attempt
                            {
                                state_changed = true;
                            }
                        }
                    }
                }
            }

            let accepted_empty = wave.accepted.is_empty();
            waves.push(wave);
            if accepted_empty && !state_changed {
                break;
            }
        }

        // 4. All tickets accepted → mission-level evidences on the final SHA,
        // then verification and report at the candidate SHA.
        let record = self.load(mission_id)?;
        let all_accepted = order.iter().all(|ticket_id| {
            record
                .tickets
                .iter()
                .any(|t| &t.id == ticket_id && t.state == TicketState::Accepted)
        });

        if all_accepted {
            let last_ticket_id = order.last().ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "mission {mission_id}: empty topological order for the final evidences"
                ))
            })?;
            let last_ticket = record
                .tickets
                .iter()
                .find(|t| &t.id == last_ticket_id)
                .ok_or_else(|| {
                    ServiceError::Protocol(format!(
                        "ticket not found in mission {mission_id}: {last_ticket_id}"
                    ))
                })?;
            let final_sha = last_ticket.candidate_sha.clone().ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "ticket {last_ticket_id} accepted without candidate SHA in {mission_id}"
                ))
            })?;
            let worktree = last_ticket
                .worktree
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    self.config
                        .worktree_root
                        .join(format!("{mission_id}-{last_ticket_id}"))
                });
            let contract = record.contract.as_ref().ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "mission {mission_id} without contract: cannot record the final evidences"
                ))
            })?;
            let mut used_ids: BTreeSet<String> =
                record.evidences.iter().map(|ev| ev.id.clone()).collect();
            let mut next_seq = record.last_sequence + 1;

            for check in &checks {
                let probe = probe_sandbox();
                let result = if !probe.available {
                    CheckResult::NotRun {
                        reason: probe.detail.clone(),
                    }
                } else {
                    evaluate_check_output(&worktree, check, &self.config.sandbox)?
                };
                let id = unique_evidence_id(
                    &mut used_ids,
                    mission_id,
                    "mission",
                    &check.check_id,
                    &final_sha,
                );
                let evidence = Evidence {
                    artifact_ref: format!("log://{id}"),
                    id: id.clone(),
                    mission_id: mission_id.to_string(),
                    ticket_id: None,
                    contract_revision: contract.revision,
                    sha: final_sha.clone(),
                    check_id: check.check_id.clone(),
                    criteria_ids: check.criteria_ids.clone(),
                    result,
                    timestamp: now_unix_timestamp(),
                };
                append_engine_event(
                    &self.store,
                    mission_id,
                    &mut next_seq,
                    EventKind::EvidenceRecorded { evidence },
                )?;
            }

            let (_evaluation, next_step) = self.verify_mission(mission_id, &final_sha)?;
            let verified = matches!(next_step, NextStep::Verified);
            let report = self.report(mission_id, Some(&final_sha))?;
            return Ok(AutoParallelOutcome {
                waves,
                final_sha: Some(final_sha),
                next_step: Some(next_step),
                verified,
                report_text: render_text(&report),
            });
        }

        // Not all tickets accepted: no verification, current report.
        let final_sha = order.iter().rev().find_map(|ticket_id| {
            record
                .tickets
                .iter()
                .find(|t| &t.id == ticket_id && t.state == TicketState::Accepted)
                .and_then(|t| t.candidate_sha.clone())
        });
        let report = self.report(mission_id, None)?;
        Ok(AutoParallelOutcome {
            waves,
            final_sha,
            next_step: None,
            verified: false,
            report_text: render_text(&report),
        })
    }
}