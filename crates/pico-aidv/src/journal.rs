//! Event journal: replayable source of truth for an AIDV mission.
//!
//! Expected properties (§4 "Resume" and §6 "Replaying the same journal
//! yields the same state without doubling an action"):
//! - a single ordered write per mission; `sequence` strictly
//!   increasing and contiguous starting at 1;
//! - idempotent `operation_id`: reapplying an already-seen operation changes
//!   nothing and adds no event (`DuplicateIgnored`);
//! - `replay` rebuilds the `MissionRecord` without side effects, rejecting
//!   missing sequence, illegal transition, stale evidence, out-of-order
//!   contract;
//! - replaying the same list twice (or the same list after append) must
//!   produce strictly equal `MissionRecord`s.

use crate::contract::ContractError;
use crate::model::{Event, EventKind, MissionPhase, MissionRecord, MissionState};
use crate::state::{check_mission_transition, check_ticket_transition, TransitionError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    EmptyJournal,
    MissionMismatch {
        expected: String,
        found: String,
    },
    SequenceOutOfOrder {
        expected: u64,
        found: u64,
    },
    IllegalTransition(TransitionError),
    /// The first contract recorded must be revision 1, and each
    /// recorded revision must be exactly the previous one + 1.
    ContractRevisionOutOfOrder {
        expected: u32,
        found: u32,
    },
    ContractMissionMismatch {
        expected: String,
        found: String,
    },
    InvalidContract(ContractError),
    /// Evidence must target the current contract revision at the moment
    /// it is journaled.
    StaleEvidence {
        revision: u32,
        expected: u32,
    },
    TicketMissionMismatch {
        expected: String,
        found: String,
    },
    /// An unknown ticket in the journal state.
    UnknownTicket(String),
    /// Evidence attached to a ticket that does not yet exist in the journal.
    UnknownTicketForEvidence(String),
    /// Event outside the sequence expected by the protocol (e.g. MissionCreated
    /// other than at position 1, or leaving the journal without a mission).
    Protocol(String),
    /// Ask question or answer recorded outside the Ask phase.
    AskOutsidePhase {
        phase: String,
    },
    /// Empty Ask question identifier.
    EmptyQuestionId,
    /// Empty Ask question text (after stripping whitespace).
    EmptyQuestionText(String),
    /// Two Ask questions share the same identifier.
    DuplicateQuestionId(String),
    /// Answer to an unknown Ask question.
    UnknownQuestion(String),
    /// Second answer to an already answered Ask question.
    DuplicateAnswer(String),
    /// Empty Ask answer (after stripping whitespace).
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
    /// The `operation_id` has already been applied: nothing is added.
    DuplicateIgnored,
}

/// Next sequence number for a journal (1 if empty).
pub fn next_sequence(events: &[Event]) -> u64 {
    match events.last() {
        Some(dernier) => dernier.sequence + 1,
        None => 1,
    }
}

/// Appends an event to the journal after sequence validation and
/// deduplication by `operation_id`. Does not modify `events` on error
/// or on `DuplicateIgnored`.
pub fn append_event(events: &mut Vec<Event>, event: Event) -> Result<AppendOutcome, AppendError> {
    // Mission consistency with the journal's first event.
    if let Some(premier) = events.first() {
        if event.mission_id != premier.mission_id {
            return Err(AppendError::MissionMismatch {
                expected: premier.mission_id.clone(),
                found: event.mission_id.clone(),
            });
        }
    }

    // The sequence must be exactly the next one.
    let attendue = next_sequence(events);
    if event.sequence != attendue {
        return Err(AppendError::SequenceOutOfOrder {
            expected: attendue,
            found: event.sequence,
        });
    }

    // Idempotence: an operation_id already present in the journal produces
    // no new event.
    if let Some(op) = event.operation_id.as_deref() {
        if events.iter().any(|e| e.operation_id.as_deref() == Some(op)) {
            return Ok(AppendOutcome::DuplicateIgnored);
        }
    }

    events.push(event);
    Ok(AppendOutcome::Appended)
}

/// Rebuilds a mission's state from the journal.
///
/// Local contract validation: `contract.rs` is not called here (full
/// validation lives in the `contract` module); only attachment to the
/// mission and strict revision progression are checked.
pub fn replay(events: &[Event]) -> Result<MissionRecord, ReplayError> {
    let premier = events.first().ok_or(ReplayError::EmptyJournal)?;
    let mission_id = premier.mission_id.clone();

    // Mission homogeneity and contiguous sequences 1..n.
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

    // Event 1 must be the mission creation.
    let (repo, owner, mode, base_sha) = match &premier.kind {
        EventKind::MissionCreated {
            repo,
            owner,
            mode,
            base_sha,
        } => (repo.clone(), owner.clone(), *mode, base_sha.clone()),
        _ => {
            return Err(ReplayError::Protocol(
                "the first event must be MissionCreated".into(),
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
        // MissionCreated is only legal at position 1.
        if matches!(event.kind, EventKind::MissionCreated { .. }) {
            return Err(ReplayError::Protocol(
                "MissionCreated can only appear at position 1".into(),
            ));
        }

        // Idempotence: any event whose operation_id was already applied
        // is ignored (its sequence remains consumed in the journal).
        if let Some(op) = event.operation_id.as_deref() {
            if rec.applied_ops.iter().any(|o| o == op) {
                continue;
            }
        }

        match &event.kind {
            EventKind::MissionCreated { .. } => {
                // Already rejected above; kept for match exhaustiveness.
                return Err(ReplayError::Protocol(
                    "MissionCreated can only appear at position 1".into(),
                ));
            }
            EventKind::MissionTransitioned { to } => {
                check_mission_transition(&rec.state, to).map_err(ReplayError::IllegalTransition)?;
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
                if rec
                    .answers
                    .iter()
                    .any(|a| a.question_id == answer.question_id)
                {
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
                let attendue = rec.contract.as_ref().map(|c| c.revision + 1).unwrap_or(1);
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
                        // Same state: simple metadata replacement.
                        // Different state: the transition must be legal.
                        if existant.state != ticket.state {
                            check_ticket_transition(&existant.state, &ticket.state)
                                .map_err(ReplayError::IllegalTransition)?;
                        }
                        *existant = ticket.clone();
                    }
                    None => {
                        // New ticket: its initial state is accepted as-is.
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
                            "evidence recorded without a prior contract".into(),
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
                        return Err(ReplayError::UnknownTicketForEvidence(ticket_id.clone()));
                    }
                }
                rec.evidences.push(evidence.clone());
            }
            EventKind::ExternalEffectIntended { .. }
            | EventKind::ExternalEffectConfirmed { .. }
            | EventKind::ExternalEffectFailed { .. } => {
                // External effect: no record field to modify here; only
                // the operation_id is remembered below.
            }
        }

        // Remembers the applied operation for replay idempotence.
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
