//! Do **parallèle** par vagues : tous les tickets prêts à un instant donné
//! (dépendances `Accepted`) exécutent leur phase d'écriture de code en
//! parallèle (un thread + un worktree par ticket) ; la façade sérialise ensuite
//! commit → contrôles sandbox → preuves → transitions (journal à écrivain unique).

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

/// État d'un ticket préparé pour une vague : snapshot avant la vague (pour
/// détecter le progrès), ticket `Running` journalisé, et contexte Coder.
struct PreparedTicket {
    ticket_id: String,
    worktree: PathBuf,
    running: Ticket,
    attempt: u32,
    original: Ticket,
    ctx: CoderContext,
}

/// Résumé déterministe des preuves `Failed` déjà journalisées pour un ticket
/// (dans l'ordre du journal) : une ligne `<check_id>: <observed>` par preuve.
/// `None` s'il n'existe aucune preuve `Failed` pour ce ticket.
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

/// Base d'un ticket : `record.base_sha` s'il n'a aucune dépendance, sinon le SHA
/// candidat de la dernière dépendance `Accepted` dans l'ordre topologique
/// (limite v1 documentée pour les dépendances multiples : pas de merge
/// multi-branches, la base est le dernier dépendant accepté).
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
                    "ticket {} : dépendance {dependency_id} acceptée sans SHA candidat",
                    ticket.id
                ))
            })?;
            base = Some(sha);
        }
    }
    base.ok_or_else(|| {
        ServiceError::Protocol(format!(
            "ticket {} : aucune dépendance acceptée ne fournit de base",
            ticket.id
        ))
    })
}

/// Résultat d'un contrôle isolé au format `CheckResult` (même schéma que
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
    ///    - si aucune acceptation dans la vague et aucun changement d'état (ni
    ///      `TicketState`, ni compteur `attempt` d'un ticket de la vague) → fin ;
    /// 4. si TOUS les tickets sont `Accepted` : preuves mission-level
    ///    (`ticket_id: None`) de tous les `checks` sur le SHA final (worktree du
    ///    dernier ticket de `order`), puis `verify_mission(mission, &final)` ;
    ///    `next_step: Some(…)`, `verified`, `report_text`
    ///    (`render_text(&self.report(mission, Some(&final))?)`) ; sinon
    ///    `next_step: None`, `verified: false`, `report_text` du rapport courant.
    ///
    /// Le Coder est emprunté via `&(dyn TicketCoder + Sync) :` le trait objet
    /// porte l'auto-trait `Sync`, ce qui rend l'emprunt `Send` et permet de le
    /// partager entre les threads de la vague sans modifier `coder.rs`. Toutes
    /// les écritures au journal et tous les rechargements se font dans le
    /// thread principal ; les threads n'appellent que `coder.implement`.
    pub fn auto_run_tickets_parallel(
        &self,
        mission_id: &str,
        coder: &(dyn TicketCoder + Sync),
        max_attempts: u32,
    ) -> Result<AutoParallelOutcome, ServiceError> {
        // 1. Préconditions protocolaires (dans l'ordre documenté).
        let record = self.load(mission_id)?;
        if record.state != MissionState::Do {
            return Err(ServiceError::Protocol(format!(
                "auto_run_tickets_parallel exige la phase Do, état courant {:?}",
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
        if max_attempts == 0 {
            return Err(ServiceError::Protocol(
                "auto_run_tickets_parallel exige max_attempts >= 1".to_string(),
            ));
        }

        // 2. Ordre topologique déterministe.
        let order = topological_order(&record.tickets)?;
        let max_waves = (max_attempts as usize).saturating_mul(order.len());
        let mut waves: Vec<WaveOutcome> = Vec::new();

        // 3. Boucle de vagues.
        while waves.len() < max_waves {
            let record = self.load(mission_id)?;

            // Tickets prêts : dépendances toutes `Accepted`, état exécutable,
            // tentatives restantes.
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
                        "mission {mission_id} sans contrat : impossible d'enregistrer des preuves"
                    ))
                })?
                .revision;
            let contract_goal = record.contract.as_ref().map(|c| c.goal.clone());
            let mut next_seq = record.last_sequence + 1;
            let mut used_ids: BTreeSet<String> =
                record.evidences.iter().map(|ev| ev.id.clone()).collect();
            let mut prepared: Vec<PreparedTicket> = Vec::with_capacity(ready.len());

            // Préparation SÉRIELLE : promotions, worktree, TicketUpserted(Running).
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
                        ServiceError::Protocol("chemin de worktree non UTF-8".to_string())
                    })?
                    .to_string();

                // Promotions légales Planned → Open → Ready.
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

                // Worktree créé au premier essai, réutilisé au retry.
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

            // Phase PARALLÈLE : un thread par ticket, résultats rangés par index.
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

            // Finition SÉRIELLE dans l'ordre de la vague : commit, contrôles,
            // preuves et transitions — le journal n'a qu'un seul écrivain.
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
                        "auto_run_tickets_parallel : aucun résultat du Coder pour {}",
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
                                "aidv: {} tentative {}",
                                item.ticket_id, item.attempt
                            ))?;
                        }
                        let sha = workspace.head_sha()?;

                        // Contrôles sous isolation, preuves par contrôle.
                        let mut all_passed = true;
                        let mut sandbox_failure: Option<String> = None;
                        for check in &checks {
                            let probe = probe_sandbox();
                            if !probe.available {
                                // Fail-closed : aucune exécution, preuve NotRun.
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

                        // Ticket → Checking (SHA candidat), puis Accepted ou Ready.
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

        // 4. Tous les tickets acceptés → preuves mission-level sur le SHA final,
        // puis vérification et rapport au SHA candidat.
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
                    "mission {mission_id} : ordre topologique vide pour les preuves finales"
                ))
            })?;
            let last_ticket = record
                .tickets
                .iter()
                .find(|t| &t.id == last_ticket_id)
                .ok_or_else(|| {
                    ServiceError::Protocol(format!(
                        "ticket introuvable dans la mission {mission_id}: {last_ticket_id}"
                    ))
                })?;
            let final_sha = last_ticket.candidate_sha.clone().ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "ticket {last_ticket_id} accepté sans SHA candidat dans {mission_id}"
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
                    "mission {mission_id} sans contrat : impossible d'enregistrer les preuves finales"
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

        // Tous tickets non acceptés : pas de vérification, rapport courant.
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