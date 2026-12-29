//! Integration tests for the ticket graph (Itemize phase).

use pico_aidv::graph::{
    ready_tickets, topological_order, uncovered_criteria, validate_dependencies, validate_graph,
    GraphError,
};
use pico_aidv::model::{Contract, Criterion, Ticket, TicketState};

const MISSION: &str = "M17";

/// Builds a ticket with deterministic default values.
fn ticket(id: &str, depends_on: &[&str], criteria_ids: &[&str], state: TicketState) -> Ticket {
    Ticket {
        id: id.to_string(),
        mission_id: MISSION.to_string(),
        title: format!("Ticket {id}"),
        external_ref: None,
        depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
        criteria_ids: criteria_ids.iter().map(|s| s.to_string()).collect(),
        state,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }
}

/// Builds a simple contract from a list of criterion ids.
fn contract(criteria_ids: &[&str]) -> Contract {
    Contract {
        mission_id: MISSION.to_string(),
        revision: 1,
        goal: "Objectif de test".to_string(),
        decisions: Vec::new(),
        exclusions: Vec::new(),
        assumptions: Vec::new(),
        criteria: criteria_ids
            .iter()
            .map(|id| Criterion {
                id: id.to_string(),
                text: format!("Critère {id}"),
            })
            .collect(),
        required_checks: Vec::new(),
    }
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Nominal graph and topological order
// ---------------------------------------------------------------------------

#[test]
fn nominal_graph_three_chain_plus_two_independents_is_valid() {
    // T02 depends on T01, T03 depends on T02; T04 and T05 are independent.
    let tickets = vec![
        ticket("T01", &[], &["AC-01"], TicketState::Open),
        ticket("T02", &["T01"], &["AC-02"], TicketState::Planned),
        ticket("T03", &["T02"], &["AC-03"], TicketState::Planned),
        ticket("T04", &[], &["AC-04"], TicketState::Planned),
        ticket("T05", &[], &["AC-05"], TicketState::Planned),
    ];
    let contract = contract(&["AC-01", "AC-02", "AC-03", "AC-04", "AC-05"]);

    assert_eq!(validate_dependencies(&tickets), Ok(()));
    assert_eq!(validate_graph(&tickets, &contract), Ok(()));
    assert_eq!(
        topological_order(&tickets).unwrap(),
        ids(&["T01", "T02", "T03", "T04", "T05"])
    );
    assert_eq!(
        uncovered_criteria(&tickets, &contract),
        Vec::<String>::new()
    );
}

#[test]
fn topological_order_is_stable_with_shuffled_input() {
    let tickets = vec![
        ticket("T01", &[], &["AC-01"], TicketState::Open),
        ticket("T02", &["T01"], &["AC-02"], TicketState::Planned),
        ticket("T03", &["T02"], &["AC-03"], TicketState::Planned),
        ticket("T04", &[], &["AC-04"], TicketState::Planned),
        ticket("T05", &[], &["AC-05"], TicketState::Planned),
    ];
    let expected = vec![
        "T01".to_string(),
        "T02".to_string(),
        "T03".to_string(),
        "T04".to_string(),
        "T05".to_string(),
    ];

    let mut reversed = tickets.clone();
    reversed.reverse();
    let mut rotated = tickets.clone();
    rotated.rotate_left(2);
    let mut swapped = tickets.clone();
    swapped.swap(0, 3);
    swapped.swap(1, 4);

    assert_eq!(topological_order(&tickets).unwrap(), expected);
    assert_eq!(topological_order(&reversed).unwrap(), expected);
    assert_eq!(topological_order(&rotated).unwrap(), expected);
    assert_eq!(topological_order(&swapped).unwrap(), expected);
}

#[test]
fn topological_order_tie_break_by_id() {
    // Three independent roots, input out of order: sorted output.
    let tickets = vec![
        ticket("T03", &[], &[], TicketState::Planned),
        ticket("T01", &[], &[], TicketState::Planned),
        ticket("T02", &[], &[], TicketState::Planned),
    ];
    assert_eq!(
        topological_order(&tickets).unwrap(),
        ids(&["T01", "T02", "T03"])
    );
}

#[test]
fn topological_order_respects_dependencies_before_dependents() {
    let tickets = vec![
        ticket("B", &["A"], &[], TicketState::Planned),
        ticket("C", &["B"], &[], TicketState::Planned),
        ticket("A", &[], &[], TicketState::Planned),
    ];
    assert_eq!(topological_order(&tickets).unwrap(), ids(&["A", "B", "C"]));
}

// ---------------------------------------------------------------------------
// Cycles
// ---------------------------------------------------------------------------

#[test]
fn cycle_of_two_nodes_is_rejected_sorted() {
    let tickets = vec![
        ticket("B", &["A"], &[], TicketState::Planned),
        ticket("A", &["B"], &[], TicketState::Planned),
    ];
    assert_eq!(
        validate_dependencies(&tickets),
        Err(GraphError::Cycle(ids(&["A", "B"])))
    );
    assert_eq!(
        topological_order(&tickets),
        Err(GraphError::Cycle(ids(&["A", "B"])))
    );
}

#[test]
fn cycle_of_three_nodes_is_rejected_sorted() {
    let tickets = vec![
        ticket("C", &["B"], &[], TicketState::Planned),
        ticket("A", &["C"], &[], TicketState::Planned),
        ticket("B", &["A"], &[], TicketState::Planned),
    ];
    assert_eq!(
        validate_dependencies(&tickets),
        Err(GraphError::Cycle(ids(&["A", "B", "C"])))
    );
    assert_eq!(
        topological_order(&tickets),
        Err(GraphError::Cycle(ids(&["A", "B", "C"])))
    );
}

#[test]
fn cycle_report_excludes_dependent_outside_cycle() {
    // A <-> B forms a cycle; D depends on A without being in the cycle.
    let tickets = vec![
        ticket("A", &["B"], &[], TicketState::Planned),
        ticket("B", &["A"], &[], TicketState::Planned),
        ticket("D", &["A"], &[], TicketState::Planned),
    ];
    assert_eq!(
        validate_dependencies(&tickets),
        Err(GraphError::Cycle(ids(&["A", "B"])))
    );
}

#[test]
fn self_dependency_is_a_cycle() {
    let tickets = vec![ticket("A", &["A"], &[], TicketState::Planned)];
    assert_eq!(
        validate_dependencies(&tickets),
        Err(GraphError::Cycle(ids(&["A"])))
    );
    assert_eq!(
        topological_order(&tickets),
        Err(GraphError::Cycle(ids(&["A"])))
    );
}

// ---------------------------------------------------------------------------
// Duplicates and unknown dependencies
// ---------------------------------------------------------------------------

#[test]
fn duplicate_ticket_id_is_rejected() {
    let tickets = vec![
        ticket("T01", &[], &[], TicketState::Planned),
        ticket("T01", &[], &[], TicketState::Planned),
    ];
    assert_eq!(
        validate_dependencies(&tickets),
        Err(GraphError::DuplicateTicket("T01".to_string()))
    );
    assert_eq!(
        topological_order(&tickets),
        Err(GraphError::DuplicateTicket("T01".to_string()))
    );
}

#[test]
fn unknown_dependency_is_rejected() {
    let tickets = vec![
        ticket("T01", &[], &[], TicketState::Planned),
        ticket("T02", &["T01", "T99"], &[], TicketState::Planned),
    ];
    assert_eq!(
        validate_dependencies(&tickets),
        Err(GraphError::UnknownDependency {
            ticket: "T02".to_string(),
            dependency: "T99".to_string(),
        })
    );
    assert_eq!(
        topological_order(&tickets),
        Err(GraphError::UnknownDependency {
            ticket: "T02".to_string(),
            dependency: "T99".to_string(),
        })
    );
}

// ---------------------------------------------------------------------------
// Criteria
// ---------------------------------------------------------------------------

#[test]
fn unknown_criterion_is_rejected() {
    let tickets = vec![ticket("T01", &[], &["AC-01", "AC-99"], TicketState::Open)];
    let contract = contract(&["AC-01"]);
    assert_eq!(
        validate_graph(&tickets, &contract),
        Err(GraphError::UnknownCriterion {
            ticket: "T01".to_string(),
            criterion: "AC-99".to_string(),
        })
    );
}

#[test]
fn uncovered_criteria_are_rejected_and_listed_sorted() {
    let tickets = vec![ticket("T01", &[], &["AC-01"], TicketState::Open)];
    let contract = contract(&["AC-03", "AC-01", "AC-02"]);
    assert_eq!(
        validate_graph(&tickets, &contract),
        Err(GraphError::UncoveredCriteria(ids(&["AC-02", "AC-03"])))
    );
    assert_eq!(
        uncovered_criteria(&tickets, &contract),
        ids(&["AC-02", "AC-03"])
    );
}

#[test]
fn uncovered_criteria_deduplicates_contract_entries() {
    let tickets = vec![ticket("T01", &[], &["AC-01"], TicketState::Open)];
    let contract = contract(&["AC-01", "AC-02", "AC-02"]);
    assert_eq!(uncovered_criteria(&tickets, &contract), ids(&["AC-02"]));
}

#[test]
fn graph_error_priority_is_documented_and_enforced() {
    // Duplicate + unknown dependency + unknown criterion + uncovered criterion:
    // duplicate comes first.
    let tickets = vec![
        ticket("T01", &["T99"], &["AC-99"], TicketState::Open),
        ticket("T01", &[], &[], TicketState::Open),
    ];
    let contract = contract(&["AC-01", "AC-02"]);
    assert_eq!(
        validate_graph(&tickets, &contract),
        Err(GraphError::DuplicateTicket("T01".to_string()))
    );

    // Unknown dependency before any criterion error.
    let tickets = vec![ticket("T01", &["T99"], &["AC-99"], TicketState::Open)];
    assert_eq!(
        validate_graph(&tickets, &contract),
        Err(GraphError::UnknownDependency {
            ticket: "T01".to_string(),
            dependency: "T99".to_string(),
        })
    );

    // Cycle before any criterion error.
    let tickets = vec![
        ticket("T01", &["T02"], &["AC-99"], TicketState::Open),
        ticket("T02", &["T01"], &[], TicketState::Open),
    ];
    assert_eq!(
        validate_graph(&tickets, &contract),
        Err(GraphError::Cycle(ids(&["T01", "T02"])))
    );

    // Unknown criterion before uncovered criterion.
    let tickets = vec![ticket("T01", &[], &["AC-99"], TicketState::Open)];
    assert_eq!(
        validate_graph(&tickets, &contract),
        Err(GraphError::UnknownCriterion {
            ticket: "T01".to_string(),
            criterion: "AC-99".to_string(),
        })
    );

    // Uncovered criterion last.
    let tickets = vec![ticket("T01", &[], &["AC-01"], TicketState::Open)];
    assert_eq!(
        validate_graph(&tickets, &contract),
        Err(GraphError::UncoveredCriteria(ids(&["AC-02"])))
    );
}

// ---------------------------------------------------------------------------
// ready_tickets
// ---------------------------------------------------------------------------

#[test]
fn ready_tickets_empty_when_dependency_not_integrated() {
    let tickets = vec![
        // T01 is in progress (not ready); its dependents are not ready.
        ticket("T01", &[], &[], TicketState::Running),
        ticket("T02", &["T01"], &[], TicketState::Open),
        ticket("T03", &["T01"], &[], TicketState::Ready),
    ];
    assert_eq!(ready_tickets(&tickets), Vec::<String>::new());
}

#[test]
fn ready_tickets_returns_tickets_with_integrated_dependencies() {
    let tickets = vec![
        ticket("T01", &[], &[], TicketState::Integrated),
        ticket("T02", &["T01"], &[], TicketState::Planned),
        ticket("T03", &["T01"], &[], TicketState::Open),
    ];
    assert_eq!(ready_tickets(&tickets), ids(&["T02", "T03"]));
}

#[test]
fn ready_tickets_excludes_ready_and_running_states() {
    let tickets = vec![
        ticket("T01", &[], &[], TicketState::Integrated),
        ticket("T02", &["T01"], &[], TicketState::Ready),
        ticket("T03", &["T01"], &[], TicketState::Running),
        ticket("T04", &["T01"], &[], TicketState::Checking),
        ticket("T05", &["T01"], &[], TicketState::Accepted),
        ticket(
            "T06",
            &["T01"],
            &[],
            TicketState::Blocked { reason: "x".into() },
        ),
        ticket("T07", &["T01"], &[], TicketState::Cancelled),
        ticket("T08", &["T01"], &[], TicketState::Planned),
        ticket("T09", &["T01"], &[], TicketState::Open),
    ];
    assert_eq!(ready_tickets(&tickets), ids(&["T08", "T09"]));
}

#[test]
fn ready_tickets_unknown_dependency_is_not_ready() {
    let tickets = vec![ticket("T01", &["T99"], &[], TicketState::Open)];
    assert_eq!(ready_tickets(&tickets), Vec::<String>::new());
}

#[test]
fn ready_tickets_sorted_by_topological_order_then_id() {
    // T04 (depends on integrated T01) and T02 (root) are ready, T05 too;
    // Kahn topological order (T01, T02, T04, T05) places T02 before T04/T05.
    let tickets = vec![
        ticket("T01", &[], &[], TicketState::Integrated),
        ticket("T05", &["T01"], &[], TicketState::Open),
        ticket("T02", &[], &[], TicketState::Planned),
        ticket("T04", &["T01"], &[], TicketState::Planned),
    ];
    // Available roots: T01 (processed), T02. Then T04/T05 (dependents of T01).
    // Kahn topological order: T01, T02, T04, T05 -> candidates T02, T04, T05.
    assert_eq!(ready_tickets(&tickets), ids(&["T02", "T04", "T05"]));
}

#[test]
fn ready_tickets_tie_break_by_id_without_dependencies() {
    let tickets = vec![
        ticket("T10", &[], &[], TicketState::Open),
        ticket("T02", &[], &[], TicketState::Planned),
        ticket("T01", &[], &[], TicketState::Open),
        ticket("T03", &[], &[], TicketState::Ready),
    ];
    assert_eq!(ready_tickets(&tickets), ids(&["T01", "T02", "T10"]));
}

#[test]
fn ready_tickets_does_not_panic_on_cyclic_graph() {
    let tickets = vec![
        ticket("T01", &["T02"], &[], TicketState::Planned),
        ticket("T02", &["T01"], &[], TicketState::Planned),
        ticket("T03", &[], &[], TicketState::Open),
    ];
    // T03 is isolated and ready; the cycle does not prevent the function from returning.
    assert_eq!(ready_tickets(&tickets), ids(&["T03"]));
}
