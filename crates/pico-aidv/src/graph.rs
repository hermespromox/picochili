//! Ticket graph validation (Itemize phase, gate before Do) and
//! execution order computation.
//!
//! Spec rules (§3 Itemize "Gate before Do"):
//! - acyclic graph;
//! - all dependencies must refer to existing tickets;
//! - no duplicate ticket (unique id);
//! - every AC-XX criterion of the contract is covered by at least one ticket;
//! - every `criteria_ids` of a ticket must exist in the contract.
//!
//! All functions are pure and deterministic: for the same input,
//! they return the same result, in the same order (id sort as
//! tie-breaker). Errors are also canonical: when several violations
//! coexist, the highest-priority one is chosen according to an order
//! independent of the ticket input order.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{Contract, CriteriaId, Ticket, TicketId, TicketState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    DuplicateTicket(TicketId),
    UnknownDependency {
        ticket: TicketId,
        dependency: TicketId,
    },
    Cycle(Vec<TicketId>),
    UnknownCriterion {
        ticket: TicketId,
        criterion: CriteriaId,
    },
    /// Contract criteria that no ticket covers (ticket subject to the contract).
    UncoveredCriteria(Vec<CriteriaId>),
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for GraphError {}

/// First duplicated ticket id (lexicographically smallest).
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

/// First unknown dependency, sorted by (ticket id, dependency id).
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

/// Sorted set of tickets belonging to at least one cycle.
///
/// A node is cyclic if it can reach itself by following at least
/// one dependency edge. Only nodes actually in a cycle are
/// reported: a ticket that depends on a cycle without being part of it is excluded.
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

/// Validates dependencies only: duplicates, unknown dependencies,
/// cycles. Does not look at the contract.
///
/// Error priority (canonical, independent of input order):
/// 1. `DuplicateTicket(id)` for the smallest duplicated id;
/// 2. `UnknownDependency` for the smallest (ticket, dependency) pair;
/// 3. `Cycle(ids)` with the sorted list of tickets participating in a cycle.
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

/// Full Itemize gate: valid dependencies + criteria coverage.
///
/// Error priority: first the dependency errors from
/// [`validate_dependencies`] (duplicate, then unknown dependency, then cycle),
/// then `UnknownCriterion` for the smallest (ticket, unknown criterion) pair,
/// finally `UncoveredCriteria` with the sorted list of contract criteria
/// that no ticket covers.
pub fn validate_graph(tickets: &[Ticket], contract: &Contract) -> Result<(), GraphError> {
    validate_dependencies(tickets)?;

    let contract_ids: BTreeSet<&str> = contract.criteria.iter().map(|c| c.id.as_str()).collect();
    let mut ordered: Vec<&Ticket> = tickets.iter().collect();
    ordered.sort_by(|a, b| a.id.cmp(&b.id));
    for ticket in ordered {
        let criteria: BTreeSet<&str> = ticket.criteria_ids.iter().map(String::as_str).collect();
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

/// Deterministic Kahn topological sort on tickets with unique ids.
///
/// `break_cycles` at `true` produces a deterministic total order even in
/// the presence of a cycle or unknown dependencies (blocked nodes are
/// emitted by increasing id once available nodes are exhausted). Used
/// for ordering [`ready_tickets`], which must never panic on
/// an invalid graph.
fn kahn_order_unique(unique: &BTreeMap<&str, &Ticket>, break_cycles: bool) -> Vec<TicketId> {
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

/// Deterministic topological execution order (dependencies before dependents).
/// Returns `GraphError::Cycle` if the graph contains one.
///
/// `validate_dependencies` is applied first: a duplicate or an
/// unknown dependency returns the corresponding error. At each step, the
/// available node with the smallest id is emitted (id sort).
pub fn topological_order(tickets: &[Ticket]) -> Result<Vec<TicketId>, GraphError> {
    validate_dependencies(tickets)?;
    let unique: BTreeMap<&str, &Ticket> = tickets.iter().map(|t| (t.id.as_str(), t)).collect();
    let order = kahn_order_unique(&unique, false);
    if order.len() != unique.len() {
        let cyclic = cyclic_ticket_ids(tickets);
        return Err(GraphError::Cycle(cyclic));
    }
    Ok(order)
}

/// Tickets executable now: state `Planned` or `Open`, and all
/// dependencies in state `Integrated`. Returned sorted by topological order
/// then by id.
///
/// An unknown dependency makes the ticket not ready. Duplicate tickets
/// are considered only once (first occurrence kept); the function
/// never panics, even on an invalid or cyclic graph.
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

/// Contract criteria that no ticket covers (sorted list of identifiers).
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
