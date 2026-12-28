//! Cycle Ask mécanique (sans modèle) : ouverture d'une mission en phase `Ask`,
//! enregistrement des questions posées et des réponses utilisateur,
//! clôture de l'Ask par un contrat version 1 + les tickets → `Itemize` → `Do`.
//!
//! Les événements sont ceux du cœur `pico-aidv` (`AskQuestionAsked`,
//! `AskAnswerRecorded`) : toute la validation (phase Ask, ids uniques, réponse
//! liée, une seule réponse par question) est faite par le replay du journal.

use pico_aidv::contract::validate_contract;
use pico_aidv::graph::validate_graph;
use pico_aidv::journal::{next_sequence, replay};
use pico_aidv::model::{
    Actor, AskAnswer, AskQuestion, Contract, Event, EventKind, MissionMode, MissionRecord,
    MissionState, Ticket, TicketState,
};

use crate::{append_engine_event, MissionService, ServiceError};

/// Construit l'événement moteur candidat à une séquence donnée, sans l'écrire.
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

/// Pré-validation en mémoire : le journal existant augmenté de l'événement
/// candidat doit se rejouer sans erreur. `MissionStore::append` ne valide que
/// la séquence et l'idempotence (pas le replay complet) : sans cette étape,
/// un événement Ask invalide (id en double, texte vide, réponse orpheline…)
/// serait écrit sur disque. On refuse donc l'écriture avant tout append.
fn prevalidate_append(events: &[Event], event: &Event) -> Result<(), ServiceError> {
    let mut simulated = events.to_vec();
    simulated.push(event.clone());
    replay(&simulated).map_err(|e| {
        ServiceError::Protocol(format!(
            "événement Ask refusé par le rejeu pour la mission {}: {e:?}",
            event.mission_id
        ))
    })?;
    Ok(())
}

/// Pré-validation en mémoire d'une séquence d'événements candidats : le
/// journal existant augmenté de chaque événement (dans l'ordre) doit se
/// rejouer sans erreur. Aucun append réel n'a lieu tant que toute la
/// séquence n'a pas été validée par le rejeu.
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
                "événement refusé par le rejeu pour la mission {mission_id}: {e:?}"
            ))
        })?;
        sequence += 1;
    }
    Ok(())
}

/// Validation d'un contrat pour une mission donnée, AVANT toute écriture :
/// `mission_id` attendu, `revision == 1`, puis `validate_contract`.
fn validate_contract_for(mission_id: &str, contract: &Contract) -> Result<(), ServiceError> {
    if contract.mission_id != mission_id {
        return Err(ServiceError::Protocol(format!(
            "mission_id du contrat ({}) différent de la mission ({mission_id})",
            contract.mission_id
        )));
    }
    if contract.revision != 1 {
        return Err(ServiceError::Protocol(format!(
            "un enregistrement de contrat exige la révision 1, trouvé {}",
            contract.revision
        )));
    }
    validate_contract(contract)?;
    Ok(())
}

/// Validation des tickets pour une mission et un contrat donnés, AVANT toute
/// écriture : `mission_id` attendu, tous `Planned`, puis `validate_graph`.
fn validate_tickets_for(
    mission_id: &str,
    contract: &Contract,
    tickets: &[Ticket],
) -> Result<(), ServiceError> {
    for ticket in tickets {
        if ticket.mission_id != mission_id {
            return Err(ServiceError::Protocol(format!(
                "ticket {} rattaché à la mission {} au lieu de {mission_id}",
                ticket.id, ticket.mission_id
            )));
        }
        if ticket.state != TicketState::Planned {
            return Err(ServiceError::Protocol(format!(
                "ticket {} doit être Planned, trouvé {:?}",
                ticket.id, ticket.state
            )));
        }
    }
    validate_graph(tickets, contract)?;
    Ok(())
}

