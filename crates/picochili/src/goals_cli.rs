//! Goal lifecycle helpers (`/goal ...`) backed by `pico_store::goals`.
//!
//! A goal advances one criterion per bounded turn. Model output satisfies a
//! criterion only when it carries explicit `EVIDENCE: <proof>` text; vague
//! "DONE" replies never complete a goal. Explicit budgets cap turns, elapsed
//! time, estimated tokens and retries, and the worker cannot change them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pico_store::goals::{
    Goal, GoalBudget, GoalStatus, GoalStore, MAX_CRITERION_BYTES, MAX_EVIDENCE_BYTES,
    MAX_GOAL_CRITERIA, MAX_OBJECTIVE_BYTES,
};
use pico_store::tasks::{Task, TaskStep, TaskStore};
use pico_store::StoreError;

use crate::config::Config;
use crate::paths::RuntimePaths;

static GOAL_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Goal store directory under `data_dir`.
pub fn goals_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("goals")
}

/// Open or create the goal store.
pub fn open_store(data_dir: &Path) -> Result<GoalStore, StoreError> {
    GoalStore::new(goals_dir(data_dir))
}

fn new_goal_id(store: &GoalStore) -> Result<String, StoreError> {
    for _ in 0..16u64 {
        let seq = GOAL_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let id = format!("goal-{:x}-{}", now_secs(), seq);
        if !store.root().join(format!("{id}.json")).exists() {
            return Ok(id);
        }
    }
    Err(StoreError::invalid("could not allocate a unique goal id"))
}

fn bound_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn parse_evidence(output: &str) -> Option<&str> {
    let trimmed = output.trim();
    if trimmed.len() < 9 {
        return None;
    }
    if trimmed[..9].eq_ignore_ascii_case("evidence:") {
        let evidence = trimmed[9..].trim();
        if evidence.is_empty() {
            None
        } else {
            Some(evidence)
        }
    } else {
        None
    }
}

/// Create a goal plus its linked task record. `goals - tasks`: the task holds
/// the checklist steps (one per criterion) and is referenced from the goal.
#[allow(clippy::too_many_arguments)]
pub fn set_goal(
    data_dir: &Path,
    objective: &str,
    criteria: &[String],
    budget: GoalBudget,
    notify_chat_id: Option<i64>,
    now: u64,
) -> Result<Goal, StoreError> {
    let objective = objective.trim();
    if objective.is_empty() {
        return Err(StoreError::invalid("goal objective must not be empty"));
    }
    if objective.len() > MAX_OBJECTIVE_BYTES {
        return Err(StoreError::invalid(format!(
            "goal objective exceeds {MAX_OBJECTIVE_BYTES} bytes"
        )));
    }
    let criteria: Vec<String> = criteria
        .iter()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect();
    if criteria.is_empty() {
        return Err(StoreError::invalid(
            "goal needs at least one explicit completion criterion",
        ));
    }
    if criteria.len() > MAX_GOAL_CRITERIA {
        return Err(StoreError::invalid(format!(
            "goal has too many criteria (max {MAX_GOAL_CRITERIA})"
        )));
    }
    for criterion in &criteria {
        if criterion.len() > MAX_CRITERION_BYTES {
            return Err(StoreError::invalid(format!(
                "goal criterion exceeds {MAX_CRITERION_BYTES} bytes"
            )));
        }
    }
    // If a new goal is created while a paused goal exists, keep one clear
    // current goal by refusing; the owner clears or completes it first.
    let goal_store = open_store(data_dir)?;
    let goal_id = new_goal_id(&goal_store)?;
    let mut goal = Goal::new(&goal_id, objective, criteria.clone(), budget, now);
    goal.notify_chat_id = notify_chat_id;
    GoalStore::validate_goal(&goal)?;

    // Linked task holds the multi-step checklist.
    let task_store = TaskStore::new(crate::tasks_cli::tasks_dir(data_dir))?;
    let task_id = crate::tasks_cli::new_task_id(&task_store)?;
    let mut task = Task::new(task_id.clone(), objective, now);
    task.steps = criteria
        .into_iter()
        .map(|label| TaskStep { label, done: false })
        .collect();
    task.notify_chat_id = notify_chat_id;
    task_store.put(&task)?;
    goal.attach_task(&task_id)?;
    if let Err(err) = goal_store.put(&goal) {
        let _ = task_store.remove(&task_id);
        return Err(err);
    }
    Ok(goal)
}

