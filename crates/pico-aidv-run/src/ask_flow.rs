//! Mechanical Ask cycle (no model): opening a mission in phase `Ask`,
//! recording the asked questions and the user answers,
//! closing the Ask with a version 1 contract + the tickets → `Itemize` → `Do`.
//!
//! The events are those of the `pico-aidv` core (`AskQuestionAsked`,
//! `AskAnswerRecorded`): all validation (Ask phase, unique ids, linked answer,
//! one answer per question) is done by the journal replay.

use pico_aidv::contract::validate_contract;
use pico_aidv::graph::validate_graph;
use pico_aidv::journal::{next_sequence, replay};
use pico_aidv::model::{
    Actor, AskAnswer, AskQuestion, Contract, Event, EventKind, MissionMode, MissionRecord,
    MissionState, Ticket, TicketState,
};

use crate::{append_engine_event, MissionService, ServiceError};

/// Builds the engine event candidate at a given sequence, without writing it.
fn candidate_event(mission_id: &str, sequence: u64, kind: EventKind) -> Event {
    Event {
        id: sequence,
        mission_id: mission_id.to_string(),
        sequence,
        actor: Actor::Engine,
        kind,
        operation_id: None,
    }
}

/// In-memory pre-validation: the existing journal augmented with the candidate
/// event must replay without error. `MissionStore::append` only validates the
/// sequence and idempotence (not the full replay): without this step, an invalid
/// Ask event (duplicate id, empty text, orphan answer...) would be written to
/// disk. We therefore refuse the write before any append.
fn prevalidate_append(events: &[Event], event: &Event) -> Result<(), ServiceError> {
    let mut simulated = events.to_vec();
    simulated.push(event.clone());
    replay(&simulated).map_err(|e| {
        ServiceError::Protocol(format!(
            "Ask event refused by replay for mission {}: {e:?}",
            event.mission_id
        ))
    })?;
    Ok(())
}

/// In-memory pre-validation of a sequence of candidate events: the existing
/// journal augmented with each event (in order) must replay without error.
/// No actual append happens until the whole sequence has been validated by
/// replay.
fn prevalidate_sequence(
    events: &[Event],
    mission_id: &str,
    start_sequence: u64,
    kinds: &[EventKind],
) -> Result<(), ServiceError> {
    let mut simulated = events.to_vec();
    let mut sequence = start_sequence;
    for kind in kinds {
        simulated.push(candidate_event(mission_id, sequence, kind.clone()));
        replay(&simulated).map_err(|e| {
            ServiceError::Protocol(format!(
                "event refused by replay for mission {mission_id}: {e:?}"
            ))
        })?;
        sequence += 1;
    }
    Ok(())
}

/// Validation of a contract for a given mission, BEFORE any write:
/// expected `mission_id`, `revision == 1`, then `validate_contract`.
fn validate_contract_for(mission_id: &str, contract: &Contract) -> Result<(), ServiceError> {
    if contract.mission_id != mission_id {
        return Err(ServiceError::Protocol(format!(
            "contract mission_id ({}) differs from the mission ({mission_id})",
            contract.mission_id
        )));
    }
    if contract.revision != 1 {
        return Err(ServiceError::Protocol(format!(
            "recording a contract requires revision 1, found {}",
            contract.revision
        )));
    }
    validate_contract(contract)?;
    Ok(())
}

/// Validation of tickets for a given mission and contract, BEFORE any write:
/// expected `mission_id`, all `Planned`, then `validate_graph`.
fn validate_tickets_for(
    mission_id: &str,
    contract: &Contract,
    tickets: &[Ticket],
) -> Result<(), ServiceError> {
    for ticket in tickets {
        if ticket.mission_id != mission_id {
            return Err(ServiceError::Protocol(format!(
                "ticket {} attached to mission {} instead of {mission_id}",
                ticket.id, ticket.mission_id
            )));
        }
        if ticket.state != TicketState::Planned {
            return Err(ServiceError::Protocol(format!(
                "ticket {} must be Planned, found {:?}",
                ticket.id, ticket.state
            )));
        }
    }
    validate_graph(tickets, contract)?;
    Ok(())
}

impl MissionService {
    /// Opens a mission in phase **Ask**: requires a blank journal for
    /// `mission_id` (otherwise `Protocol`), journals
    /// `MissionCreated { repo, owner, mode: Aidv, base_sha }` and returns the
    /// replayed record (state `Ask`). No contract, no ticket.
    pub fn open_ask(
        &self,
        mission_id: &str,
        repo: &str,
        owner: &str,
        base_sha: &str,
    ) -> Result<MissionRecord, ServiceError> {
        // Blank journal required: we do not overwrite an existing mission.
        let events = self.store.load(mission_id)?;
        if !events.is_empty() {
            return Err(ServiceError::Protocol(format!(
                "mission {mission_id} already has a journal ({} events)",
                events.len()
            )));
        }
        let mut next_seq = next_sequence(&events);

        // Journaling the creation: replay places the mission in Ask.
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

        self.load(mission_id)
    }