impl MissionService {
    /// Ouvre une mission en phase **Ask** : exige un journal vierge pour
    /// `mission_id` (sinon `Protocol`), journalise
    /// `MissionCreated { repo, owner, mode: Aidv, base_sha }` et retourne le
    /// record rejoué (état `Ask`). Aucun contrat, aucun ticket.
    pub fn open_ask(
        &self,
        mission_id: &str,
        repo: &str,
        owner: &str,
        base_sha: &str,
    ) -> Result<MissionRecord, ServiceError> {
        // Journal vierge exigé : on n'écrase pas une mission existante.
        let events = self.store.load(mission_id)?;
        if !events.is_empty() {
            return Err(ServiceError::Protocol(format!(
                "la mission {mission_id} possède déjà un journal ({} événements)",
                events.len()
            )));
        }
        let mut next_seq = next_sequence(&events);

        // Journalisation de la création : le replay place la mission en Ask.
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

    /// Enregistre une question Ask (`AskQuestionAsked`). Exige l'état `Ask`
    /// (sinon `Protocol`). La validation d'id/text est faite par le replay.
    pub fn ask_question(
        &self,
        mission_id: &str,
        question: &AskQuestion,
    ) -> Result<(), ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "ask_question exige la phase Ask, état courant {:?}",
                record.state
            )));
        }

        let events = self.store.load(mission_id)?;
        let mut next_seq = record.last_sequence + 1;
        let kind = EventKind::AskQuestionAsked {
            question: question.clone(),
        };
        // Validation métier (id unique, texte non vide) avant écriture.
        prevalidate_append(&events, &candidate_event(mission_id, next_seq, kind.clone()))?;
        append_engine_event(&self.store, mission_id, &mut next_seq, kind)?;
        Ok(())
    }

    /// Enregistre la réponse utilisateur à une question Ask
    /// (`AskAnswerRecorded`). Exige l'état `Ask` (sinon `Protocol`).
    pub fn record_answer(
        &self,
        mission_id: &str,
        answer: &AskAnswer,
    ) -> Result<(), ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "record_answer exige la phase Ask, état courant {:?}",
                record.state
            )));
        }

        let events = self.store.load(mission_id)?;
        let mut next_seq = record.last_sequence + 1;
        let kind = EventKind::AskAnswerRecorded {
            answer: answer.clone(),
        };
        // Validation métier (question connue, réponse unique et non vide)
        // avant écriture.
        prevalidate_append(&events, &candidate_event(mission_id, next_seq, kind.clone()))?;
        append_engine_event(&self.store, mission_id, &mut next_seq, kind)?;
        Ok(())
    }

    /// Enregistre le contrat version 1 et scelle la confirmation Ask →
    /// Itemize : exige l'état `Ask` (sinon `Protocol`). Valide **avant toute
    /// écriture** `mission_id`, `revision == 1` et `validate_contract`, puis
    /// journalise `ContractRecorded` et `MissionTransitioned(Itemize)`,
    /// pré-validés par le rejeu en mémoire. Retourne le record rejoué (état
    /// `Itemize`, contrat présent, aucun ticket).
    pub fn record_contract(
        &self,
        mission_id: &str,
        contract: &Contract,
    ) -> Result<MissionRecord, ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "record_contract exige la phase Ask, état courant {:?}",
                record.state
            )));
        }

        // Validation complète AVANT toute écriture : le journal reste intact
        // en cas d'échec (mission toujours en Ask, sans contrat).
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

    /// Enregistre les tickets de la phase Itemize et scelle la confirmation
    /// Itemize → Do : exige l'état `Itemize` (sinon `Protocol`) et un contrat
    /// déjà présent dans le record (sinon `Protocol`). Valide **avant toute
    /// écriture** chaque ticket (`mission_id` attendu, état `Planned`) puis
    /// `validate_graph(tickets, contract)`, puis journalise
    /// `TicketUpserted` pour chaque ticket (ordre de la slice) et
    /// `MissionTransitioned(Do)`, pré-validés par le rejeu en mémoire.
    /// Retourne le record rejoué (état `Do`).
    pub fn record_tickets(
        &self,
        mission_id: &str,
        tickets: &[Ticket],
    ) -> Result<MissionRecord, ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Itemize {
            return Err(ServiceError::Protocol(format!(
                "record_tickets exige la phase Itemize, état courant {:?}",
                record.state
            )));
        }
        let contract = record.contract.as_ref().ok_or_else(|| {
            ServiceError::Protocol(format!(
                "record_tickets exige un contrat enregistré pour la mission {mission_id}"
            ))
        })?;

        // Validation complète AVANT toute écriture : le journal reste intact
        // en cas d'échec (mission toujours en Itemize, aucun ticket).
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

    /// Clôt l'Ask en une seule opération atomique : valide **avant toute
    /// écriture** le contrat et les tickets (mêmes règles que
    /// [`Self::record_contract`] et [`Self::record_tickets`]), puis réutilise
    /// ces deux gates (`ContractRecorded`, `MissionTransitioned(Itemize)`,
    /// `TicketUpserted` pour chaque ticket, `MissionTransitioned(Do)` ; le
    /// rejeu accepte ces événements dans cet ordre). Exige l'état `Ask`
    /// (sinon `Protocol`). Retourne le record rejoué (état `Do`).
    pub fn close_ask(
        &self,
        mission_id: &str,
        contract: &Contract,
        tickets: &[Ticket],
    ) -> Result<MissionRecord, ServiceError> {
        let record = self.load(mission_id)?;
        if record.state != MissionState::Ask {
            return Err(ServiceError::Protocol(format!(
                "close_ask exige la phase Ask, état courant {:?}",
                record.state
            )));
        }

        // Validation complète AVANT toute écriture : en cas d'échec, le
        // journal reste intact (mission toujours en Ask, sans contrat).
        validate_contract_for(mission_id, contract)?;
        validate_tickets_for(mission_id, contract, tickets)?;

        // Les deux gates sont déjà validées : leur enchaînement est sûr et
        // conserve l'atomicité vis-à-vis des erreurs de protocole.
        self.record_contract(mission_id, contract)?;
        self.record_tickets(mission_id, tickets)
    }
}