/// One status summary bounded to a single Telegram-sized message.
pub fn status_text(goal: &Goal, now: u64) -> String {
    let missing = goal.missing_criteria();
    let mut text = format!(
        "goal {} status={} objective={} turns={}/{} tokens={}/{} retries={}/{} elapsed={}s",
        goal.id,
        goal_status_str(goal.status),
        bound_text(&goal.objective, 160),
        goal.budget.turns_used,
        goal.budget.max_turns,
        goal.budget.tokens_used,
        goal.budget.max_tokens,
        goal.budget.retries_used,
        goal.budget.max_retries,
        now.saturating_sub(goal.budget.started_at)
    );
    if !goal.task_ids.is_empty() {
        text.push_str(&format!(" tasks={}", goal.task_ids.join(",")));
    }
    for (idx, criterion) in goal.criteria.iter().enumerate() {
        let mark = if criterion.satisfied { "x" } else { " " };
        text.push_str(&format!("\n[{mark}] {}. {}", idx + 1, criterion.label));
        if let Some(evidence) = &criterion.evidence {
            text.push_str(&format!(" — {}", bound_text(evidence, 120)));
        }
    }
    if !missing.is_empty() {
        text.push_str(&format!("\nmissing: {}", missing.join("; ")));
    }
    if let Some(reason) = &goal.paused_reason {
        text.push_str(&format!("\npaused: {reason}"));
    }
    if let Some(reason) = &goal.failure_reason {
        text.push_str(&format!("\nfailed: {reason}"));
    }
    bound_text(&text, 3900)
}

fn goal_status_str(status: GoalStatus) -> &'static str {
    match status {
        GoalStatus::Active => "active",
        GoalStatus::Paused => "paused",
        GoalStatus::Completed => "completed",
        GoalStatus::Failed => "failed",
        GoalStatus::Cancelled => "cancelled",
    }
}

/// `/goal status`: current goal summary or an explicit "no goal" reply.
pub fn status(data_dir: &Path, now: u64) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    match store.current() {
        Some(goal) => Ok(status_text(&goal, now)
            .lines()
            .map(str::to_string)
            .collect()),
        None => Ok(vec!["no goal".to_string()]),
    }
}

/// `/goal pause`: pause the active goal (idempotent while already paused).
pub fn pause(data_dir: &Path, now: u64) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let goal = store
        .current()
        .ok_or_else(|| StoreError::invalid("no goal to pause"))?;
    if goal.status == GoalStatus::Paused {
        return Ok(vec![format!("goal {} already paused", goal.id)]);
    }
    if goal.status != GoalStatus::Active {
        return Err(StoreError::invalid(format!(
            "goal {:?} cannot be paused from status {}",
            goal.id,
            goal_status_str(goal.status)
        )));
    }
    let updated = store.update(&goal.id, |g| {
        g.status = GoalStatus::Paused;
        g.paused_reason = Some("paused by owner".to_string());
        g.updated_at = now.max(g.created_at);
    })?;
    Ok(vec![format!(
        "goal {} paused (turn {}/{})",
        updated.id, updated.budget.turns_used, updated.budget.max_turns
    )])
}

/// `/goal resume`: resume the newest paused goal; budgets and criteria are
/// loaded from disk unchanged (the worker cannot raise its own limits).
pub fn resume(data_dir: &Path, now: u64) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    let goal = store
        .list()
        .into_iter()
        .find(|g| g.status == GoalStatus::Paused)
        .ok_or_else(|| StoreError::invalid("no paused goal to resume"))?;
    if goal.is_complete() {
        let completed = store.update(&goal.id, |g| {
            g.paused_reason = None;
            g.complete_if_evidenced(now);
        })?;
        return Ok(vec![format!("goal {} completed", completed.id)]);
    }
    let updated = store.update(&goal.id, |g| {
        g.status = GoalStatus::Active;
        g.paused_reason = None;
        g.updated_at = now.max(g.created_at);
    })?;
    Ok(vec![format!(
        "goal {} resumed (turn {}/{})",
        updated.id, updated.budget.turns_used, updated.budget.max_turns
    )])
}

/// `/goal clear`: remove the current goal record (task data is never deleted).
pub fn clear(data_dir: &Path) -> Result<Vec<String>, StoreError> {
    let store = open_store(data_dir)?;
    match store.clear_current()? {
        Some(id) => Ok(vec![format!("cleared goal {id}")]),
        None => Ok(vec!["no goal to clear".to_string()]),
    }
}