    /// Records an Ask question (`AskQuestionAsked`). Requires state `Ask`
    /// (otherwise `Protocol`). Id/text validation is done by replay.
    pub fn ask_question(
        &self,
        mission_id: &str,
        question: &AskQuestion,
    ) -> Result<(), ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "ask_question requires phase Ask, current state {:?}",
                record.state
            )));
        }

        let events = self.store.load(mission_id)?;
        let mut next_seq = record.last_sequence + 1;
        let kind = EventKind::AskQuestionAsked {
            question: question.clone(),
        };
        // Business validation (unique id, non-empty text) before writing.
        prevalidate_append(
            &events,
            &candidate_event(mission_id, next_seq, kind.clone()),
        )?;
        append_engine_event(&self.store, mission_id, &mut next_seq, kind)?;
        Ok(())
    }

    /// Records the user answer to an Ask question
    /// (`AskAnswerRecorded`). Requires state `Ask` (otherwise `Protocol`).
    pub fn record_answer(&self, mission_id: &str, answer: &AskAnswer) -> Result<(), ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "record_answer requires phase Ask, current state {:?}",
                record.state
            )));
        }

        let events = self.store.load(mission_id)?;
        let mut next_seq = record.last_sequence + 1;
        let kind = EventKind::AskAnswerRecorded {
            answer: answer.clone(),
        };
        // Business validation (known question, single non-empty answer)
        // before writing.
        prevalidate_append(
            &events,
            &candidate_event(mission_id, next_seq, kind.clone()),
        )?;
        append_engine_event(&self.store, mission_id, &mut next_seq, kind)?;
        Ok(())
    }

    /// Records contract version 1 and seals the confirmation Ask →
    /// Itemize: requires state `Ask` (otherwise `Protocol`). Validates **before
    /// any write** `mission_id`, `revision == 1` and `validate_contract`, then
    /// journals `ContractRecorded` and `MissionTransitioned(Itemize)`,
    /// pre-validated by in-memory replay. Returns the replayed record (state
    /// `Itemize`, contract present, no ticket).
    pub fn record_contract(
        &self,
        mission_id: &str,
        contract: &Contract,
    ) -> Result<MissionRecord, ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "record_contract requires phase Ask, current state {:?}",
                record.state
            )));
        }

        // Full validation BEFORE any write: the journal stays intact
        // on failure (mission still in Ask, without contract).
        validate_contract_for(mission_id, contract)?;

        let events = self.store.load(mission_id)?;
        let mut next_seq = record.last_sequence + 1;
        let kinds = [
            EventKind::ContractRecorded {
                contract: contract.clone(),
            },
            EventKind::MissionTransitioned {
                to: MissionState::Itemize,
            },
        ];
        prevalidate_sequence(&events, mission_id, next_seq, &kinds)?;

        for kind in kinds {
            append_engine_event(&self.store, mission_id, &mut next_seq, kind)?;
        }

        self.load(mission_id)
    }

    /// Records the tickets of the Itemize phase and seals the confirmation
    /// Itemize → Do: requires state `Itemize` (otherwise `Protocol`) and a
    /// contract already present in the record (otherwise `Protocol`). Validates
    /// **before any write** each ticket (expected `mission_id`, state `Planned`)
    /// then `validate_graph(tickets, contract)`, then journals
    /// `TicketUpserted` for each ticket (slice order) and
    /// `MissionTransitioned(Do)`, pre-validated by in-memory replay.
    /// Returns the replayed record (state `Do`).
    pub fn record_tickets(
        &self,
        mission_id: &str,
        tickets: &[Ticket],
    ) -> Result<MissionRecord, ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Itemize {
            return Err(ServiceError::Protocol(format!(
                "record_tickets requires phase Itemize, current state {:?}",
                record.state
            )));
        }
        let contract = record.contract.as_ref().ok_or_else(|| {
            ServiceError::Protocol(format!(
                "record_tickets requires a recorded contract for mission {mission_id}"
            ))
        })?;

        // Full validation BEFORE any write: the journal stays intact
        // on failure (mission still in Itemize, no ticket).
        validate_tickets_for(mission_id, contract, tickets)?;

        let events = self.store.load(mission_id)?;
        let mut next_seq = record.last_sequence + 1;
        let mut kinds: Vec<EventKind> = Vec::with_capacity(tickets.len() + 1);
        for ticket in tickets {
            kinds.push(EventKind::TicketUpserted {
                ticket: ticket.clone(),
            });
        }
        kinds.push(EventKind::MissionTransitioned {
            to: MissionState::Do,
        });
        prevalidate_sequence(&events, mission_id, next_seq, &kinds)?;

        for kind in kinds {
            append_engine_event(&self.store, mission_id, &mut next_seq, kind)?;
        }

        self.load(mission_id)
    }

    /// Closes the Ask in a single atomic operation: validates **before any
    /// write** the contract and the tickets (same rules as
    /// [`Self::record_contract`] and [`Self::record_tickets`]), then reuses
    /// those two gates (`ContractRecorded`, `MissionTransitioned(Itemize)`,
    /// `TicketUpserted` for each ticket, `MissionTransitioned(Do)`; replay
    /// accepts these events in this order). Requires state `Ask`
    /// (otherwise `Protocol`). Returns the replayed record (state `Do`).
    pub fn close_ask(
        &self,
        mission_id: &str,
        contract: &Contract,
        tickets: &[Ticket],
    ) -> Result<MissionRecord, ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "close_ask requires phase Ask, current state {:?}",
                record.state
            )));
        }

        // Full validation BEFORE any write: on failure, the
        // journal stays intact (mission still in Ask, without contract).
        validate_contract_for(mission_id, contract)?;
        validate_tickets_for(mission_id, contract, tickets)?;

        // Both gates are already validated: their chaining is safe and
        // preserves atomicity with respect to protocol errors.
        self.record_contract(mission_id, contract)?;
        self.record_tickets(mission_id, tickets)
    }
}
