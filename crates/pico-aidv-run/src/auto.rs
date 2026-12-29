//! AIDV automatic orchestration: composition of **injected model** (`ModelClient`)
//! → `draft` → journal (`ask_flow`/`close_ask`) → execution (`run_ticket_with_coder`)
//! → final evidences on the integrated SHA → `verify_mission` → report.
//!
//! No network here: the model client is a trait; tests use
//! canned JSON responses.

use std::collections::BTreeSet;
use std::path::PathBuf;

use pico_aidv::graph::topological_order;
use pico_aidv::model::{
    AskQuestion, CheckResult, Contract, Evidence, EventKind, MissionRecord, MissionState,
    TicketState,
};
use pico_aidv::verify::NextStep;
use pico_tools::git_ops::validate_branch_name;
use pico_tools::sandbox::{probe_sandbox, run_isolated};

use crate::coder::TicketCoder;
use crate::draft::{
    ask_questions_prompt, contract_prompt, parse_contract, parse_questions, parse_tickets,
    tickets_prompt, DraftContext,
};
use crate::report::render_text;
use crate::{
    append_engine_event, unique_evidence_id, CheckRun, MissionService, ServiceError,
};

/// Single text completion (prompt → model text response).
pub trait ModelClient: Send + Sync {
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
    /// SHA of the last accepted ticket (integrated candidate).
    pub final_sha: Option<String>,
    /// Engine decision if verification was launched (all tickets accepted).
    pub next_step: Option<NextStep>,
    pub verified: bool,
    /// `report::render_text` rendering of the final report.
    pub report_text: String,
}

/// `unix:<secs>` timestamp for mission-level evidences (same schema
/// as ticket evidences built in `lib.rs`).
fn now_unix_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

/// Builds the `CheckRun`s from the contract's `required_checks`: each
/// check with `command: Some(cmd)` (non-empty) becomes
/// `argv = ["/bin/sh", "-c", cmd]`, `env = []`, `criteria_ids` = all the
/// contract criteria (in order). Checks without command are omitted.
pub fn checks_from_contract(contract: &Contract) -> Vec<CheckRun> {
    let criteria_ids: Vec<String> = contract
        .criteria
        .iter()
        .map(|criterion| criterion.id.clone())
        .collect();
    contract
        .required_checks
        .iter()
        .filter_map(|required| {
            let command = required.command.as_deref()?;
            let trimmed = command.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(CheckRun {
                check_id: required.id.clone(),
                argv: vec!["/bin/sh".to_string(), "-c".to_string(), trimmed.to_string()],
                env: Vec::new(),
                criteria_ids: criteria_ids.clone(),
            })
        })
        .collect()
}

impl MissionService {
    /// `open_ask` then Ask by the model: `draft::ask_questions_prompt` →
    /// `model.complete` → `draft::parse_questions` → `ask_question` for
    /// each one. Model/draft errors → `ServiceError::Protocol`. Returns the
    /// asked questions, in order.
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
        let ctx = DraftContext {
            mission_id: mission_id.to_string(),
            repo: repo.to_string(),
            request: request.to_string(),
            repo_summary: repo_summary.to_string(),
        };
        self.open_ask(mission_id, repo, owner, base_sha)?;

        let prompt = ask_questions_prompt(&ctx);
        let response = model
            .complete(&prompt)
            .map_err(|e| ServiceError::Protocol(format!("model: {e}")))?;
        let questions = parse_questions(&response)
            .map_err(|e| ServiceError::Protocol(format!("draft: {e}")))?;