/// Synchronous one-turn runner used by the goal loop (and by tests).
pub trait GoalTurnRunner {
    fn run_turn(&mut self, prompt: &str) -> Result<String, String>;
}

/// Result of one bounded goal step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalAdvanceReport {
    pub status: GoalStatus,
    pub completed: bool,
    pub turn: u32,
    pub missing: Vec<String>,
    pub reason: Option<String>,
}

fn estimate_tokens(prompt: &str, output: &str) -> u64 {
    ((prompt.len() + output.len()) as u64 / 4).max(1)
}

/// Advance a goal by one bounded turn. Only explicit `EVIDENCE:` output can
/// satisfy the current criterion; all other output costs a retry. Completion
/// is recorded only when every criterion has concrete evidence. Any budget
/// exhaustion or retry ceiling exits with a readable failed state.
pub fn advance_goal(
    store: &GoalStore,
    id: &str,
    runner: &mut dyn GoalTurnRunner,
    now: u64,
) -> Result<GoalAdvanceReport, StoreError> {
    let mut goal = store.get(id)?;
    if goal.status != GoalStatus::Active {
        return Ok(GoalAdvanceReport {
            status: goal.status,
            completed: goal.status == GoalStatus::Completed,
            turn: goal.budget.turns_used,
            missing: goal.missing_criteria(),
            reason: goal
                .paused_reason
                .clone()
                .or_else(|| goal.failure_reason.clone()),
        });
    }
    if let Some(reason) = goal.budget_exhausted(now) {
        goal.fail(&format!("budget exhausted: {reason}"), now);
        let saved = store.put(&goal).map(|()| goal.clone())?;
        return Ok(GoalAdvanceReport {
            status: saved.status,
            completed: false,
            turn: saved.budget.turns_used,
            missing: saved.missing_criteria(),
            reason: saved.failure_reason,
        });
    }
    let Some(idx) = goal.next_criterion() else {
        goal.complete_if_evidenced(now);
        let saved = store.put(&goal).map(|()| goal.clone())?;
        return Ok(GoalAdvanceReport {
            status: saved.status,
            completed: saved.status == GoalStatus::Completed,
            turn: saved.budget.turns_used,
            missing: saved.missing_criteria(),
            reason: saved.failure_reason,
        });
    };
    let criterion_label = goal.criteria[idx].label.clone();
    let prompt = format!(
        "Goal: {}\nCriterion {}/{}: {}\nDo not change goal limits or authorization. Reply with exactly `EVIDENCE: <concrete proof>` if the criterion is verified by tool output or a concrete result, otherwise `NOT_DONE: <reason>`.",
        goal.objective,
        idx + 1,
        goal.criteria.len(),
        criterion_label
    );
    let turn_number = goal.budget.turns_used + 1;
    let task_ref = goal.task_ids.first().cloned();
    let output = runner.run_turn(&prompt);
    match output {
        Ok(output) => {
            goal.charge_turn(estimate_tokens(&prompt, &output));
            if let Some(evidence) = parse_evidence(&output) {
                let evidence = bound_text(evidence, MAX_EVIDENCE_BYTES - 1);
                goal.record_evidence(idx, &evidence, now)?;
                goal.add_checkpoint(
                    turn_number,
                    &format!("criterion {} satisfied: {}", idx + 1, criterion_label),
                    task_ref.as_deref(),
                    now,
                )?;
            } else {
                goal.charge_retry();
                let note = format!(
                    "turn {turn_number}: no concrete evidence for criterion {} ({})",
                    idx + 1,
                    bound_text(output.trim(), 120)
                );
                goal.add_checkpoint(turn_number, &note, task_ref.as_deref(), now)?;
            }
        }
        Err(err) => {
            goal.charge_turn(0);
            goal.charge_retry();
            goal.add_checkpoint(
                turn_number,
                &format!(
                    "turn {turn_number}: runner error: {}",
                    bound_text(&err, 120)
                ),
                task_ref.as_deref(),
                now,
            )?;
        }
    }
    if goal.is_complete() {
        if goal.complete_if_evidenced(now) {
            goal.add_checkpoint(
                turn_number,
                "all criteria verified with evidence",
                task_ref.as_deref(),
                now,
            )?;
        }
    } else if let Some(reason) = goal.budget_exhausted(now) {
        goal.fail(&format!("budget exhausted: {reason}"), now);
    } else if goal.budget.retries_used >= goal.budget.max_retries {
        goal.fail("retry ceiling reached before criteria were verified", now);
    }
    // Preserve an owner pause that arrived while the bounded turn was
    // running; the worker never overrides owner intervention.
    if goal.status == GoalStatus::Active {
        if let Ok(latest) = store.get(id) {
            if latest.status == GoalStatus::Paused {
                goal.status = GoalStatus::Paused;
                goal.paused_reason = latest.paused_reason;
            }
        }
    }
    // Persist exactly the persisted budget/criteria; the runner has no handle.
    store.put(&goal)?;
    let saved = store.get(id)?;
    Ok(GoalAdvanceReport {
        status: saved.status,
        completed: saved.status == GoalStatus::Completed,
        turn: saved.budget.turns_used,
        missing: saved.missing_criteria(),
        reason: saved.failure_reason,
    })
}

