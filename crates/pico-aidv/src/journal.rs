//! Journal d'événements : source de vérité rejouable d'une mission AIDV.
//!
//! Propriétés attendues (§4 « Reprise » et §6 « Rejouer le même journal
//! produit le même état sans doubler une action ») :
//! - une seule écriture ordonnée par mission ; `sequence` strictement
//!   croissante et contiguë à partir de 1 ;
//! - `operation_id` idempotent : réappliquer une opération déjà vue ne change
//!   rien et n'ajoute pas d'événement (`DuplicateIgnored`) ;
//! - `replay` reconstruit la `MissionRecord` sans effet de bord, rejetant
//!   séquence manquante, transition illégale, preuve périmée, contrat hors
//!   ordre ;
//! - rejouer deux fois la même liste (ou la même liste après append) doit
//!   produire des `MissionRecord` strictement égaux.

use crate::contract::ContractError;
use crate::model::{Event, EventKind, MissionPhase, MissionRecord, MissionState};
use crate::state::{check_mission_transition, check_ticket_transition, TransitionError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    EmptyJournal,
    MissionMismatch { expected: String, found: String },
    SequenceOutOfOrder { expected: u64, found: u64 },
    IllegalTransition(TransitionError),
    /// La première preuve d'un contrat doit être la révision 1, et chaque
    /// révision enregistrée doit être exactement la précédente + 1.
    ContractRevisionOutOfOrder { expected: u32, found: u32 },
    ContractMissionMismatch { expected: String, found: String },
    InvalidContract(ContractError),
    /// Une preuve doit porter sur la révision de contrat courante au moment
    /// où elle est journalisée.
    StaleEvidence { revision: u32, expected: u32 },
    TicketMissionMismatch { expected: String, found: String },
    /// Un ticket inconnu dans l'état du journal.
    UnknownTicket(String),
    /// Preuve rattachée à un ticket qui n'existe pas encore dans le journal.
    UnknownTicketForEvidence(String),
    /// Événement hors séquence attendue par le protocole (ex. MissionCreated
    /// autre qu'en position 1, ou laisse le journal sans mission).
    Protocol(String),
    /// Question ou réponse Ask enregistrée hors de la phase Ask.
    AskOutsidePhase { phase: String },
    /// Identifiant de question Ask vide.
    EmptyQuestionId,
    /// Texte de question Ask vide (après suppression des espaces).
    EmptyQuestionText(String),
    /// Deux questions Ask partagent le même identifiant.
    DuplicateQuestionId(String),
    /// Réponse à une question Ask inconnue.
    UnknownQuestion(String),
    /// Deuxième réponse à une question Ask déjà répondue.
    DuplicateAnswer(String),
    /// Réponse Ask vide (après suppression des espaces).
    EmptyAnswer(String),
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for ReplayError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppendError {
    MissionMismatch { expected: String, found: String },
    SequenceOutOfOrder { expected: u64, found: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendOutcome {
    Appended,
    /// L'`operation_id` a déjà été appliqué : rien n'est ajouté.
    DuplicateIgnored,
}

/// Prochain numéro de séquence pour un journal (1 si vide).
pub fn next_sequence(events: &[Event]) -> u64 {
    match events.last() {
        Some(dernier) => dernier.sequence + 1,
        None => 1,
    }
}

/// Ajoute un événement au journal après validation de la séquence et
/// déduplication par `operation_id`. Ne modifie pas `events` en cas d'erreur
/// ou de `DuplicateIgnored`.
pub fn append_event(events: &mut Vec<Event>, event: Event) -> Result<AppendOutcome, AppendError> {
    // Cohérence de mission avec le premier événement du journal.
    if let Some(premier) = events.first() {
        if event.mission_id != premier.mission_id {
            return Err(AppendError::MissionMismatch {
                expected: premier.mission_id.clone(),
                found: event.mission_id.clone(),
            });
        }
    }

    // La séquence doit être exactement la suivante.
    let attendue = next_sequence(events);
    if event.sequence != attendue {
        return Err(AppendError::SequenceOutOfOrder {
            expected: attendue,
            found: event.sequence,
        });
    }

    // Idempotence : un operation_id déjà présent dans le journal ne produit
    // aucun nouvel événement.
    if let Some(op) = event.operation_id.as_deref() {
        if events
            .iter()
            .any(|e| e.operation_id.as_deref() == Some(op))
        {
            return Ok(AppendOutcome::DuplicateIgnored);
        }
    }

    events.push(event);
    Ok(AppendOutcome::Appended)
}

/// Reconstruit l'état d'une mission à partir du journal.
///
/// Validation locale du contrat : `contract.rs` n'est pas appelé ici (la
/// validation complète vit dans le module `contract`), seul le rattachement
/// à la mission et la progression stricte des révisions sont contrôlés.
pub fn replay(events: &[Event]) -> Result<MissionRecord, ReplayError> {
    let premier = events.first().ok_or(ReplayError::EmptyJournal)?;
    let mission_id = premier.mission_id.clone();

    // Homogénéité de mission et séquences contiguës 1..n.
    for (index, event) in events.iter().enumerate() {
        if event.mission_id != mission_id {
            return Err(ReplayError::MissionMismatch {
                expected: mission_id.clone(),
                found: event.mission_id.clone(),
            });
        }
        let attendue = index as u64 + 1;
        if event.sequence != attendue {
            return Err(ReplayError::SequenceOutOfOrder {
                expected: attendue,
                found: event.sequence,
            });
        }
    }

    // L'événement 1 doit être la création de la mission.
    let (repo, owner, mode, base_sha) = match &premier.kind {
        EventKind::MissionCreated {
            repo,
            owner,
            mode,
            base_sha,
        } => (repo.clone(), owner.clone(), *mode, base_sha.clone()),
        _ => {
            return Err(ReplayError::Protocol(
                "le premier événement doit être MissionCreated".into(),
            ));
        }
    };

    let mut rec = MissionRecord {
        id: mission_id,
        repo,
        owner,
        mode,
        state: MissionState::Ask,
        base_sha,
        candidate_sha: None,
        contract: None,
        tickets: Vec::new(),
        evidences: Vec::new(),
        questions: Vec::new(),
        answers: Vec::new(),
        applied_ops: Vec::new(),
        last_sequence: 0,
    };

    if let Some(op) = &premier.operation_id {
        rec.applied_ops.push(op.clone());
    }

    for event in events.iter().skip(1) {
        // MissionCreated n'est légal qu'en position 1.
        if matches!(event.kind, EventKind::MissionCreated { .. }) {
            return Err(ReplayError::Protocol(
                "MissionCreated ne peut apparaître qu'en position 1".into(),
            ));
        }

        // Idempotence : tout événement dont l'operation_id a déjà été appliqué
        // est ignoré (sa séquence reste consommée dans le journal).
        if let Some(op) = event.operation_id.as_deref() {
            if rec.applied_ops.iter().any(|o| o == op) {
                continue;
            }
        }

        match &event.kind {
            EventKind::MissionCreated { .. } => {
                // Déjà rejeté ci-dessus ; conservé pour l'exhaustivité du match.
                return Err(ReplayError::Protocol(
                    "MissionCreated ne peut apparaître qu'en position 1".into(),
                ));
            }
            EventKind::MissionTransitioned { to } => {
                check_mission_transition(&rec.state, to)
                    .map_err(ReplayError::IllegalTransition)?;
                rec.state = to.clone();
            }
            EventKind::AskQuestionAsked { question } => {
                if rec.state.phase() != MissionPhase::Ask {
                    return Err(ReplayError::AskOutsidePhase {
                        phase: format!("{:?}", rec.state.phase()),
                    });
                }
                if question.id.trim().is_empty() {
                    return Err(ReplayError::EmptyQuestionId);
                }
                if rec.questions.iter().any(|q| q.id == question.id) {
                    return Err(ReplayError::DuplicateQuestionId(question.id.clone()));
                }
                if question.text.trim().is_empty() {
                    return Err(ReplayError::EmptyQuestionText(question.id.clone()));
                }
                rec.questions.push(question.clone());
            }
            EventKind::AskAnswerRecorded { answer } => {
                if rec.state.phase() != MissionPhase::Ask {
                    return Err(ReplayError::AskOutsidePhase {
                        phase: format!("{:?}", rec.state.phase()),
                    });
                }
                if !rec.questions.iter().any(|q| q.id == answer.question_id) {
                    return Err(ReplayError::UnknownQuestion(answer.question_id.clone()));
                }
                if rec.answers.iter().any(|a| a.question_id == answer.question_id) {
                    return Err(ReplayError::DuplicateAnswer(answer.question_id.clone()));
                }
                if answer.answer.trim().is_empty() {
                    return Err(ReplayError::EmptyAnswer(answer.question_id.clone()));
                }
                rec.answers.push(answer.clone());
            }
            EventKind::ContractRecorded { contract } => {
                if contract.mission_id != rec.id {
                    return Err(ReplayError::ContractMissionMismatch {
                        expected: rec.id.clone(),
                        found: contract.mission_id.clone(),
                    });
                }
                let attendue = rec
                    .contract
                    .as_ref()
                    .map(|c| c.revision + 1)
                    .unwrap_or(1);
                if contract.revision != attendue {
                    return Err(ReplayError::ContractRevisionOutOfOrder {
                        expected: attendue,
                        found: contract.revision,
                    });
                }
                rec.contract = Some(contract.clone());
            }
            EventKind::TicketUpserted { ticket } => {
                if ticket.mission_id != rec.id {
                    return Err(ReplayError::TicketMissionMismatch {
                        expected: rec.id.clone(),
                        found: ticket.mission_id.clone(),
                    });
                }
                match rec.tickets.iter_mut().find(|t| t.id == ticket.id) {
                    Some(existant) => {
                        // Même état : simple remplacement des métadonnées.
                        // État différent : la transition doit être légale.
                        if existant.state != ticket.state {
                            check_ticket_transition(&existant.state, &ticket.state)
                                .map_err(ReplayError::IllegalTransition)?;
                        }
                        *existant = ticket.clone();
                    }
                    None => {
                        // Nouveau ticket : son état initial est accepté tel quel.
                        rec.tickets.push(ticket.clone());
                    }
                }
            }
            EventKind::EvidenceRecorded { evidence } => {
                if evidence.mission_id != rec.id {
                    return Err(ReplayError::MissionMismatch {
                        expected: rec.id.clone(),
                        found: evidence.mission_id.clone(),
                    });
                }
                let expected = match rec.contract.as_ref() {
                    Some(contract) => contract.revision,
                    None => {
                        return Err(ReplayError::Protocol(
                            "preuve enregistrée sans contrat préalable".into(),
                        ));
                    }
                };
                if evidence.contract_revision != expected {
                    return Err(ReplayError::StaleEvidence {
                        revision: evidence.contract_revision,
                        expected,
                    });
                }
                if let Some(ticket_id) = &evidence.ticket_id {
                    if !rec.tickets.iter().any(|t| &t.id == ticket_id) {
                        return Err(ReplayError::UnknownTicketForEvidence(
                            ticket_id.clone(),
                        ));
                    }
                }
                rec.evidences.push(evidence.clone());
            }
            EventKind::ExternalEffectIntended { .. }
            | EventKind::ExternalEffectConfirmed { .. }
            | EventKind::ExternalEffectFailed { .. } => {
                // Effet externe : aucun champ du record à modifier ici ; seul
                // l'operation_id est mémorisé ci-dessous.
            }
        }

        // Mémorise l'opération appliquée pour l'idempotence du rejeu.
        if let Some(op) = &event.operation_id {
            if !rec.applied_ops.contains(op) {
                rec.applied_ops.push(op.clone());
            }
        }
    }

    rec.applied_ops.sort();
    rec.applied_ops.dedup();
    rec.last_sequence = events.last().map(|e| e.sequence).unwrap_or(0);
    Ok(rec)
}

