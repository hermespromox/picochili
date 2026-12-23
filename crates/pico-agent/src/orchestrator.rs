//! Multi-agent orchestration (Addendum v16, PC-12).
//!
//! An [`OrchestrationPlan`] groups up to [`MAX_ORCHESTRATED_AGENTS`] agents that
//! are executed either sequentially or in parallel through an injected
//! [`AgentRunner`]. Two paths exist:
//!
//! * [`Orchestrator::run`] preserves the legacy launch-count budget contract
//!   used by existing callers/tests (`DelegationBudget` turns are consumed when
//!   an agent is scheduled).
//! * [`Orchestrator::run_admitted`] uses one parent-wide [`ResourcePool`] with
//!   atomic reservations for every child's turns, calls, bytes, tokens, optional
//!   spend, wall time and concurrency; admission limits concurrency from the
//!   execution profile and available RAM, with deterministic skipped/failed
//!   accounting and no lock held while a child runs.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::resources::{request_for_child, Reservation, ResourcePool};
use crate::subagent::{DelegationBudget, SubAgentSpec};

/// Maximum number of agents allowed in a single orchestration plan.
pub const MAX_ORCHESTRATED_AGENTS: usize = 8;
/// Maximum number of agents run concurrently in [`OrchestratorMode::Parallel`].
pub const MAX_PARALLEL_AGENTS: usize = 4;
/// Maximum nesting depth of orchestration trees (children cannot delegate).
pub const MAX_ORCHESTRATION_DEPTH: u8 = 2;
/// Error message reported when the shared delegation budget is exhausted.
pub const BUDGET_EXHAUSTED_MESSAGE: &str = "delegation budget exhausted";
/// Baseline system RAM reserved before admitting a child worker.
pub const RAM_FLOOR_BYTES: u64 = 12 * 1024 * 1024;
/// Measured conservative per-child RAM budget for dynamic admission.
pub const RAM_PER_CHILD_BYTES: u64 = 8 * 1024 * 1024;
/// Default wall-time reservation per child (180 s turn timeout).
pub const CHILD_WALL_TIME_MS: u64 = 180_000;

/// How a plan executes its agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrchestratorMode {
    /// Run agents one at a time in plan order.
    Sequential,
    /// Run agents concurrently with bounded admission.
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

/// Deployment execution profile for child admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionProfile {
    /// Minimal profile: exactly one child at a time.
    Minimal,
    /// Standard opt-in profile with a measured concurrency of 2 or 4.
    Standard { max_parallel: usize },
}

impl ExecutionProfile {
    /// Build a profile from the configured `max_parallel` value. Only the
    /// minimal `1` and opt-in measured `2`/`4` are accepted.
    pub fn from_max_parallel(max_parallel: usize) -> Result<Self, String> {
        match max_parallel {
            1 => Ok(Self::Minimal),
            2 | 4 => Ok(Self::Standard { max_parallel }),
            other => Err(format!(
                "max_parallel must be 1 (minimal) or an opt-in 2/4 (standard), got {other}"
            )),
        }
    }

    pub fn max_parallel(self) -> usize {
        match self {
            Self::Minimal => 1,
            Self::Standard { max_parallel } => max_parallel,
        }
    }
}

/// Result of dynamic admission before a plan starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionDecision {
    pub profile: ExecutionProfile,
    pub requested_concurrency: usize,
    pub admitted_concurrency: usize,
    pub sequential_fallback: bool,
    pub reason: Option<String>,
}