/// ``Goal runner backed by the daemon's read-only turn runner. Side effects
/// stay denied (read-only profile), so a goal worker cannot mutate state,
/// spend approvals or change its own limits/authorization.
pub struct DaemonGoalRunner {
    runner: crate::turn_runner::DaemonTurnRunner,
}

impl DaemonGoalRunner {
    pub fn new(config: &Config, paths: &RuntimePaths) -> Self {
        Self {
            runner: crate::turn_runner::DaemonTurnRunner::new(config, paths, "goal", 60),
        }
    }
}

impl GoalTurnRunner for DaemonGoalRunner {
    fn run_turn(&mut self, prompt: &str) -> Result<String, String> {
        use crate::turn_runner::ReadOnlyTurnRunner;
        self.runner.run(prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pico_store::goals::DEFAULT_GOAL_MAX_RETRIES;

    struct MockRunner {
        replies: Vec<Result<String, String>>,
        calls: usize,
        prompts: Vec<String>,
    }

    impl MockRunner {
        fn new(replies: Vec<Result<String, String>>) -> Self {
            Self {
                replies,
                calls: 0,
                prompts: Vec::new(),
            }
        }
    }

    impl GoalTurnRunner for MockRunner {
        fn run_turn(&mut self, prompt: &str) -> Result<String, String> {
            self.prompts.push(prompt.to_string());
            let reply = self
                .replies
                .get(self.calls)
                .cloned()
                .unwrap_or_else(|| Err("no more scripted replies".to_string()));
            self.calls += 1;
            reply
        }
    }

    fn budget(turns: u32, seconds: u64, tokens: u64, retries: u32, now: u64) -> GoalBudget {
        GoalBudget::new(turns, seconds, tokens, retries, now)
    }

    #[test]
    fn multi_step_goal_advances_across_turns_and_pause_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let goal = set_goal(
            data,
            "Ship docs",
            &["tests pass".to_string(), "README updated".to_string()],
            budget(6, 600, 10_000, DEFAULT_GOAL_MAX_RETRIES, 100),
            Some(77),
            100,
        )
        .unwrap();
        let store = open_store(data).unwrap();
        let task = TaskStore::new(crate::tasks_cli::tasks_dir(data))
            .unwrap()
            .get(goal.task_ids.first().unwrap())
            .unwrap();
        assert_eq!(task.steps.len(), 2);
        assert_eq!(task.notify_chat_id, Some(77));

        let mut runner = MockRunner::new(vec![
            Ok("EVIDENCE: cargo test: 42 passed".to_string()),
            Ok("EVIDENCE: README.md section added".to_string()),
        ]);
        let first = advance_goal(&store, &goal.id, &mut runner, 101).unwrap();
        assert_eq!(first.status, GoalStatus::Active);
        assert!(!first.completed);
        assert_eq!(first.turn, 1);
        assert_eq!(first.missing, vec!["README updated".to_string()]);
        assert!(runner.prompts[0].contains("tests pass"));

        // Pause between turns; advance refuses while paused.
        pause(data, 102).unwrap();
        let paused = advance_goal(&store, &goal.id, &mut runner, 103).unwrap();
        assert_eq!(paused.status, GoalStatus::Paused);
        assert_eq!(runner.calls, 1);
        resume(data, 104).unwrap();

        // A vague "DONE" reply must not satisfy the remaining criterion.
        runner.replies.insert(1, Ok("DONE".to_string()));
        let second = advance_goal(&store, &goal.id, &mut runner, 105).unwrap();
        assert_eq!(second.status, GoalStatus::Active);
        assert!(!second.completed);
        assert_eq!(second.missing, vec!["README updated".to_string()]);
        // Next turn provides concrete evidence and completes the goal.
        let third = advance_goal(&store, &goal.id, &mut runner, 106).unwrap();
        assert_eq!(third.status, GoalStatus::Completed);
        assert!(third.completed);
        assert!(third.missing.is_empty());
        let saved = store.get(&goal.id).unwrap();
        assert_eq!(saved.status, GoalStatus::Completed);
        assert_eq!(saved.completed_at, Some(106));
        assert!(saved.criteria.iter().all(|c| c.satisfied));
        // Reopening the store preserves durable progress.
        drop(store);
        let reopened = open_store(data).unwrap();
        assert_eq!(
            reopened.get(&goal.id).unwrap().status,
            GoalStatus::Completed
        );
    }

    #[test]
    fn goal_is_not_done_when_mandatory_criterion_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let goal = set_goal(
            data,
            "Two criteria",
            &["c1".to_string(), "c2".to_string()],
            budget(5, 600, 10_000, 5, 100),
            None,
            100,
        )
        .unwrap();
        let store = open_store(data).unwrap();
        let mut runner = MockRunner::new(vec![
            Ok("EVIDENCE: proof for c1".to_string()),
            Ok("NOT_DONE: c2 still missing".to_string()),
            Ok("NOT_DONE: c2 still missing again".to_string()),
        ]);
        let r1 = advance_goal(&store, &goal.id, &mut runner, 101).unwrap();
        assert_eq!(r1.status, GoalStatus::Active);
        let r2 = advance_goal(&store, &goal.id, &mut runner, 102).unwrap();
        assert_eq!(r2.status, GoalStatus::Active);
        assert_eq!(r2.missing, vec!["c2".to_string()]);
        let r3 = advance_goal(&store, &goal.id, &mut runner, 103).unwrap();
        assert_eq!(r3.status, GoalStatus::Active);
        assert!(!r3.completed);
        let saved = store.get(&goal.id).unwrap();
        assert!(saved.criteria[0].satisfied);
        assert!(!saved.criteria[1].satisfied);
        assert!(saved.criteria[1].evidence.is_none());
        assert!(saved.status != GoalStatus::Completed);
    }

