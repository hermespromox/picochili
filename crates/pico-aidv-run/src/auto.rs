//! Orchestration automatique AIDV : composition **modèle injecté** (`ModelClient`)
//! → `draft` → journal (`ask_flow`/`close_ask`) → exécution (`run_ticket_with_coder`)
//! → preuves finales sur le SHA intégré → `verify_mission` → rapport.
//!
//! Aucun réseau ici : le client de modèle est un trait ; les tests utilisent
//! des réponses JSON canées.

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

/// Complétion texte unique (prompt → réponse texte du modèle).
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
    /// SHA du dernier ticket accepté (candidat intégré).
    pub final_sha: Option<String>,
    /// Décision du moteur si la vérification a été lancée (tous tickets acceptés).
    pub next_step: Option<NextStep>,
    pub verified: bool,
    /// Rendu `report::render_text` du rapport final.
    pub report_text: String,
}

/// Horodatage `unix:<secs>` pour les preuves au niveau mission (même schéma
/// que les preuves de ticket construites dans `lib.rs`).
fn now_unix_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

/// Construit les `CheckRun` depuis les `required_checks` du contrat : chaque
/// check avec `command: Some(cmd)` (non vide) devient
/// `argv = ["/bin/sh", "-c", cmd]`, `env = []`, `criteria_ids` = tous les
/// critères du contrat (dans l'ordre). Les checks sans commande sont omis.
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
            .map_err(|e| ServiceError::Protocol(format!("modèle: {e}")))?;
        let questions = parse_questions(&response)
            .map_err(|e| ServiceError::Protocol(format!("draft: {e}")))?;

        for question in &questions {
            self.ask_question(mission_id, question)?;
        }
        Ok(questions)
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
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "auto_itemize exige la phase Ask, état courant {:?}",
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
            .map_err(|e| ServiceError::Protocol(format!("modèle: {e}")))?;
        let contract = parse_contract(&contract_response, mission_id)
            .map_err(|e| ServiceError::Protocol(format!("draft: {e}")))?;

        let tickets_prompt_text = tickets_prompt(&ctx, &contract);
        let tickets_response = model
            .complete(&tickets_prompt_text)
            .map_err(|e| ServiceError::Protocol(format!("modèle: {e}")))?;
        let tickets = parse_tickets(&tickets_response, mission_id, &contract)
            .map_err(|e| ServiceError::Protocol(format!("draft: {e}")))?;

        self.close_ask(mission_id, &contract, &tickets)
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
        // (a) Préconditions protocolaires.
        let record = self.load(mission_id)?;
        if record.state != MissionState::Do {
            return Err(ServiceError::Protocol(format!(
                "auto_run_tickets exige la phase Do, état courant {:?}",
                record.state
            )));
        }
        let contract = record.contract.as_ref().ok_or_else(|| {
            ServiceError::Protocol(format!(
                "mission {mission_id} sans contrat : impossible d'exécuter les tickets"
            ))
        })?;
        let checks = checks_from_contract(contract);
        if checks.is_empty() {
            return Err(ServiceError::Protocol(format!(
                "mission {mission_id} : aucun contrôle exécutable dans le contrat"
            )));
        }
        if record.tickets.is_empty() {
            return Err(ServiceError::Protocol(format!(
                "mission {mission_id} : aucun ticket à exécuter"
            )));
        }
        let order = topological_order(&record.tickets)?;

        // (b) Chaîne d'exécution dans l'ordre topologique.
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
                        "ticket inconnu dans la mission {mission_id}: {ticket_id}"
                    ))
                })?;

            if ticket.state == TicketState::Accepted {
                // Ticket déjà accepté : on enchaîne sur son SHA candidat.
                let sha = ticket.candidate_sha.clone().ok_or_else(|| {
                    ServiceError::Protocol(format!(
                        "ticket {ticket_id} accepté sans SHA candidat dans {mission_id}"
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

            // Exécution du ticket dans son worktree dédié depuis `base`.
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

            // Rechargement pour lire l'état réellement journalisé du ticket.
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

        // (c) Tous acceptés : preuves mission-level sur le SHA intégré, puis
        // vérification et rapport au SHA candidat.
        if all_accepted {
            let worktree = last_worktree.ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "mission {mission_id} : worktree introuvable pour les preuves finales"
                ))
            })?;
            let record_for_evidence = self.load(mission_id)?;
            let contract = record_for_evidence.contract.as_ref().ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "mission {mission_id} sans contrat : impossible d'enregistrer les preuves finales"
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

        // (d) Échec ou blocage : pas de vérification, rapport courant.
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