/// Admit concurrency from the configured profile, requested parallelism and
/// available system RAM. Constrained devices fall back to one child at a time;
/// insufficient RAM admits zero (the plan is refused with a useful reason).
pub fn admit_concurrency(
    profile: ExecutionProfile,
    requested_concurrency: usize,
    available_ram_bytes: Option<u64>,
) -> AdmissionDecision {
    let requested = requested_concurrency.max(1);
    let profile_cap = profile.max_parallel();
    let ram_cap = match available_ram_bytes {
        None => profile_cap,
        Some(available) if available < RAM_FLOOR_BYTES => 0,
        Some(available) => {
            let usable = (available - RAM_FLOOR_BYTES) / RAM_PER_CHILD_BYTES;
            (usable.min(profile_cap as u64)) as usize
        }
    };
    let cap = profile_cap.min(ram_cap);
    let admitted = requested.min(cap);
    if admitted == 0 {
        return AdmissionDecision {
            profile,
            requested_concurrency: requested,
            admitted_concurrency: 0,
            sequential_fallback: false,
            reason: Some(format!(
                "insufficient available RAM for a child worker (need at least {} MiB free)",
                RAM_FLOOR_BYTES / (1024 * 1024)
            )),
        };
    }
    let sequential_fallback = admitted < requested && admitted == 1;
    let reason = if admitted < requested {
        Some(format!(
            "admitted {admitted} of {requested} concurrent children (profile max {profile_cap}, RAM cap {ram_cap})"
        ))
    } else {
        None
    };
    AdmissionDecision {
        profile,
        requested_concurrency: requested,
        admitted_concurrency: admitted,
        sequential_fallback,
        reason,
    }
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
    /// Nesting depth; orchestration trees deeper than
    /// [`MAX_ORCHESTRATION_DEPTH`] are refused.
    pub depth: u8,
}

impl Default for OrchestrationPlan {
    fn default() -> Self {
        Self {
            agents: Vec::new(),
            mode: OrchestratorMode::Sequential,
            failure_policy: FailurePolicy::ContinueOnError,
            budget: DelegationBudget::default(),
            depth: 0,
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
            depth: 0,
        }
    }

    pub fn with_depth(mut self, depth: u8) -> Self {
        self.depth = depth;
        self
    }

    /// Refuse plans that exceed [`MAX_ORCHESTRATED_AGENTS`] or the depth cap.
    pub fn validate(&self) -> Result<(), String> {
        if self.agents.len() > MAX_ORCHESTRATED_AGENTS {
            return Err(format!(
                "orchestration plan has {} agents; maximum is {MAX_ORCHESTRATED_AGENTS}",
                self.agents.len()
            ));
        }
        if self.depth > MAX_ORCHESTRATION_DEPTH {
            return Err(format!(
                "orchestration plan depth {} exceeds maximum {MAX_ORCHESTRATION_DEPTH}",
                self.depth
            ));
        }
        Ok(())
    }

    /// Refuse plans whose agent count exceeds the configured cap with a clear
    /// reason before any child starts.
    pub fn validate_for(&self, max_agents: usize) -> Result<(), String> {
        self.validate()?;
        let cap = max_agents.min(MAX_ORCHESTRATED_AGENTS);
        if self.agents.len() > cap {
            return Err(format!(
                "orchestration plan is oversized: {} agents requested, maximum is {cap}",
                self.agents.len()
            ));
        }
        Ok(())
    }
}

/// Pluggable per-agent executor used by the orchestrator.
pub trait AgentRunner: Send + Sync {
    fn run(&self, agent: &OrchestratedAgent) -> Result<String, String>;

    /// Execute with an optional parent-wide resource reservation. The default
    /// implementation accounts one launch turn and delegates to [`Self::run`];
    /// real runners may consume turns/tool calls directly from the reservation.
    fn run_reserved(
        &self,
        agent: &OrchestratedAgent,
        reservation: Option<Arc<Mutex<Reservation>>>,
    ) -> Result<String, String> {
        if let Some(reservation) = reservation {
            if let Ok(mut guard) = reservation.lock() {
                let _ = guard.try_consume_turn();
            }
        }
        self.run(agent)
    }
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

/// A child that was never started, with a deterministic reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedAgent {
    pub name: String,
    pub reason: String,
}

/// Aggregate result of an orchestration run; outcomes are in plan order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OrchestrationResult {
    pub outcomes: Vec<AgentOutcome>,
    /// Children that were not scheduled (fail-fast or admission refusal).
    pub skipped: Vec<SkippedAgent>,
    /// Children still running when the result was assembled; always zero for
    /// synchronous runs (workers are joined before returning).
    pub running_at_end: usize,
}

impl OrchestrationResult {
    pub fn all_ok(&self) -> bool {
        self.skipped.is_empty()
            && self.running_at_end == 0
            && self.outcomes.iter().all(|outcome| outcome.ok)
    }