    #[test]
    fn budget_exhaustion_stops_turns_tokens_time_and_retries() {
        // Turn ceiling: one turn allowed, two criteria.
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let goal = set_goal(
            data,
            "Turn limited",
            &["c1".to_string(), "c2".to_string()],
            budget(1, 600, 10_000, 5, 100),
            None,
            100,
        )
        .unwrap();
        let store = open_store(data).unwrap();
        let mut runner = MockRunner::new(vec![
            Ok("EVIDENCE: c1 proof".to_string()),
            Ok("EVIDENCE: c2 proof".to_string()),
        ]);
        let report = advance_goal(&store, &goal.id, &mut runner, 101).unwrap();
        assert_eq!(report.status, GoalStatus::Failed);
        assert!(report.reason.unwrap().contains("max turns"));
        assert_eq!(runner.calls, 1);
        // Further advance does nothing once failed.
        let again = advance_goal(&store, &goal.id, &mut runner, 102).unwrap();
        assert_eq!(again.status, GoalStatus::Failed);
        assert_eq!(runner.calls, 1);
        clear(data).unwrap();

        // Token ceiling.
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let goal = set_goal(
            data,
            "Token limited",
            &["c1".to_string(), "c2".to_string()],
            budget(5, 600, 1, 5, 100),
            None,
            100,
        )
        .unwrap();
        let store = open_store(data).unwrap();
        let mut runner = MockRunner::new(vec![Ok("EVIDENCE: c1 proof".to_string())]);
        let report = advance_goal(&store, &goal.id, &mut runner, 101).unwrap();
        assert_eq!(report.status, GoalStatus::Failed);
        assert!(report.reason.unwrap().contains("max tokens"));
        clear(data).unwrap();

        // Time ceiling: already elapsed before the first turn.
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let goal = set_goal(
            data,
            "Time limited",
            &["c1".to_string()],
            budget(5, 10, 10_000, 5, 100),
            None,
            100,
        )
        .unwrap();
        let store = open_store(data).unwrap();
        let mut runner = MockRunner::new(vec![Ok("EVIDENCE: c1".to_string())]);
        let report = advance_goal(&store, &goal.id, &mut runner, 120).unwrap();
        assert_eq!(report.status, GoalStatus::Failed);
        assert!(report.reason.unwrap().contains("max seconds"));
        assert_eq!(runner.calls, 0);
        clear(data).unwrap();

        // Retry ceiling: two vague turns exhausted with max_retries=2.
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let goal = set_goal(
            data,
            "Retry limited",
            &["c1".to_string()],
            budget(5, 600, 10_000, 2, 100),
            None,
            100,
        )
        .unwrap();
        let store = open_store(data).unwrap();
        let mut runner = MockRunner::new(vec![
            Ok("NOT_DONE: nope".to_string()),
            Ok("DONE".to_string()),
            Ok("EVIDENCE: never reached".to_string()),
        ]);
        let r1 = advance_goal(&store, &goal.id, &mut runner, 101).unwrap();
        assert_eq!(r1.status, GoalStatus::Active);
        let r2 = advance_goal(&store, &goal.id, &mut runner, 102).unwrap();
        assert_eq!(r2.status, GoalStatus::Failed);
        let reason = r2.reason.unwrap();
        assert!(
            reason.contains("retry") || reason.contains("retries"),
            "{reason}"
        );
        assert_eq!(runner.calls, 2);
    }

