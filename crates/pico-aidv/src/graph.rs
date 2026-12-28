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
//! départage). Les erreurs sont elles aussi canoniques : quand plusieurs
//! violations coexistent, la plus prioritaire est choisie selon un ordre
//! indépendant de l'ordre d'entrée des tickets.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{Contract, CriteriaId, Ticket, TicketId, TicketState};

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

/// Premier id de ticket dupliqué (le plus petit lexicographiquement).
fn duplicate_ticket_id(tickets: &[Ticket]) -> Option<TicketId> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for ticket in tickets {
        *counts.entry(ticket.id.as_str()).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .find(|(_, count)| *count > 1)
        .map(|(id, _)| id.to_string())
}

/// Première dépendance inconnue, triée par (id de ticket, id de dépendance).
fn first_unknown_dependency(
    tickets: &[Ticket],
    existing: &BTreeSet<&str>,
) -> Option<(TicketId, TicketId)> {
    let mut ordered: Vec<&Ticket> = tickets.iter().collect();
    ordered.sort_by(|a, b| a.id.cmp(&b.id));
    for ticket in ordered {
        let deps: BTreeSet<&str> = ticket.depends_on.iter().map(String::as_str).collect();
        for dependency in deps.iter().copied() {
            if !existing.contains(dependency) {
                return Some((ticket.id.clone(), dependency.to_string()));
            }
        }
    }
    None
}

/// Ensemble trié des tickets appartenant à au moins un cycle.
///
/// Un nœud est cyclique s'il peut se rejoindre lui-même en suivant au moins
/// une arête de dépendance. Seuls les nœuds réellement dans un cycle sont
/// rapportés : un ticket qui dépend d'un cycle sans en faire partie est exclu.
fn cyclic_ticket_ids(tickets: &[Ticket]) -> Vec<TicketId> {
    let ids: BTreeSet<&str> = tickets.iter().map(|t| t.id.as_str()).collect();
    let mut adjacency: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for ticket in tickets {
        let entry = adjacency.entry(ticket.id.as_str()).or_default();
        for dependency in &ticket.depends_on {
            let dep = dependency.as_str();
            if ids.contains(dep) {
                entry.insert(dep);
            }
        }
    }

    let mut cyclic: BTreeSet<&str> = BTreeSet::new();
    for &start in &ids {
        let mut stack: Vec<&str> = adjacency
            .get(start)
            .map(|neighbors| neighbors.iter().copied().collect())
            .unwrap_or_default();
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        while let Some(node) = stack.pop() {
            if node == start {
                cyclic.insert(start);
                break;
            }
            if visited.insert(node) {
                if let Some(neighbors) = adjacency.get(node) {
                    stack.extend(neighbors.iter().copied());
                }
            }
        }
    }
    cyclic.into_iter().map(str::to_string).collect()
}

/// Valide uniquement les dépendances : doublons, dépendances inconnues,
/// cycles. Ne regarde pas le contrat.
///
/// Priorité des erreurs (canonique, indépendante de l'ordre d'entrée) :
/// 1. `DuplicateTicket(id)` pour le plus petit id dupliqué ;
/// 2. `UnknownDependency` pour le plus petit couple (ticket, dépendance) ;
/// 3. `Cycle(ids)` avec la liste triée des tickets participant à un cycle.
pub fn validate_dependencies(tickets: &[Ticket]) -> Result<(), GraphError> {
    if let Some(id) = duplicate_ticket_id(tickets) {
        return Err(GraphError::DuplicateTicket(id));
    }

    let existing: BTreeSet<&str> = tickets.iter().map(|t| t.id.as_str()).collect();
    if let Some((ticket, dependency)) = first_unknown_dependency(tickets, &existing) {
        return Err(GraphError::UnknownDependency { ticket, dependency });
    }

    let cyclic = cyclic_ticket_ids(tickets);
    if !cyclic.is_empty() {
        return Err(GraphError::Cycle(cyclic));
    }

    Ok(())
}

/// Barrière complète d'Itemize : dépendances valides + couverture des critères.
///
/// Priorité des erreurs : d'abord les erreurs de dépendances de
/// [`validate_dependencies`] (doublon, puis dépendance inconnue, puis cycle),
/// ensuite `UnknownCriterion` pour le plus petit couple (ticket, critère
/// inconnu), enfin `UncoveredCriteria` avec la liste triée des critères du
/// contrat qu'aucun ticket ne couvre.
pub fn validate_graph(tickets: &[Ticket], contract: &Contract) -> Result<(), GraphError> {
    validate_dependencies(tickets)?;

    let contract_ids: BTreeSet<&str> = contract.criteria.iter().map(|c| c.id.as_str()).collect();
    let mut ordered: Vec<&Ticket> = tickets.iter().collect();
    ordered.sort_by(|a, b| a.id.cmp(&b.id));
    for ticket in ordered {
        let criteria: BTreeSet<&str> =
            ticket.criteria_ids.iter().map(String::as_str).collect();
        for criterion in criteria.iter().copied() {
            if !contract_ids.contains(criterion) {
                return Err(GraphError::UnknownCriterion {
                    ticket: ticket.id.clone(),
                    criterion: criterion.to_string(),
                });
            }
        }
    }

    let uncovered = uncovered_criteria(tickets, contract);
    if !uncovered.is_empty() {
        return Err(GraphError::UncoveredCriteria(uncovered));
    }

    Ok(())
}

