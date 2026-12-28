//! Boucle **Coder** : un sous-agent (ou un faux en test) écrit le code dans le
//! worktree du ticket ; la façade commite, exécute les contrôles obligatoires,
//! journalise les preuves et, en cas d'échec, renvoie le retour des contrôles
//! au Coder pour une tentative suivante. Nombre de tentatives **borné**.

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
        // (a) Paramètres et préconditions protocolaires.
        if max_attempts == 0 {
            return Err(ServiceError::Protocol(
                "run_ticket_with_coder exige max_attempts >= 1".to_string(),
            ));
        }
        let record = self.store.replay(mission_id)?;
        if record.state != pico_aidv::model::MissionState::Do {
            return Err(ServiceError::Protocol(format!(
                "run_ticket_with_coder exige la phase Do, état courant {:?}",
                record.state
            )));
        }
        let ticket = record
            .tickets
            .iter()
            .find(|t| t.id == ticket_id)
            .ok_or_else(|| {
                ServiceError::Protocol(format!(
                    "ticket inconnu dans la mission {mission_id}: {ticket_id}"
                ))
            })?;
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

        let mut next_seq = record.last_sequence + 1;

        // (b) Promotion éventuelle vers Ready (Planned → Open → Ready).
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

        // (c) Worktree : créé s'il n'existe pas, réutilisé sinon (retry).
        if !worktree_path.exists() {
            let repo = GitWorkspace::new(&self.config.repo_root, self.config.git.clone());
            repo.add_worktree(worktree_path, branch, Some(base))?;
        }
        let workspace = GitWorkspace::new(worktree_path, self.config.git.clone());

        // (d) Identifiants de preuve uniques dans tout le journal.
        let mut used_ids: BTreeSet<String> =
            record.evidences.iter().map(|ev| ev.id.clone()).collect();
        let mut evidence_ids: Vec<String> = Vec::new();
        let mut feedback: Option<String> = None;
        let contract_goal = record.contract.as_ref().map(|c| c.goal.clone());

        for tentative in 1..=max_attempts {
            // a. Ticket → Running (tous les champs recopiés, attempt incrémenté).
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

            // b. Le Coder écrit dans le worktree ; un échec bloque le ticket.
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

            // c. Commit de tout le worktree, sauf si l'arbre est déjà propre.
            if !workspace.is_clean()? {
                workspace.commit_all(&format!("aidv: {ticket_id} tentative {tentative}"))?;
            }
            let sha = workspace.head_sha()?;

            // d. Contrôles sous isolation, dans l'ordre, preuves journalisées.
            let mut all_passed = true;
            let mut failures: Vec<String> = Vec::new();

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

            // e. Ticket → Checking (SHA candidat), puis Accepted ou Ready.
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

        // Inatteignable : max_attempts >= 1 et la boucle retourne à chaque
        // tentative (succès, blocage ou épuisement).
        Err(ServiceError::Protocol(
            "boucle Coder terminée sans issue".to_string(),
        ))
    }
}