        for question in &questions {
            self.ask_question(mission_id, question)?;
        }
        Ok(questions)
    }

    /// Mission in phase `Ask` (with `record.questions` / `record.answers`
    /// already journaled): contract by the model (`contract_prompt` → `complete`
    /// → `parse_contract`), tickets by the model (`tickets_prompt` → `complete`
    /// → `parse_tickets`), then `close_ask` → `MissionRecord` in phase `Do`.
    /// Model/draft errors → `Protocol`.
    pub fn auto_itemize(
        &self,
        mission_id: &str,
        request: &str,
        repo_summary: &str,
        model: &dyn ModelClient,
    ) -> Result<MissionRecord, ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "auto_itemize requires phase Ask, current state {:?}",
                record.state
            )));
        }
        let ctx = DraftContext {
            mission_id: mission_id.to_string(),
            repo: record.repo.clone(),
            request: request.to_string(),
            repo_summary: repo_summary.to_string(),
        };

        let contract_prompt_text = contract_prompt(&ctx, &record.questions, &record.answers);
        let contract_response = model
            .complete(&contract_prompt_text)
            .map_err(|e| ServiceError::Protocol(format!("model: {e}")))?;
        let contract = parse_contract(&contract_response, mission_id)
            .map_err(|e| ServiceError::Protocol(format!("draft: {e}")))?;

        let tickets_prompt_text = tickets_prompt(&ctx, &contract);
        let tickets_response = model
            .complete(&tickets_prompt_text)
            .map_err(|e| ServiceError::Protocol(format!("model: {e}")))?;
        let tickets = parse_tickets(&tickets_response, mission_id, &contract)
            .map_err(|e| ServiceError::Protocol(format!("draft: {e}")))?;

        self.close_ask(mission_id, &contract, &tickets)
    }

    /// Runs all the tickets of a mission in phase `Do`:
    /// - order = `graph::topological_order(&record.tickets)`;
    /// - contract required; `checks = checks_from_contract(contract)` non-empty
    ///   otherwise `Protocol`; at least one ticket otherwise `Protocol`;
    /// - chain: `base = record.base_sha`; for each ticket in order:
    ///   if already `Accepted`, continue on its `candidate_sha`;
    ///   otherwise branch `aidv-<mission_id>-<ticket_id>` (safe branch names:
    ///   reuses `pico_tools::git_ops::validate_branch_name` to check),
    ///   worktree `config.worktree_root.join(format!("{mission_id}-{ticket_id}"))`,
    ///   `run_ticket_with_coder(..., coder, max_attempts)`; if not accepted
    ///   (failure/blocked) → immediate stop (following tickets do not run);
    ///   otherwise `base = candidate_sha`;
    /// - if all accepted: final evidences on the integrated SHA (final `base`):
    ///   executes each `check` of `checks` in the worktree of the last accepted
    ///   ticket via `pico_tools::sandbox::{probe_sandbox, run_isolated}` and
    ///   journals an `Evidence` **at mission level** (`ticket_id: None`,
    ///   current `contract_revision`, `sha` = integrated SHA, `result`
    ///   Passed/Failed/NotRun, unique id, `artifact_ref = "log://<id>"`,
    ///   `timestamp = unix:<secs>`); then `verify_mission(mission_id, &sha)`
    ///   → `next_step` / `verified`; if isolation is unavailable →
    ///   `NotRun` evidences (the engine will decide `Blocked`);
    /// - `report_text` = `report::render_text(&self.report(mission_id, Some(&sha))?)`.
    /// Without all tickets accepted: no call to `verify_mission`,
    /// `next_step: None`, `verified: false`, `report_text` of the current report
    /// (`self.report(mission_id, None)`).
    pub fn auto_run_tickets(
        &self,
        mission_id: &str,
        coder: &dyn TicketCoder,
        max_attempts: u32,
    ) -> Result<AutoRunOutcome, ServiceError> {
        // (a) Protocol preconditions.
        let record = self.load(mission_id)?;
        if record.state != MissionState::Do {
            return Err(ServiceError::Protocol(format!(
                "auto_run_tickets requires phase Do, current state {:?}",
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
        let order = topological_order(&record.tickets)?;

        // (b) Execution chain in topological order.
        let mut base = record.base_sha.clone();
        let mut last_accepted_sha: Option<String> = None;
        let mut last_worktree: Option<PathBuf> = None;
        let mut ticket_runs: Vec<TicketRunSummary> = Vec::with_capacity(order.len());
        let mut all_accepted = true;

        for ticket_id in &order {
            let current_record = self.load(mission_id)?;
            let ticket = current_record
                .tickets
                .iter()
                .find(|t| &t.id == ticket_id)
                .ok_or_else(|| {
                    ServiceError::Protocol(format!(
                        "unknown ticket in mission {mission_id}: {ticket_id}"
                    ))
                })?;

            if ticket.state == TicketState::Accepted {
                // Ticket already accepted: continue on its candidate SHA.
                let sha = ticket.candidate_sha.clone().ok_or_else(|| {
                    ServiceError::Protocol(format!(
                        "ticket {ticket_id} accepted without candidate SHA in {mission_id}"
                    ))
                })?;
                base = sha.clone();
                last_accepted_sha = Some(sha.clone());
                last_worktree = ticket
                    .worktree
                    .as_deref()
                    .map(PathBuf::from)
                    .or_else(|| {
                        Some(
                            self.config
                                .worktree_root
                                .join(format!("{mission_id}-{ticket_id}")),
                        )
                    });
                ticket_runs.push(TicketRunSummary {
                    ticket_id: ticket_id.clone(),
                    passed: true,
                    attempts: ticket.attempt,
                    candidate_sha: Some(sha),
                });
                continue;
            }

            // Execution of the ticket in its dedicated worktree from `base`.
            let branch = format!("aidv-{mission_id}-{ticket_id}");
            validate_branch_name(&branch)?;
            let worktree = self
                .config
                .worktree_root
                .join(format!("{mission_id}-{ticket_id}"));
            let outcome = self.run_ticket_with_coder(
                mission_id,
                ticket_id,
                &branch,
                &worktree,
                &base,
                &checks,
                coder,
                max_attempts,
            )?;

            // Reload to read the actually journaled state of the ticket.
            let after = self.load(mission_id)?;
            let finished = after.tickets.iter().find(|t| &t.id == ticket_id);
            let attempts = finished.map(|t| t.attempt).unwrap_or(0);
            let candidate_sha = finished.and_then(|t| t.candidate_sha.clone());
            ticket_runs.push(TicketRunSummary {
                ticket_id: ticket_id.clone(),
                passed: outcome.passed,
                attempts,
                candidate_sha: candidate_sha.clone(),
            });

            if !outcome.passed {
                all_accepted = false;
                break;
            }
            if let Some(sha) = candidate_sha {
                base = sha.clone();
                last_accepted_sha = Some(sha);
            }
            last_worktree = Some(worktree);
        }

        // (c) All accepted: mission-level evidences on the integrated SHA, then
        // verification and report at the candidate SHA.
        if all_accepted {
            let worktree = last_worktree.ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "mission {mission_id}: worktree not found for the final evidences"
                ))
            })?;
            let record_for_evidence = self.load(mission_id)?;
            let contract = record_for_evidence.contract.as_ref().ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "mission {mission_id} without contract: cannot record the final evidences"
                ))
            })?;
            let mut used_ids: BTreeSet<String> = record_for_evidence
                .evidences
                .iter()
                .map(|ev| ev.id.clone())
                .collect();
            let mut next_seq = record_for_evidence.last_sequence + 1;

            for check in &checks {
                let probe = probe_sandbox();
                let result = if !probe.available {
                    CheckResult::NotRun {
                        reason: probe.detail.clone(),
                    }
                } else {
                    let output =
                        run_isolated(&worktree, &check.argv, &check.env, &self.config.sandbox)?;
                    if output.timed_out {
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
                    }
                };

                let id = unique_evidence_id(
                    &mut used_ids,
                    mission_id,
                    "mission",
                    &check.check_id,
                    &base,
                );
                let evidence = Evidence {
                    artifact_ref: format!("log://{id}"),
                    id: id.clone(),
                    mission_id: mission_id.to_string(),
                    ticket_id: None,
                    contract_revision: contract.revision,
                    sha: base.clone(),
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

            let (_evaluation, next_step) = self.verify_mission(mission_id, &base)?;
            let verified = matches!(next_step, NextStep::Verified);
            let report = self.report(mission_id, Some(&base))?;
            return Ok(AutoRunOutcome {
                ticket_runs,
                final_sha: Some(base),
                next_step: Some(next_step),
                verified,
                report_text: render_text(&report),
            });
        }

        // (d) Failure or blockage: no verification, current report.
        let report = self.report(mission_id, None)?;
        Ok(AutoRunOutcome {
            ticket_runs,
            final_sha: last_accepted_sha,
            next_step: None,
            verified: false,
            report_text: render_text(&report),
        })
    }
}