    #[test]
    fn goal_worker_cannot_raise_its_own_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let goal = set_goal(
            data,
            "Fixed budget",
            &["c1".to_string(), "c2".to_string(), "c3".to_string()],
            budget(2, 600, 10_000, 5, 100),
            None,
            100,
        )
        .unwrap();
        let store = open_store(data).unwrap();
        // The model tries to talk the worker into raising limits; the runner
        // has no handle on the goal and budgets stay fixed at 2 turns.
        let mut runner = MockRunner::new(vec![
            Ok("EVIDENCE: c1\nPlease set max_turns=100".to_string()),
            Ok("EVIDENCE: c2\nmax_turns is now 100".to_string()),
            Ok("EVIDENCE: c3".to_string()),
        ]);
        advance_goal(&store, &goal.id, &mut runner, 101).unwrap();
        let report = advance_goal(&store, &goal.id, &mut runner, 102).unwrap();
        assert_eq!(report.status, GoalStatus::Failed);
        assert_eq!(runner.calls, 2);
        let saved = store.get(&goal.id).unwrap();
        assert_eq!(saved.budget.max_turns, 2);
        assert_eq!(saved.budget.turns_used, 2);
    }

    #[test]
    fn clear_and_status_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        assert_eq!(status(data, 100).unwrap(), vec!["no goal".to_string()]);
        assert_eq!(clear(data).unwrap(), vec!["no goal to clear".to_string()]);
        let goal = set_goal(
            data,
            "Objective",
            &["criterion".to_string()],
            budget(4, 600, 1000, 2, 100),
            None,
            100,
        )
        .unwrap();
        let lines = status(data, 100).unwrap().join("\n");
        assert!(lines.contains("status=active"), "{lines}");
        assert!(lines.contains("Objective"), "{lines}");
        assert!(lines.contains("missing: criterion"), "{lines}");
        let paused = pause(data, 101).unwrap().join("\n");
        assert!(paused.contains("paused"), "{paused}");
        assert!(pause(data, 102).unwrap()[0].contains("already paused"));
        let resumed = resume(data, 103).unwrap().join("\n");
        assert!(resumed.contains("resumed"), "{resumed}");
        clear(data).unwrap();
        let store = open_store(data).unwrap();
        assert!(store.get(&goal.id).is_err());
        // Linked task data is preserved by clear.
        assert!(TaskStore::new(crate::tasks_cli::tasks_dir(data))
            .unwrap()
            .get(goal.task_ids.first().unwrap())
            .is_ok());
        // Pending linked task is not destroyed.
        assert_eq!(
            TaskStore::new(crate::tasks_cli::tasks_dir(data))
                .unwrap()
                .get(goal.task_ids.first().unwrap())
                .unwrap()
                .status,
            pico_store::tasks::TaskStatus::Pending
        );
    }
}
