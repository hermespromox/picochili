//! Multi-agent orchestration (Addendum v16).
//!
//! An [`OrchestrationPlan`] groups up to [`MAX_ORCHESTRATED_AGENTS`] agents that
//! are executed either sequentially or in parallel (capped at
//! [`MAX_PARALLEL_AGENTS`] concurrent runs) through an injected
//! [`AgentRunner`]. A single [`DelegationBudget`] is shared across all agents;
//! each scheduled agent consumes one turn from it, and agents beyond the budget
//! fail with a `"delegation budget exhausted"` outcome.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::subagent::{DelegationBudget, SubAgentSpec};

/// Maximum number of agents allowed in a single orchestration plan.
pub const MAX_ORCHESTRATED_AGENTS: usize = 8;
/// Maximum number of agents run concurrently in [`OrchestratorMode::Parallel`].
pub const MAX_PARALLEL_AGENTS: usize = 4;
/// Error message reported when the shared delegation budget is exhausted.
pub const BUDGET_EXHAUSTED_MESSAGE: &str = "delegation budget exhausted";

/// How a plan executes its agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrchestratorMode {
    /// Run agents one at a time in plan order.
    Sequential,
    /// Run agents concurrently with at most [`MAX_PARALLEL_AGENTS`] at once.
    Parallel,
}

/// What happens after an agent fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailurePolicy {
    /// Keep running the remaining agents.
    ContinueOnError,
    /// Stop scheduling new agents after the first failure.
    FailFast,
}

/// One agent scheduled by an orchestration plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratedAgent {
    pub name: String,
    pub prompt: String,
    pub spec: SubAgentSpec,
}

impl OrchestratedAgent {
    pub fn new(name: impl Into<String>, prompt: impl Into<String>, spec: SubAgentSpec) -> Self {
        Self {
            name: name.into(),
            prompt: prompt.into(),
            spec,
        }
    }
}

/// A validated (at run time) description of a multi-agent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestrationPlan {
    pub agents: Vec<OrchestratedAgent>,
    pub mode: OrchestratorMode,
    pub failure_policy: FailurePolicy,
    pub budget: DelegationBudget,
}

impl Default for OrchestrationPlan {
    fn default() -> Self {
        Self {
            agents: Vec::new(),
            mode: OrchestratorMode::Sequential,
            failure_policy: FailurePolicy::ContinueOnError,
            budget: DelegationBudget::default(),
        }
    }
}

impl OrchestrationPlan {
    pub fn new(
        agents: Vec<OrchestratedAgent>,
        mode: OrchestratorMode,
        failure_policy: FailurePolicy,
        budget: DelegationBudget,
    ) -> Self {
        Self {
            agents,
            mode,
            failure_policy,
            budget,
        }
    }

    /// Refuse plans that exceed [`MAX_ORCHESTRATED_AGENTS`].
    pub fn validate(&self) -> Result<(), String> {
        if self.agents.len() > MAX_ORCHESTRATED_AGENTS {
            return Err(format!(
                "orchestration plan has {} agents; maximum is {MAX_ORCHESTRATED_AGENTS}",
                self.agents.len()
            ));
        }
        Ok(())
    }
}

/// Pluggable per-agent executor used by the orchestrator.
pub trait AgentRunner: Send + Sync {
    fn run(&self, agent: &OrchestratedAgent) -> Result<String, String>;
}

/// Result of one scheduled agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOutcome {
    pub name: String,
    pub ok: bool,
    pub summary: String,
    pub error: Option<String>,
}

impl AgentOutcome {
    fn success(name: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: true,
            summary: summary.into(),
            error: None,
        }
    }

    fn failure(name: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: false,
            summary: String::new(),
            error: Some(error.into()),
        }
    }
}

/// Aggregate result of an orchestration run; outcomes are in plan order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OrchestrationResult {
    pub outcomes: Vec<AgentOutcome>,
}

impl OrchestrationResult {
    pub fn all_ok(&self) -> bool {
        self.outcomes.iter().all(|outcome| outcome.ok)
    }
}

/// Runs [`OrchestrationPlan`]s.
pub struct Orchestrator;

impl Orchestrator {
    /// Execute `plan` with `runner`.
    ///
    /// Plans larger than [`MAX_ORCHESTRATED_AGENTS`] are refused with a single
    /// failed outcome. Outcomes are always returned in plan order.
    pub fn run(plan: OrchestrationPlan, runner: &dyn AgentRunner) -> OrchestrationResult {
        if let Err(message) = plan.validate() {
            return OrchestrationResult {
                outcomes: vec![AgentOutcome::failure("plan", message)],
            };
        }
        if plan.agents.is_empty() {
            return OrchestrationResult::default();
        }
        match plan.mode {
            OrchestratorMode::Sequential => run_sequential(&plan, runner),
            OrchestratorMode::Parallel => run_parallel(&plan, runner),
        }
    }
}

