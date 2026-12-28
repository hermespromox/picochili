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
use crate::model::{Event, MissionRecord};
use crate::state::TransitionError;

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
pub fn next_sequence(_events: &[Event]) -> u64 {
    todo!("implémenter par le sous-agent journal")
}

/// Ajoute un événement au journal après validation de la séquence et
/// déduplication par `operation_id`. Ne modifie pas `events` en cas d'erreur
/// ou de `DuplicateIgnored`.
pub fn append_event(_events: &mut Vec<Event>, _event: Event) -> Result<AppendOutcome, AppendError> {
    todo!("implémenter par le sous-agent journal")
}

/// Reconstruit l'état d'une mission à partir du journal.
pub fn replay(_events: &[Event]) -> Result<MissionRecord, ReplayError> {
    todo!("implémenter par le sous-agent journal")
}