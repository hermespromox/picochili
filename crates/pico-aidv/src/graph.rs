//! Validation du graphe de tickets (phase Itemize, barrière avant Do) et
//! calcul de l'ordre d'exécution.
//!
//! Règles de la spec (§3 Itemize « Barrière avant Do ») :
//! - graphe sans cycle ;
//! - toutes les dépendances doivent désigner des tickets existants ;
//! - pas de ticket en double (id unique) ;
//! - chaque critère AC-XX du contrat est couvert par au moins un ticket ;
//! - chaque `criteria_ids` d'un ticket doit exister dans le contrat.
//!
//! Toutes les fonctions sont pures et déterministes : pour un même entrant,
//! elles retournent le même résultat, dans le même ordre (tri par id en
//! départage).

use crate::model::{Contract, CriteriaId, Ticket, TicketId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    DuplicateTicket(TicketId),
    UnknownDependency { ticket: TicketId, dependency: TicketId },
    Cycle(Vec<TicketId>),
    UnknownCriterion { ticket: TicketId, criterion: CriteriaId },
    /// Critères du contrat qu'aucun ticket ne couvre (ticket soumis au contrat).
    UncoveredCriteria(Vec<CriteriaId>),
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for GraphError {}

/// Valide uniquement les dépendances : doublons, dépendances inconnues,
/// cycles. Ne regarde pas le contrat.
pub fn validate_dependencies(_tickets: &[Ticket]) -> Result<(), GraphError> {
    todo!("déduire et implémenter par le sous-agent graphe")
}

/// Barrière complète d'Itemize : dépendances valides + couverture des critères.
pub fn validate_graph(_tickets: &[Ticket], _contract: &Contract) -> Result<(), GraphError> {
    todo!("déduire et implémenter par le sous-agent graphe")
}

/// Ordre d'exécution topologique déterministe (dépendances avant dépendants).
/// Retourne `GraphError::Cycle` si le graphe en contient un.
pub fn topological_order(_tickets: &[Ticket]) -> Result<Vec<TicketId>, GraphError> {
    todo!("déduire et implémenter par le sous-agent graphe")
}

/// Tickets exécutables maintenant : état `Planned` ou `Open`, et toutes les
/// dépendances dans l'état `Integrated`. Retour trié par ordre topologique
/// puis par id.
pub fn ready_tickets(_tickets: &[Ticket]) -> Vec<TicketId> {
    todo!("déduire et implémenter par le sous-agent graphe")
}

/// Critères du contrat qu'aucun ticket ne couvre (liste triée d'identifiants).
pub fn uncovered_criteria(_tickets: &[Ticket], _contract: &Contract) -> Vec<CriteriaId> {
    todo!("déduire et implémenter par le sous-agent graphe")
}