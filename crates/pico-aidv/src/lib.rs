//! Moteur déterministe du protocole AIDV (Ask → Itemize → Do → Verify).
//!
//! Cette crate ne fait AUCUN appel réseau, ne lit pas d'horloge et ne parle à
//! aucun modèle : elle ne contient que des contrats de données, des transitions
//! d'états vérifiables et les décisions associées. Tout le reste (canaux,
//! sous-agents, exécution) vit dans les autres crates du workspace et appelle
//! ce moteur.
//!
//! Invariants centraux (spec RFC PicoChili AIDV v1.0) :
//! - aucune écriture projet tant que le contrat n'est pas répondu (Ask) ;
//! - l'Itemize n'est franchi qu'avec un graphe valide et chaque critère couvert ;
//! - une preuve est liée à (révision de contrat, SHA du candidat, check) ;
//! - toute modification du candidat invalide les preuves finales ;
//! - le journal est la source de vérité : le rejouer donne le même état.

#![forbid(unsafe_code)]

pub mod contract;
pub mod graph;
pub mod journal;
pub mod model;
pub mod state;
pub mod verify;

pub use model::{
    Actor, CheckResult, Contract, Criterion, Decision, Event, EventKind, Evidence, MissionId,
    MissionMode, MissionPhase, MissionRecord, MissionState, RequiredCheck, Ticket, TicketId,
    TicketState, CriteriaId,
};