fn execute_agent(
    agent: &OrchestratedAgent,
    runner: &dyn AgentRunner,
    budget: &Mutex<DelegationBudget>,
) -> AgentOutcome {
    let allowed = match budget.lock() {
        Ok(mut budget) => budget.try_consume_turn(),
        Err(_) => return AgentOutcome::failure(&agent.name, "delegation budget lock poisoned"),
    };
    if !allowed {
        return AgentOutcome::failure(&agent.name, BUDGET_EXHAUSTED_MESSAGE);
    }
    match runner.run(agent) {
        Ok(summary) => AgentOutcome::success(&agent.name, summary),
        Err(error) => AgentOutcome::failure(&agent.name, error),
    }
}

fn run_sequential(plan: &OrchestrationPlan, runner: &dyn AgentRunner) -> OrchestrationResult {
    let budget = Mutex::new(plan.budget.clone());
    let mut outcomes = Vec::new();
    for agent in &plan.agents {
        let outcome = execute_agent(agent, runner, &budget);
        let failed = !outcome.ok;
        outcomes.push(outcome);
        if failed && plan.failure_policy == FailurePolicy::FailFast {
            break;
        }
    }
    OrchestrationResult { outcomes }
}

fn run_parallel(plan: &OrchestrationPlan, runner: &dyn AgentRunner) -> OrchestrationResult {
    let total = plan.agents.len();
    let workers = total.min(MAX_PARALLEL_AGENTS);
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let budget = Mutex::new(plan.budget.clone());
    let slots: Vec<Mutex<Option<AgentOutcome>>> = (0..total).map(|_| Mutex::new(None)).collect();
    let fail_fast = plan.failure_policy == FailurePolicy::FailFast;

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if fail_fast && failed.load(Ordering::Acquire) {
                    break;
                }
                let index = next.fetch_add(1, Ordering::AcqRel);
                if index >= total {
                    break;
                }
                let outcome = execute_agent(&plan.agents[index], runner, &budget);
                if !outcome.ok && fail_fast {
                    failed.store(true, Ordering::Release);
                }
                if let Ok(mut slot) = slots[index].lock() {
                    *slot = Some(outcome);
                }
            });
        }
    });

    let outcomes = slots
        .into_iter()
        .filter_map(|slot| slot.into_inner().ok().flatten())
        .collect();
    OrchestrationResult { outcomes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use std::time::Duration;

    fn agent(name: &str) -> OrchestratedAgent {
        OrchestratedAgent::new(
            name,
            format!("task for {name}"),
            SubAgentSpec::new(name, "system"),
        )
    }

    fn agents(names: &[&str]) -> Vec<OrchestratedAgent> {
        names.iter().map(|name| agent(name)).collect()
    }

    fn plan(
        agents: Vec<OrchestratedAgent>,
        mode: OrchestratorMode,
        failure_policy: FailurePolicy,
        budget: DelegationBudget,
    ) -> OrchestrationPlan {
        OrchestrationPlan::new(agents, mode, failure_policy, budget)
    }

    /// Records the order in which agents start; optionally fails named agents.
    struct RecordingRunner {
        fail: HashSet<String>,
        started: Mutex<Vec<String>>,
    }

    impl RecordingRunner {
        fn new(fail: &[&str]) -> Self {
            Self {
                fail: fail.iter().map(|name| (*name).to_string()).collect(),
                started: Mutex::new(Vec::new()),
            }
        }

        fn started(&self) -> Vec<String> {
            self.started.lock().unwrap().clone()
        }
    }

    impl AgentRunner for RecordingRunner {
        fn run(&self, agent: &OrchestratedAgent) -> Result<String, String> {
            self.started.lock().unwrap().push(agent.name.clone());
            if self.fail.contains(&agent.name) {
                Err(format!("boom:{}", agent.name))
            } else {
                Ok(format!("ok:{}:{}", agent.name, agent.prompt))
            }
        }
    }

    #[test]
    fn sequential_runs_in_order_and_returns_plan_order() {
        let runner = RecordingRunner::new(&[]);
        let result = Orchestrator::run(
            plan(
                agents(&["a", "b", "c"]),
                OrchestratorMode::Sequential,
                FailurePolicy::ContinueOnError,
                DelegationBudget::new(10, 10),
            ),
            &runner,
        );

        assert_eq!(runner.started(), vec!["a", "b", "c"]);
        let names: Vec<&str> = result
            .outcomes
            .iter()
            .map(|outcome| outcome.name.as_str())
            .collect();
        assert_eq!(names, vec!["a", "b", "c"]);
        assert!(result.all_ok());
        assert_eq!(result.outcomes[1].summary, "ok:b:task for b");
        assert!(result.outcomes[1].error.is_none());
    }

    #[test]
    fn empty_plan_returns_no_outcomes() {
        let runner = RecordingRunner::new(&[]);
        let result = Orchestrator::run(
            plan(
                Vec::new(),
                OrchestratorMode::Parallel,
                FailurePolicy::FailFast,
                DelegationBudget::new(10, 10),
            ),
            &runner,
        );

        assert!(result.outcomes.is_empty());
        assert!(runner.started().is_empty());
    }

    #[test]
    fn more_than_eight_agents_refused() {
        let names: Vec<String> = (0..9).map(|index| format!("agent{index}")).collect();
        let plan = plan(
            names.iter().map(|name| agent(name)).collect::<Vec<_>>(),
            OrchestratorMode::Sequential,
            FailurePolicy::ContinueOnError,
            DelegationBudget::new(100, 100),
        );
        assert!(plan.validate().is_err());

        let runner = RecordingRunner::new(&[]);
        let result = Orchestrator::run(plan, &runner);
        assert!(!result.all_ok());
        assert_eq!(result.outcomes.len(), 1);
        assert!(!result.outcomes[0].ok);
        assert!(result.outcomes[0]
            .error
            .as_deref()
            .unwrap()
            .contains("maximum"));
        assert!(runner.started().is_empty());
    }

    #[test]
    fn eight_agents_allowed() {
        let entries = agents(&["a", "b", "c", "d", "e", "f", "g", "h"]);
        let plan = plan(
            entries,
            OrchestratorMode::Parallel,
            FailurePolicy::ContinueOnError,
            DelegationBudget::new(100, 100),
        );
        assert!(plan.validate().is_ok());
        let runner = RecordingRunner::new(&[]);
        let result = Orchestrator::run(plan, &runner);
        assert_eq!(result.outcomes.len(), 8);
        assert!(result.all_ok());
    }

    #[test]
    fn budget_exhaustion_marks_remaining_agents_failed() {
        let runner = RecordingRunner::new(&[]);
        let result = Orchestrator::run(
            plan(
                agents(&["a", "b", "c"]),
                OrchestratorMode::Sequential,
                FailurePolicy::ContinueOnError,
                DelegationBudget::new(2, 10),
            ),
            &runner,
        );

        assert_eq!(result.outcomes.len(), 3);
        assert!(result.outcomes[0].ok);
        assert!(result.outcomes[1].ok);
        assert!(!result.outcomes[2].ok);
        assert_eq!(
            result.outcomes[2].error.as_deref(),
            Some(BUDGET_EXHAUSTED_MESSAGE)
        );
        assert_eq!(runner.started(), vec!["a", "b"]);
    }

    #[test]
    fn zero_budget_fails_every_agent() {
        let runner = RecordingRunner::new(&[]);
        let result = Orchestrator::run(
            plan(
                agents(&["a", "b"]),
                OrchestratorMode::Parallel,
                FailurePolicy::ContinueOnError,
                DelegationBudget::new(0, 10),
            ),
            &runner,
        );

        assert_eq!(result.outcomes.len(), 2);
        assert!(result.outcomes.iter().all(|outcome| !outcome.ok));
        assert!(result
            .outcomes
            .iter()
            .all(|outcome| outcome.error.as_deref() == Some(BUDGET_EXHAUSTED_MESSAGE)));
        assert!(runner.started().is_empty());
    }

    #[test]
    fn fail_fast_stops_scheduling_remaining_agents() {
        let runner = RecordingRunner::new(&["b"]);
        let result = Orchestrator::run(
            plan(
                agents(&["a", "b", "c", "d"]),
                OrchestratorMode::Sequential,
                FailurePolicy::FailFast,
                DelegationBudget::new(10, 10),
            ),
            &runner,
        );

        assert_eq!(runner.started(), vec!["a", "b"]);
        assert_eq!(result.outcomes.len(), 2);
        assert!(result.outcomes[0].ok);
        assert!(!result.outcomes[1].ok);
        assert_eq!(result.outcomes[1].error.as_deref(), Some("boom:b"));
    }

    #[test]
    fn continue_on_error_runs_all_agents() {
        let runner = RecordingRunner::new(&["b"]);
        let result = Orchestrator::run(
            plan(
                agents(&["a", "b", "c"]),
                OrchestratorMode::Sequential,
                FailurePolicy::ContinueOnError,
                DelegationBudget::new(10, 10),
            ),
            &runner,
        );

        assert_eq!(runner.started(), vec!["a", "b", "c"]);
        assert_eq!(result.outcomes.len(), 3);
        assert!(result.outcomes[0].ok);
        assert!(!result.outcomes[1].ok);
        assert!(result.outcomes[2].ok);
    }

    /// Tracks concurrency and sleeps so overlap is observable.
    struct SlowRunner {
        active: AtomicUsize,
        max_active: AtomicUsize,
        completed: AtomicUsize,
    }

    impl SlowRunner {
        fn new() -> Self {
            Self {
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                completed: AtomicUsize::new(0),
            }
        }
    }

    impl AgentRunner for SlowRunner {
        fn run(&self, agent: &OrchestratedAgent) -> Result<String, String> {
            let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
            self.max_active.fetch_max(active, Ordering::AcqRel);
            thread::sleep(Duration::from_millis(40));
            self.active.fetch_sub(1, Ordering::AcqRel);
            self.completed.fetch_add(1, Ordering::AcqRel);
            Ok(format!("done:{}", agent.name))
        }
    }

    #[test]
    fn parallel_is_capped_at_four_concurrent_runs() {
        let runner = SlowRunner::new();
        let names: Vec<String> = (0..8).map(|index| format!("agent{index}")).collect();
        let entries: Vec<OrchestratedAgent> =
            names.iter().map(|name| agent(name)).collect::<Vec<_>>();
        let result = Orchestrator::run(
            plan(
                entries,
                OrchestratorMode::Parallel,
                FailurePolicy::ContinueOnError,
                DelegationBudget::new(100, 100),
            ),
            &runner,
        );

        assert_eq!(result.outcomes.len(), 8);
        assert!(result.all_ok());
        assert_eq!(runner.completed.load(Ordering::Acquire), 8);
        let max_active = runner.max_active.load(Ordering::Acquire);
        assert!(max_active <= MAX_PARALLEL_AGENTS, "max_active={max_active}");
        assert!(
            max_active > 1,
            "expected concurrency, max_active={max_active}"
        );
    }

    #[test]
    fn parallel_returns_outcomes_in_plan_order() {
        // Deliberately slow down earlier agents so completion order differs.
        struct ReverseSlowRunner;
        impl AgentRunner for ReverseSlowRunner {
            fn run(&self, agent: &OrchestratedAgent) -> Result<String, String> {
                let delay = match agent.name.as_str() {
                    "a" => 60,
                    "b" => 30,
                    _ => 0,
                };
                thread::sleep(Duration::from_millis(delay));
                if agent.name == "c" {
                    Err("boom:c".to_string())
                } else {
                    Ok(format!("done:{}", agent.name))
                }
            }
        }

        let result = Orchestrator::run(
            plan(
                agents(&["a", "b", "c", "d"]),
                OrchestratorMode::Parallel,
                FailurePolicy::ContinueOnError,
                DelegationBudget::new(100, 100),
            ),
            &ReverseSlowRunner,
        );

        let names: Vec<&str> = result
            .outcomes
            .iter()
            .map(|outcome| outcome.name.as_str())
            .collect();
        assert_eq!(names, vec!["a", "b", "c", "d"]);
        assert!(result.outcomes[0].ok);
        assert!(result.outcomes[1].ok);
        assert!(!result.outcomes[2].ok);
        assert!(result.outcomes[3].ok);
    }

    #[test]
    fn parallel_fail_fast_stops_scheduling_after_failure() {
        struct QuickFailRunner;
        impl AgentRunner for QuickFailRunner {
            fn run(&self, agent: &OrchestratedAgent) -> Result<String, String> {
                if agent.name == "a" {
                    return Err("boom:a".to_string());
                }
                thread::sleep(Duration::from_millis(40));
                Ok(format!("done:{}", agent.name))
            }
        }
        let runner = QuickFailRunner;
        let result = Orchestrator::run(
            plan(
                agents(&["a", "b", "c", "d", "e", "f"]),
                OrchestratorMode::Parallel,
                FailurePolicy::FailFast,
                DelegationBudget::new(100, 100),
            ),
            &runner,
        );

        assert!(!result.all_ok());
        assert!(result.outcomes.iter().any(|outcome| !outcome.ok));
        assert!(result.outcomes.len() < 6);
    }

    #[test]
    fn parallel_shared_budget_limits_total_agents() {
        let runner = RecordingRunner::new(&[]);
        let result = Orchestrator::run(
            plan(
                agents(&["a", "b", "c", "d"]),
                OrchestratorMode::Parallel,
                FailurePolicy::ContinueOnError,
                DelegationBudget::new(2, 10),
            ),
            &runner,
        );

        assert_eq!(result.outcomes.len(), 4);
        let ok_count = result.outcomes.iter().filter(|outcome| outcome.ok).count();
        let exhausted = result
            .outcomes
            .iter()
            .filter(|outcome| outcome.error.as_deref() == Some(BUDGET_EXHAUSTED_MESSAGE))
            .count();
        assert_eq!(ok_count, 2);
        assert_eq!(exhausted, 2);
        assert_eq!(runner.started().len(), 2);
    }
}