/// Tri topologique déterministe par Kahn sur des tickets d'ids uniques.
///
/// `break_cycles` à `true` produit un ordre total déterministe même en
/// présence d'un cycle ou de dépendances inconnues (les nœuds bloqués sont
/// émis par id croissant une fois les nœuds disponibles épuisés). Utilisé
/// pour l'ordonnancement de [`ready_tickets`], qui ne doit jamais paniquer sur
/// un graphe invalide.
fn kahn_order_unique(
    unique: &BTreeMap<&str, &Ticket>,
    break_cycles: bool,
) -> Vec<TicketId> {
    let ids: BTreeSet<&str> = unique.keys().copied().collect();
    let mut indegree: BTreeMap<&str, usize> = ids.iter().map(|&id| (id, 0)).collect();
    let mut dependents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();

    for (&id, ticket) in unique {
        let deps: BTreeSet<&str> = ticket
            .depends_on
            .iter()
            .map(String::as_str)
            .filter(|dep| *dep != id && ids.contains(dep))
            .collect();
        for dep in deps.iter().copied() {
            dependents.entry(dep).or_default().insert(id);
        }
        indegree.insert(id, deps.len());
    }

    let mut ready: BTreeSet<&str> = indegree
        .iter()
        .filter(|(_, &degree)| degree == 0)
        .map(|(&id, _)| id)
        .collect();
    let mut done: BTreeSet<&str> = BTreeSet::new();
    let mut order: Vec<TicketId> = Vec::with_capacity(ids.len());

    while done.len() < ids.len() {
        let next = match ready.iter().next().copied() {
            Some(id) => {
                ready.remove(id);
                Some(id)
            }
            None if break_cycles => ids.iter().copied().find(|id| !done.contains(id)),
            None => None,
        };
        let Some(id) = next else {
            break;
        };

        order.push(id.to_string());
        done.insert(id);

        if let Some(children) = dependents.get(id) {
            for &dependent in children {
                if done.contains(dependent) {
                    continue;
                }
                if let Some(degree) = indegree.get_mut(dependent) {
                    *degree = degree.saturating_sub(1);
                    if *degree == 0 {
                        ready.insert(dependent);
                    }
                }
            }
        }
    }

    order
}

/// Ordre d'exécution topologique déterministe (dépendances avant dépendants).
/// Retourne `GraphError::Cycle` si le graphe en contient un.
///
/// `validate_dependencies` est appliquée d'abord : un doublon ou une
/// dépendance inconnue retourne l'erreur correspondante. À chaque étape, le
/// nœud disponible dont l'id est le plus petit est émis (tri par id).
pub fn topological_order(tickets: &[Ticket]) -> Result<Vec<TicketId>, GraphError> {
    validate_dependencies(tickets)?;
    let unique: BTreeMap<&str, &Ticket> =
        tickets.iter().map(|t| (t.id.as_str(), t)).collect();
    let order = kahn_order_unique(&unique, false);
    if order.len() != unique.len() {
        let cyclic = cyclic_ticket_ids(tickets);
        return Err(GraphError::Cycle(cyclic));
    }
    Ok(order)
}

/// Tickets exécutables maintenant : état `Planned` ou `Open`, et toutes les
/// dépendances dans l'état `Integrated`. Retour trié par ordre topologique
/// puis par id.
///
/// Une dépendance inconnue rend le ticket non prêt. Les tickets en doublon
/// sont considérés une seule fois (première occurrence retenue) ; la fonction
/// ne panique jamais, même sur un graphe invalide ou cyclique.
pub fn ready_tickets(tickets: &[Ticket]) -> Vec<TicketId> {
    let mut unique: BTreeMap<&str, &Ticket> = BTreeMap::new();
    for ticket in tickets {
        unique.entry(ticket.id.as_str()).or_insert(ticket);
    }

    let mut candidates: Vec<&str> = Vec::new();
    for (&id, ticket) in &unique {
        if !matches!(ticket.state, TicketState::Planned | TicketState::Open) {
            continue;
        }
        let dependencies_integrated = ticket.depends_on.iter().all(|dependency| {
            unique
                .get(dependency.as_str())
                .map(|dep| dep.state == TicketState::Integrated)
                .unwrap_or(false)
        });
        if dependencies_integrated {
            candidates.push(id);
        }
    }

    let order = kahn_order_unique(&unique, true);
    let position: BTreeMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(index, id)| (id.as_str(), index))
        .collect();
    candidates.sort_by(|a, b| {
        let rank_a = position.get(a).copied().unwrap_or(usize::MAX);
        let rank_b = position.get(b).copied().unwrap_or(usize::MAX);
        rank_a.cmp(&rank_b).then_with(|| a.cmp(b))
    });

    candidates.into_iter().map(str::to_string).collect()
}

/// Critères du contrat qu'aucun ticket ne couvre (liste triée d'identifiants).
pub fn uncovered_criteria(tickets: &[Ticket], contract: &Contract) -> Vec<CriteriaId> {
    let covered: BTreeSet<&str> = tickets
        .iter()
        .flat_map(|ticket| ticket.criteria_ids.iter().map(String::as_str))
        .collect();
    let mut missing: BTreeSet<CriteriaId> = BTreeSet::new();
    for criterion in &contract.criteria {
        if !covered.contains(criterion.id.as_str()) {
            missing.insert(criterion.id.clone());
        }
    }
    missing.into_iter().collect()
}