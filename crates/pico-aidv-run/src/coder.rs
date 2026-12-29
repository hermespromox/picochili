//! **Coder** loop: a sub-agent (or a fake in tests) writes the code in the
//! ticket worktree; the facade commits, executes the mandatory checks,
//! journals the evidences and, on failure, sends the check feedback back
//! to the Coder for a next attempt. Number of attempts is **bounded**.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use pico_aidv::model::{CheckResult, EventKind, Ticket, TicketState};
use pico_tools::git_ops::GitWorkspace;
use pico_tools::sandbox::{probe_sandbox, run_isolated};

use crate::{
    append_engine_event, build_evidence, unique_evidence_id, CheckRun, MissionService,
    ServiceError, TicketRunOutcome,
};

/// Context passed to the Coder at each attempt.
#[derive(Debug, Clone)]
pub struct CoderContext {
    pub mission_id: String,
    pub ticket_id: String,
    /// Ticket worktree (the Coder writes here only).
    pub worktree: PathBuf,
    /// Ticket snapshot at the current attempt.
    pub ticket: Ticket,
    /// Current contract goal (None if absent).
    pub contract_goal: Option<String>,
    /// Attempt number (1, 2, ...).
    pub attempt: u32,
    /// Feedback from the failed checks of the previous attempt (None on the 1st try).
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

/// The Coder is injected: an LLM sub-agent in production, a fake in tests.
pub trait TicketCoder {
    fn implement(&self, ctx: &CoderContext) -> Result<CoderReport, String>;
}

impl MissionService {
    /// Runs a ticket with the Coder loop:
    /// 1. `max_attempts >= 1` (otherwise `Protocol`);
    /// 2. mission in phase `Do`, ticket exists, state `Planned`/`Open`/`Ready`
    ///    (promotion `Planned → Open → Ready` via events if needed);
    /// 3. creates the worktree if it does not already exist (`git_ops::add_worktree`),
    ///    otherwise reuses the one from the previous attempt;
    /// 4. for each attempt (global ticket `attempt` counter incremented):
    ///    a. `TicketUpserted(Running, attempt+1, worktree, candidate_sha)`;
    ///    b. `coder.implement(&CoderContext{ attempt, feedback, ... })`: if `Err(e)`
    ///       → `TicketUpserted(Blocked{reason: format!("coder: {e}")})`,
    ///       return `TicketRunOutcome { passed: false, blocked: true, ... }`;
    ///    c. commits the whole worktree (`GitWorkspace::new(worktree,
    ///       cfg).commit_all("aidv: <ticket_id> attempt N")`); if the tree is
    ///       clean (nothing to commit), do not fail: continue;
    ///    d. candidate SHA = worktree `head_sha()`; for each `CheckRun`
    ///       (in order) executes `run_isolated` and journals an `Evidence`
    ///       (same schema as `run_ticket`: `Passed` if exit 0 without timeout,
    ///       otherwise `Failed{expected:"exit 0", observed}`; `NotRun` +
    ///       `Blocked` if isolation is unavailable → immediate return
    ///       `blocked: true`);
    ///    e. `TicketUpserted(Checking, candidate_sha = sha)` then
    ///       `TicketUpserted(Accepted)` if all pass → return
    ///       `TicketRunOutcome { passed: true, ... }`;
    ///       otherwise `TicketUpserted(Ready)` and:
    ///       - if attempts remain: `feedback` = deterministic summary of the
    ///         failures (one line per failed check: `"<check_id>: <observed>"`),
    ///         and next attempt;
    ///       - otherwise return `TicketRunOutcome { passed: false, blocked: false, ... }`.
    /// `evidence_ids` contains the evidences of ALL attempts.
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
        // (a) Parameters and protocol preconditions.
        if max_attempts == 0 {
            return Err(ServiceError::Protocol(
                "run_ticket_with_coder requires max_attempts >= 1".to_string(),
            ));
        }
        let record = self.store.replay(mission_id)?;
        if record.state != pico_aidv::model::MissionState::Do {
            return Err(ServiceError::Protocol(format!(
                "run_ticket_with_coder requires phase Do, current state {:?}",
                record.state
            )));
        }
        let ticket = record
            .tickets
            .iter()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "unknown ticket in mission {mission_id}: {ticket_id}"
                ))
            })?;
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

        let mut next_seq = record.last_sequence + 1;

        // (b) Possible promotion to Ready (Planned → Open → Ready).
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

        // (c) Worktree: created if it does not exist, reused otherwise (retry).
        if !worktree_path.exists() {
            let repo = GitWorkspace::new(&self.config.repo_root, self.config.git.clone());
            repo.add_worktree(worktree_path, branch, Some(base))?;
        }
        let workspace = GitWorkspace::new(worktree_path, self.config.git.clone());

        // (d) Unique evidence identifiers across the whole journal.
        let mut used_ids: BTreeSet<String> =
            record.evidences.iter().map(|ev| ev.id.clone()).collect();
        let mut evidence_ids: Vec<String> = Vec::new();
        let mut feedback: Option<String> = None;
        let contract_goal = record.contract.as_ref().map(|c| c.goal.clone());

        for tentative in 1..=max_attempts {
            // a. Ticket → Running (all fields copied, attempt incremented).
            let mut running = current.clone();
            running.state = TicketState::Running;
            running.attempt = running.attempt.saturating_add(1);
            running.worktree = Some(worktree_str.to_string());
            running.candidate_sha = None;
            append_engine_event(
                &self.store,
                mission_id,
                &mut next_seq,
                EventKind::TicketUpserted {
                    ticket: running.clone(),
                },
            )?;

            let ctx = CoderContext {
                mission_id: mission_id.to_string(),
                ticket_id: ticket_id.to_string(),
                worktree: worktree_path.to_path_buf(),
                ticket: running.clone(),
                contract_goal: contract_goal.clone(),
                attempt: running.attempt,
                feedback: feedback.clone(),
            };

            // b. The Coder writes in the worktree; a failure blocks the ticket.
            if let Err(e) = coder.implement(&ctx) {
                let reason = format!("coder: {e}");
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

            // c. Commit the whole worktree, unless the tree is already clean.
            if !workspace.is_clean()? {
                workspace.commit_all(&format!("aidv: {ticket_id} attempt {tentative}"))?;
            }
            let sha = workspace.head_sha()?;

            // d. Checks under isolation, in order, evidences journaled.
            let mut all_passed = true;
            let mut failures: Vec<String> = Vec::new();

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
                    blocked.candidate_sha = Some(sha.clone());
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

                let output =
                    run_isolated(worktree_path, &check.argv, &check.env, &self.config.sandbox)?;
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
                match &result {
                    CheckResult::Passed => {}
                    CheckResult::Failed { observed, .. } => {
                        all_passed = false;
                        failures.push(format!("{}: {observed}", check.check_id));
                    }
                    CheckResult::NotRun { .. } => {
                        all_passed = false;
                        failures.push(format!("{check_id}: notrun", check_id = check.check_id));
                    }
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

            // e. Ticket → Checking (candidate SHA), then Accepted or Ready.
            let mut checking = running.clone();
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
                return Ok(TicketRunOutcome {
                    ticket_state: accepted.state,
                    evidence_ids,
                    passed: true,
                    blocked: false,
                });
            }

            let mut ready = checking;
            ready.state = TicketState::Ready;
            append_engine_event(
                &self.store,
                mission_id,
                &mut next_seq,
                EventKind::TicketUpserted {
                    ticket: ready.clone(),
                },
            )?;
            current = ready;

            if tentative < max_attempts {
                feedback = Some(failures.join("\n"));
            } else {
                return Ok(TicketRunOutcome {
                    ticket_state: current.state.clone(),
                    evidence_ids,
                    passed: false,
                    blocked: false,
                });
            }
        }

        // Unreachable: max_attempts >= 1 and the loop returns on each
        // attempt (success, blockage or exhaustion).
        Err(ServiceError::Protocol(
            "Coder loop ended without outcome".to_string(),
        ))
    }
}