    /// True when every one of `total` requested children is accounted for as
    /// completed/failed or skipped, with none left running.
    pub fn all_accounted(&self, total: usize) -> bool {
        self.running_at_end == 0 && self.outcomes.len() + self.skipped.len() == total
    }
}

/// Runs [`OrchestrationPlan`]s.
pub struct Orchestrator;

impl Orchestrator {
    /// Execute `plan` with `runner` using the legacy launch-count budget.
    ///
    /// Plans larger than [`MAX_ORCHESTRATED_AGENTS`] are refused with a single
    /// failed outcome. Outcomes are always returned in plan order.
    pub fn run(plan: OrchestrationPlan, runner: &dyn AgentRunner) -> OrchestrationResult {
        if let Err(message) = plan.validate() {
            return OrchestrationResult {
                outcomes: vec![AgentOutcome::failure("plan", message)],
                ..OrchestrationResult::default()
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

    /// Execute `plan` with parent-wide atomic resource reservations and dynamic
    /// admission. Reservations are acquired before a child starts and settled
    /// (returning unused capacity) after it finishes; the pool lock is never
    /// held across runner I/O.
    pub fn run_admitted(
        plan: OrchestrationPlan,
        runner: &dyn AgentRunner,
        pool: Arc<ResourcePool>,
        admission: AdmissionDecision,
    ) -> OrchestrationResult {
        if let Err(message) = plan.validate() {
            return OrchestrationResult {
                outcomes: vec![AgentOutcome::failure("plan", message)],
                ..OrchestrationResult::default()
            };
        }
        if plan.agents.is_empty() {
            return OrchestrationResult::default();
        }
        if admission.admitted_concurrency == 0 {
            let reason = admission.reason.clone().unwrap_or_else(|| {
                "no concurrency admitted by the execution profile or available RAM".to_string()
            });
            return OrchestrationResult {
                outcomes: vec![AgentOutcome::failure("plan", reason.clone())],
                skipped: plan
                    .agents
                    .iter()
                    .map(|agent| SkippedAgent {
                        name: agent.name.clone(),
                        reason: reason.clone(),
                    })
                    .collect(),
                running_at_end: 0,
            };
        }
        match plan.mode {
            OrchestratorMode::Sequential => run_sequential_admitted(&plan, runner, &pool),
            OrchestratorMode::Parallel => run_parallel_admitted(&plan, runner, &pool, &admission),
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

fn execute_agent_admitted(
    agent: &OrchestratedAgent,
    runner: &dyn AgentRunner,
    pool: &Arc<ResourcePool>,
) -> AgentOutcome {
    let request = request_for_child(
        agent.spec.max_turns,
        agent.spec.max_tool_calls,
        agent.spec.max_output_bytes,
        CHILD_WALL_TIME_MS,
    );
    let reservation = match pool.reserve(&request) {
        Ok(reservation) => Arc::new(Mutex::new(reservation)),
        Err(error) => {
            return AgentOutcome::failure(
                &agent.name,
                format!("resource budget exhausted: {error}"),
            )
        }
    };
    // The pool lock is not held while the child runs.
    let result = runner.run_reserved(agent, Some(Arc::clone(&reservation)));
    if let Ok(mut guard) = reservation.lock() {
        guard.settle();
    }
    match result {
        Ok(summary) => AgentOutcome::success(&agent.name, summary),
        Err(error) => AgentOutcome::failure(&agent.name, error),
    }
}

fn run_sequential(plan: &OrchestrationPlan, runner: &dyn AgentRunner) -> OrchestrationResult {
    let budget = Mutex::new(plan.budget.clone());
    let mut outcomes = Vec::new();
    let mut skipped = Vec::new();
    for (index, agent) in plan.agents.iter().enumerate() {
        let outcome = execute_agent(agent, runner, &budget);
        let failed = !outcome.ok;
        outcomes.push(outcome);
        if failed && plan.failure_policy == FailurePolicy::FailFast {
            for remaining in &plan.agents[index + 1..] {
                skipped.push(SkippedAgent {
                    name: remaining.name.clone(),
                    reason: format!("skipped after fail_fast failure at {}", agent.name),
                });
            }
            break;
        }
    }
    OrchestrationResult {
        outcomes,
        skipped,
        running_at_end: 0,
    }
}

fn run_parallel(plan: &OrchestrationPlan, runner: &dyn AgentRunner) -> OrchestrationResult {
    let total = plan.agents.len();
    let workers = total.clamp(1, MAX_PARALLEL_AGENTS);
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

    finalize_slots(plan, slots, "not started before fail_fast completed")
}

fn finalize_slots(
    plan: &OrchestrationPlan,
    slots: Vec<Mutex<Option<AgentOutcome>>>,
    missing_reason: &str,
) -> OrchestrationResult {
    let mut outcomes = Vec::new();
    let mut skipped = Vec::new();
    for (index, slot) in slots.into_iter().enumerate() {
        let outcome = slot.into_inner().ok().flatten();
        match outcome {
            Some(outcome) => outcomes.push(outcome),
            None => skipped.push(SkippedAgent {
                name: plan.agents[index].name.clone(),
                reason: missing_reason.to_string(),
            }),
        }
    }
    OrchestrationResult {
        outcomes,
        skipped,
        running_at_end: 0,
    }
}

fn run_sequential_admitted(
    plan: &OrchestrationPlan,
    runner: &dyn AgentRunner,
    pool: &Arc<ResourcePool>,
) -> OrchestrationResult {
    let mut outcomes = Vec::new();
    let mut skipped = Vec::new();
    for (index, agent) in plan.agents.iter().enumerate() {
        let outcome = execute_agent_admitted(agent, runner, pool);
        let failed = !outcome.ok;
        outcomes.push(outcome);
        if failed && plan.failure_policy == FailurePolicy::FailFast {
            for remaining in &plan.agents[index + 1..] {
                skipped.push(SkippedAgent {
                    name: remaining.name.clone(),
                    reason: format!("skipped after fail_fast failure at {}", agent.name),
                });
            }
            break;
        }
    }
    OrchestrationResult {
        outcomes,
        skipped,
        running_at_end: 0,
    }
}

fn run_parallel_admitted(
    plan: &OrchestrationPlan,
    runner: &dyn AgentRunner,
    pool: &Arc<ResourcePool>,
    admission: &AdmissionDecision,
) -> OrchestrationResult {
    let total = plan.agents.len();
    let workers = total.min(admission.admitted_concurrency.min(MAX_PARALLEL_AGENTS));
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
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
                if fail_fast && failed.load(Ordering::Acquire) {
                    break;
                }
                let outcome = execute_agent_admitted(&plan.agents[index], runner, pool);
                if !outcome.ok && fail_fast {
                    failed.store(true, Ordering::Release);
                }
                if let Ok(mut slot) = slots[index].lock() {
                    *slot = Some(outcome);
                }
            });
        }
    });

    finalize_slots(plan, slots, "not started before fail_fast completed")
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

    use crate::resources::{ResourceLimits, ResourcePool};
    use std::sync::Arc;

    fn child_agent(name: &str, max_turns: u32) -> OrchestratedAgent {
        OrchestratedAgent::new(
            name,
            format!("task for {name}"),
            SubAgentSpec::new(name, "system").with_max_turns(max_turns),
        )
    }

    fn test_pool(max_turns: u64, max_parallel: usize) -> Arc<ResourcePool> {
        Arc::new(ResourcePool::new(ResourceLimits {
            max_turns,
            max_tool_calls: max_turns.saturating_mul(4),
            max_output_bytes: max_turns.saturating_mul(16 * 1024),
            max_estimated_tokens: max_turns.saturating_mul(1024),
            max_actual_tokens: max_turns.saturating_mul(1024),
            max_spend_micros: crate::resources::UNLIMITED,
            max_wall_time_ms: max_turns.saturating_mul(CHILD_WALL_TIME_MS),
            max_concurrency: max_parallel,
        }))
    }

    #[test]
    fn profile_and_ram_admission_limits_concurrency() {
        assert_eq!(
            ExecutionProfile::from_max_parallel(1).unwrap(),
            ExecutionProfile::Minimal
        );
        assert_eq!(
            ExecutionProfile::from_max_parallel(2).unwrap(),
            ExecutionProfile::Standard { max_parallel: 2 }
        );
        assert_eq!(
            ExecutionProfile::from_max_parallel(4).unwrap(),
            ExecutionProfile::Standard { max_parallel: 4 }
        );
        assert!(ExecutionProfile::from_max_parallel(3).is_err());
        assert!(ExecutionProfile::from_max_parallel(8).is_err());

        // Minimal profile always admits one child at a time even with RAM.
        let minimal = admit_concurrency(ExecutionProfile::Minimal, 4, Some(1024 * 1024 * 1024));
        assert_eq!(minimal.admitted_concurrency, 1);
        assert!(minimal.sequential_fallback);

        // Standard opt-in admits 2/4 on a healthy host.
        let standard2 = admit_concurrency(
            ExecutionProfile::Standard { max_parallel: 2 },
            2,
            Some(1024 * 1024 * 1024),
        );
        assert_eq!(standard2.admitted_concurrency, 2);
        assert!(!standard2.sequential_fallback);
        let standard4 = admit_concurrency(
            ExecutionProfile::Standard { max_parallel: 4 },
            4,
            Some(1024 * 1024 * 1024),
        );
        assert_eq!(standard4.admitted_concurrency, 4);

        // Constrained 64 MiB scenario with minimal profile still admits one.
        let minimal64 = admit_concurrency(ExecutionProfile::Minimal, 4, Some(64 * 1024 * 1024));
        assert_eq!(minimal64.admitted_concurrency, 1);
        // Very constrained RAM falls back sequentially or refuses cleanly.
        let low = admit_concurrency(
            ExecutionProfile::Standard { max_parallel: 4 },
            4,
            Some(20 * 1024 * 1024),
        );
        assert_eq!(low.admitted_concurrency, 1);
        assert!(low.sequential_fallback);
        let insufficient = admit_concurrency(
            ExecutionProfile::Standard { max_parallel: 4 },
            4,
            Some(8 * 1024 * 1024),
        );
        assert_eq!(insufficient.admitted_concurrency, 0);
        assert!(insufficient.reason.as_deref().unwrap().contains("RAM"));
    }

    #[test]
    fn minimal_profile_runs_one_child_at_a_time() {
        let runner = SlowRunner::new();
        let entries = agents(&["a", "b", "c", "d"]);
        let plan = plan(
            entries,
            OrchestratorMode::Parallel,
            FailurePolicy::ContinueOnError,
            DelegationBudget::new(100, 100),
        );
        let pool = test_pool(100, 1);
        let admission = admit_concurrency(ExecutionProfile::Minimal, 4, None);
        let result = Orchestrator::run_admitted(plan, &runner, pool.clone(), admission);

        assert_eq!(result.outcomes.len(), 4);
        assert!(result.all_ok());
        assert_eq!(runner.max_active.load(Ordering::Acquire), 1);
        assert_eq!(pool.usage().concurrency, 0);
        // Default runner accounted one launch turn per child; unused turns
        // (spec max_turns = 4 each) were returned.
        assert_eq!(pool.usage().turns, 4);
    }

    #[test]
    fn standard_profile_parallel_uses_admitted_concurrency_and_accounts_all() {
        let runner = SlowRunner::new();
        let entries = agents(&["a", "b", "c", "d", "e", "f"]);
        let plan = plan(
            entries,
            OrchestratorMode::Parallel,
            FailurePolicy::ContinueOnError,
            DelegationBudget::new(100, 100),
        );
        let pool = test_pool(100, 2);
        let admission = admit_concurrency(
            ExecutionProfile::Standard { max_parallel: 2 },
            2,
            Some(256 * 1024 * 1024),
        );
        let result = Orchestrator::run_admitted(plan, &runner, pool.clone(), admission);

        assert_eq!(result.outcomes.len(), 6);
        assert!(result.all_ok());
        assert_eq!(runner.completed.load(Ordering::Acquire), 6);
        let max_active = runner.max_active.load(Ordering::Acquire);
        assert!(max_active <= 2, "max_active={max_active}");
        assert!(
            max_active > 1,
            "expected admitted concurrency, got {max_active}"
        );
        assert_eq!(pool.usage().concurrency, 0);
    }

    #[test]
    fn quota_exhaustion_returns_unused_and_reports_failed_children() {
        let runner = RecordingRunner::new(&[]);
        let entries = (0..4)
            .map(|index| child_agent(&format!("a{index}"), 4))
            .collect::<Vec<_>>();
        let plan = plan(
            entries,
            OrchestratorMode::Sequential,
            FailurePolicy::ContinueOnError,
            DelegationBudget::new(100, 100),
        );
        // Only one child worth of turns can be reserved (4 turns total, 4 per
        // child); the first child consumes one launch turn and returns three.
        let pool = test_pool(4, 2);
        let admission = admit_concurrency(
            ExecutionProfile::Standard { max_parallel: 2 },
            2,
            Some(256 * 1024 * 1024),
        );
        let result = Orchestrator::run_admitted(plan, &runner, pool.clone(), admission);

        assert_eq!(result.outcomes.len(), 4);
        let ok = result.outcomes.iter().filter(|outcome| outcome.ok).count();
        let failed = result.outcomes.iter().filter(|outcome| !outcome.ok).count();
        assert_eq!(ok, 1);
        assert_eq!(failed, 3);
        assert!(result.outcomes.iter().filter(|o| !o.ok).all(|o| o
            .error
            .as_deref()
            .unwrap_or("")
            .contains("resource budget exhausted")));
        assert_eq!(pool.usage().turns, 1);
        assert_eq!(pool.usage().concurrency, 0);
        assert!(result.all_accounted(4));
    }

    #[test]
    fn fail_fast_accounts_for_skipped_children_deterministically() {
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
        assert_eq!(result.skipped.len(), 2);
        assert_eq!(result.skipped[0].name, "c");
        assert_eq!(result.skipped[1].name, "d");
        assert!(result.skipped[0].reason.contains("fail_fast"));
        assert!(result.all_accounted(4));
        assert_eq!(result.running_at_end, 0);
        assert!(!result.all_ok());

        // Parallel fail-fast finalizes every slot (no leaked/None children).
        let runner = RecordingRunner::new(&["b"]);
        let result = Orchestrator::run(
            plan(
                agents(&["a", "b", "c", "d", "e", "f"]),
                OrchestratorMode::Parallel,
                FailurePolicy::FailFast,
                DelegationBudget::new(100, 100),
            ),
            &runner,
        );
        assert!(result.all_accounted(6));
        assert_eq!(result.running_at_end, 0);
        assert!(result.outcomes.iter().any(|outcome| !outcome.ok));
    }

    #[test]
    fn oversized_and_too_deep_plans_are_refused_clearly() {
        let plan = OrchestrationPlan::new(
            agents(&["a", "b", "c"]),
            OrchestratorMode::Parallel,
            FailurePolicy::ContinueOnError,
            DelegationBudget::new(100, 100),
        );
        let err = plan.validate_for(2).unwrap_err();
        assert!(err.contains("oversized"), "{err}");
        assert!(err.contains("maximum is 2"), "{err}");

        let deep = OrchestrationPlan::new(
            agents(&["a"]),
            OrchestratorMode::Sequential,
            FailurePolicy::ContinueOnError,
            DelegationBudget::new(10, 10),
        )
        .with_depth(MAX_ORCHESTRATION_DEPTH + 1);
        let runner = RecordingRunner::new(&[]);
        let result = Orchestrator::run(deep, &runner);
        assert_eq!(result.outcomes.len(), 1);
        assert!(result.outcomes[0]
            .error
            .as_deref()
            .unwrap()
            .contains("depth"));
        assert!(runner.started().is_empty());
    }

    #[test]
    fn repeated_orchestration_does_not_grow_pool_state() {
        let pool = test_pool(64, 2);
        let admission = admit_concurrency(
            ExecutionProfile::Standard { max_parallel: 2 },
            2,
            Some(256 * 1024 * 1024),
        );
        for _ in 0..10 {
            let runner = RecordingRunner::new(&[]);
            let plan = OrchestrationPlan::new(
                agents(&["a", "b", "c"]),
                OrchestratorMode::Parallel,
                FailurePolicy::ContinueOnError,
                DelegationBudget::new(100, 100),
            );
            let result =
                Orchestrator::run_admitted(plan, &runner, Arc::clone(&pool), admission.clone());
            assert!(result.all_ok());
            assert_eq!(result.outcomes.len(), 3);
        }
        let usage = pool.usage();
        assert_eq!(usage.concurrency, 0);
        assert_eq!(usage.turns, 30, "one accounted launch turn per child");
    }
}
