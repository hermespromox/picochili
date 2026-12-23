//! Bounded durable goal records for the autonomy loop (PC-15).
//!
//! Goals live in one compact JSON file each under `<data_dir>/goals`, written
//! atomically with 0600 permissions. The minimal profile allows one active
//! goal at a time. Every criterion needs non-empty concrete evidence before
//! the goal can reach `completed`; budgets cap turns, elapsed time, tokens
//! and retries, and the worker can never raise its own limits.

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700, read_file_capped};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum stored goals.
pub const MAX_GOALS: usize = 32;
/// Minimal profile: only one goal may be Active at a time.
pub const MAX_ACTIVE_GOALS: usize = 1;
/// Maximum objective length.
pub const MAX_OBJECTIVE_BYTES: usize = 256;
/// Maximum number of completion criteria.
pub const MAX_GOAL_CRITERIA: usize = 16;
/// Maximum byte length of one criterion label.
pub const MAX_CRITERION_BYTES: usize = 256;
/// Maximum byte length of one evidence string.
pub const MAX_EVIDENCE_BYTES: usize = 1024;
/// Maximum retained goal checkpoints (oldest are compacted away).
pub const MAX_GOAL_CHECKPOINTS: usize = 32;
/// Maximum task references attached to a goal.
pub const MAX_GOAL_TASKS: usize = 16;
/// Maximum serialized goal file accepted on load (64 KiB).
pub const MAX_GOAL_FILE_BYTES: usize = 64 * 1024;
/// Default explicit goal turn ceiling.
pub const DEFAULT_GOAL_MAX_TURNS: u32 = 8;
/// Default explicit goal wall-clock budget in seconds.
pub const DEFAULT_GOAL_MAX_SECONDS: u64 = 3600;
/// Default explicit goal token budget.
pub const DEFAULT_GOAL_MAX_TOKENS: u64 = 32 * 1024;
/// Default explicit goal retry ceiling.
pub const DEFAULT_GOAL_MAX_RETRIES: u32 = 3;

/// Lifecycle state of a goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GoalStatus {
    Active,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

/// One acceptance criterion with its required concrete evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCriterion {
    pub label: String,
    #[serde(default)]
    pub satisfied: bool,
    #[serde(default)]
    pub evidence: Option<String>,
    #[serde(default)]
    pub verified_at: Option<u64>,
}

/// Explicit hard budget for one goal. Usage counters are persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalBudget {
    pub max_turns: u32,
    pub max_seconds: u64,
    pub max_tokens: u64,
    pub max_retries: u32,
    #[serde(default)]
    pub turns_used: u32,
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default)]
    pub retries_used: u32,
    pub started_at: u64,
}

impl GoalBudget {
    /// Explicit limits with zero usage, starting at `now`.
    pub fn new(
        max_turns: u32,
        max_seconds: u64,
        max_tokens: u64,
        max_retries: u32,
        now: u64,
    ) -> Self {
        Self {
            max_turns,
            max_seconds,
            max_tokens,
            max_retries,
            turns_used: 0,
            tokens_used: 0,
            retries_used: 0,
            started_at: now,
        }
    }
}

impl Default for GoalBudget {
    fn default() -> Self {
        Self::new(
            DEFAULT_GOAL_MAX_TURNS,
            DEFAULT_GOAL_MAX_SECONDS,
            DEFAULT_GOAL_MAX_TOKENS,
            DEFAULT_GOAL_MAX_RETRIES,
            0,
        )
    }
}

/// One compact progress checkpoint for a goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCheckpoint {
    pub turn: u32,
    pub note: String,
    #[serde(default)]
    pub task_id: Option<String>,
    pub at: u64,
}

/// A durable goal record with objective, criteria, task refs and budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub id: String,
    pub objective: String,
    pub criteria: Vec<GoalCriterion>,
    pub status: GoalStatus,
    #[serde(default)]
    pub task_ids: Vec<String>,
    pub budget: GoalBudget,
    #[serde(default)]
    pub checkpoints: Vec<GoalCheckpoint>,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub paused_reason: Option<String>,
    #[serde(default)]
    pub failure_reason: Option<String>,
    #[serde(default)]
    pub completed_at: Option<u64>,
    #[serde(default)]
    pub notify_chat_id: Option<i64>,
    /// Whether the terminal goal notification was already enqueued.
    #[serde(default)]
    pub notified: bool,
}

impl Goal {
    /// Create an Active goal with explicit criteria and budget.
    pub fn new(
        id: impl Into<String>,
        objective: impl Into<String>,
        criteria: Vec<String>,
        budget: GoalBudget,
        now: u64,
    ) -> Self {
        Self {
            id: id.into(),
            objective: objective.into(),
            criteria: criteria
                .into_iter()
                .map(|label| GoalCriterion {
                    label: label.trim().to_string(),
                    satisfied: false,
                    evidence: None,
                    verified_at: None,
                })
                .collect(),
            status: GoalStatus::Active,
            task_ids: Vec::new(),
            budget,
            checkpoints: Vec::new(),
            created_at: now,
            updated_at: now,
            paused_reason: None,
            failure_reason: None,
            completed_at: None,
            notify_chat_id: None,
            notified: false,
        }
    }

    /// True only when every mandatory criterion has concrete evidence.
    pub fn is_complete(&self) -> bool {
        !self.criteria.is_empty()
            && self
                .criteria
                .iter()
                .all(|c| c.satisfied && c.evidence.as_deref().is_some_and(|e| !e.trim().is_empty()))
    }

    /// Labels of criteria that still lack concrete evidence.
    pub fn missing_criteria(&self) -> Vec<String> {
        self.criteria
            .iter()
            .filter(|c| !c.satisfied || c.evidence.as_deref().unwrap_or("").trim().is_empty())
            .map(|c| c.label.clone())
            .collect()
    }

    /// Index of the first criterion that still needs evidence.
    pub fn next_criterion(&self) -> Option<usize> {
        self.criteria
            .iter()
            .position(|c| !c.satisfied || c.evidence.as_deref().unwrap_or("").trim().is_empty())
    }

    /// Attach a bounded durable evidence string to criterion `idx`. Empty
    /// evidence is refused so vague model output cannot satisfy a criterion.
    pub fn record_evidence(
        &mut self,
        idx: usize,
        evidence: &str,
        now: u64,
    ) -> Result<(), StoreError> {
        let evidence = evidence.trim();
        if evidence.is_empty() {
            return Err(StoreError::invalid("criterion evidence must not be empty"));
        }
        if evidence.len() > MAX_EVIDENCE_BYTES {
            return Err(StoreError::invalid(format!(
                "criterion evidence exceeds {MAX_EVIDENCE_BYTES} bytes"
            )));
        }
        let Some(criterion) = self.criteria.get_mut(idx) else {
            return Err(StoreError::invalid(format!(
                "criterion index {idx} out of range for goal {:?}",
                self.id
            )));
        };
        criterion.satisfied = true;
        criterion.evidence = Some(evidence.to_string());
        criterion.verified_at = Some(now);
        self.updated_at = self.updated_at.max(now);
        Ok(())
    }

    /// Attach a task reference (bounded and deduplicated).
    pub fn attach_task(&mut self, task_id: &str) -> Result<(), StoreError> {
        if task_id.len() > 64 || task_id.trim().is_empty() {
            return Err(StoreError::invalid("invalid goal task reference"));
        }
        if self.task_ids.iter().any(|t| t == task_id) {
            return Ok(());
        }
        if self.task_ids.len() >= MAX_GOAL_TASKS {
            return Err(StoreError::invalid(format!(
                "goal has too many task references (max {MAX_GOAL_TASKS})"
            )));
        }
        self.task_ids.push(task_id.to_string());
        Ok(())
    }

    /// Append a compact progress checkpoint, keeping the newest bounded set.
    pub fn add_checkpoint(
        &mut self,
        turn: u32,
        note: &str,
        task_id: Option<&str>,
        now: u64,
    ) -> Result<(), StoreError> {
        let note = bound_text(note.trim(), 256);
        if note.is_empty() {
            return Err(StoreError::invalid("goal checkpoint note is empty"));
        }
        if self.checkpoints.len() >= MAX_GOAL_CHECKPOINTS {
            self.checkpoints.remove(0);
        }
        self.checkpoints.push(GoalCheckpoint {
            turn,
            note,
            task_id: task_id.map(str::to_string),
            at: now,
        });
        self.updated_at = self.updated_at.max(now);
        Ok(())
    }

    /// Check explicit budget ceilings; returns the exhausted dimension.
    pub fn budget_exhausted(&self, now: u64) -> Option<&'static str> {
        if self.budget.turns_used >= self.budget.max_turns {
            return Some("max turns");
        }
        if now.saturating_sub(self.budget.started_at) >= self.budget.max_seconds {
            return Some("max seconds");
        }
        if self.budget.tokens_used >= self.budget.max_tokens {
            return Some("max tokens");
        }
        if self.budget.retries_used >= self.budget.max_retries {
            return Some("max retries");
        }
        None
    }

    /// Charge one turn and estimated tokens against the persisted budget.
    pub fn charge_turn(&mut self, tokens: u64) {
        self.budget.turns_used = self.budget.turns_used.saturating_add(1);
        self.budget.tokens_used = self.budget.tokens_used.saturating_add(tokens);
    }

    /// Charge one failed attempt/retry against the budget.
    pub fn charge_retry(&mut self) {
        self.budget.retries_used = self.budget.retries_used.saturating_add(1);
    }

    /// Mark the goal failed with a bounded readable reason.
    pub fn fail(&mut self, reason: &str, now: u64) {
        self.status = GoalStatus::Failed;
        self.failure_reason = Some(bound_text(reason, 256));
        self.updated_at = self.updated_at.max(now);
    }

    /// Mark completed only when every criterion has evidence.
    pub fn complete_if_evidenced(&mut self, now: u64) -> bool {
        if !self.is_complete() {
            return false;
        }
        self.status = GoalStatus::Completed;
        self.completed_at = Some(now);
        self.failure_reason = None;
        self.updated_at = self.updated_at.max(now);
        true
    }
}

fn bound_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Persistent store of goals rooted at a directory.
#[derive(Debug, Clone)]
pub struct GoalStore {
    root: PathBuf,
}

impl GoalStore {
    /// Open or create the goal directory (0700).
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = dir.into();
        ensure_dir_700(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn goal_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    /// Same id rules as the task store: `[A-Za-z0-9._-]{1,64}`, not `.`/`..`.
    pub fn validate_id(id: &str) -> Result<(), StoreError> {
        if id.is_empty() || id.len() > 64 || id == "." || id == ".." {
            return Err(StoreError::invalid(format!("invalid goal id: {id:?}")));
        }
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(StoreError::invalid(format!("invalid goal id: {id:?}")));
        }
        Ok(())
    }

    /// Validate every field cap and budget invariant.
    pub fn validate_goal(goal: &Goal) -> Result<(), StoreError> {
        Self::validate_id(&goal.id)?;
        if goal.objective.trim().is_empty() || goal.objective.len() > MAX_OBJECTIVE_BYTES {
            return Err(StoreError::invalid(format!(
                "goal objective must be 1..={MAX_OBJECTIVE_BYTES} bytes"
            )));
        }
        if goal.criteria.is_empty() || goal.criteria.len() > MAX_GOAL_CRITERIA {
            return Err(StoreError::invalid(format!(
                "goal needs 1..={MAX_GOAL_CRITERIA} criteria"
            )));
        }
        for criterion in &goal.criteria {
            if criterion.label.trim().is_empty() || criterion.label.len() > MAX_CRITERION_BYTES {
                return Err(StoreError::invalid(
                    "goal criterion label must not be empty",
                ));
            }
            if let Some(evidence) = &criterion.evidence {
                if evidence.len() > MAX_EVIDENCE_BYTES {
                    return Err(StoreError::invalid(format!(
                        "goal criterion evidence exceeds {MAX_EVIDENCE_BYTES} bytes"
                    )));
                }
            }
            if criterion.satisfied
                && criterion
                    .evidence
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .is_empty()
            {
                return Err(StoreError::invalid(
                    "satisfied goal criterion requires concrete evidence",
                ));
            }
        }
        if goal.budget.max_turns == 0
            || goal.budget.max_seconds == 0
            || goal.budget.max_tokens == 0
            || goal.budget.max_retries == 0
        {
            return Err(StoreError::invalid("goal budget limits must be positive"));
        }
        if goal.checkpoints.len() > MAX_GOAL_CHECKPOINTS {
            return Err(StoreError::invalid(format!(
                "goal has too many checkpoints (max {MAX_GOAL_CHECKPOINTS})"
            )));
        }
        if goal.task_ids.len() > MAX_GOAL_TASKS {
            return Err(StoreError::invalid(format!(
                "goal has too many task references (max {MAX_GOAL_TASKS})"
            )));
        }
        if goal.updated_at < goal.created_at {
            return Err(StoreError::invalid("goal timestamps are decreasing"));
        }
        Ok(())
    }

    fn read_goal_file(&self, id: &str) -> Result<Goal, StoreError> {
        let path = self.goal_path(id);
        let meta = fs::metadata(&path)?;
        if meta.len() > MAX_GOAL_FILE_BYTES as u64 {
            return Err(StoreError::invalid(format!(
                "goal file exceeds {MAX_GOAL_FILE_BYTES} bytes"
            )));
        }
        let bytes = read_file_capped(&path, MAX_GOAL_FILE_BYTES + 1)?;
        if bytes.len() > MAX_GOAL_FILE_BYTES {
            return Err(StoreError::invalid("goal file exceeds size cap"));
        }
        let goal: Goal = serde_json::from_slice(&bytes)
            .map_err(|e| StoreError::corruption(format!("goal {id:?} is not valid JSON: {e}")))?;
        Self::validate_goal(&goal)
            .map_err(|e| StoreError::corruption(format!("goal {id:?} failed validation: {e}")))?;
        if goal.id != id {
            return Err(StoreError::corruption(format!(
                "goal file {id:?} contains mismatched id {:?}",
                goal.id
            )));
        }
        Ok(goal)
    }

    fn stored_goal_count(&self) -> usize {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|entry| {
                let path = entry.path();
                path.extension().and_then(|e| e.to_str()) == Some("json")
                    && path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|stem| Self::validate_id(stem).is_ok())
            })
            .count()
    }

    /// Persist a goal atomically (0600). Enforces the one-active-goal limit.
    pub fn put(&self, goal: &Goal) -> Result<(), StoreError> {
        Self::validate_goal(goal)?;
        let path = self.goal_path(&goal.id);
        if !path.exists() && self.stored_goal_count() >= MAX_GOALS {
            return Err(StoreError::invalid(format!(
                "goal store is full: max {MAX_GOALS} goals"
            )));
        }
        if goal.status == GoalStatus::Active {
            let active = self
                .list_report()
                .goals
                .into_iter()
                .filter(|g| g.status == GoalStatus::Active && g.id != goal.id)
                .count();
            if active >= MAX_ACTIVE_GOALS {
                return Err(StoreError::invalid(format!(
                    "only {MAX_ACTIVE_GOALS} active goal is allowed in the minimal profile"
                )));
            }
        }
        let bytes = serde_json::to_vec(goal)?;
        if bytes.len() > MAX_GOAL_FILE_BYTES {
            return Err(StoreError::invalid(format!(
                "goal serializes to {} bytes, exceeding {MAX_GOAL_FILE_BYTES}",
                bytes.len()
            )));
        }
        ensure_dir_700(&self.root)?;
        atomic_write(&path, &bytes)
    }

    pub fn get(&self, id: &str) -> Result<Goal, StoreError> {
        Self::validate_id(id)?;
        self.read_goal_file(id)
    }

    /// Valid goals sorted by `updated_at` descending, with corrupt files
    /// skipped and isolated.
    pub fn list_report(&self) -> GoalList {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(_) => return GoalList::default(),
        };
        let mut ids: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if Self::validate_id(stem).is_ok() {
                    ids.push(stem.to_owned());
                }
            }
        }
        ids.sort();
        let mut report = GoalList::default();
        for id in ids {
            match self.read_goal_file(&id) {
                Ok(goal) => report.goals.push(goal),
                Err(err) => {
                    if matches!(&err, StoreError::Io(e) if e.kind() == std::io::ErrorKind::NotFound)
                    {
                        continue;
                    }
                    report.skipped.push(format!("{id}.json"));
                }
            }
        }
        report.goals.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        report.goals.truncate(MAX_GOALS);
        report
    }

    pub fn list(&self) -> Vec<Goal> {
        self.list_report().goals
    }

    /// The single Active goal, if any.
    pub fn active(&self) -> Option<Goal> {
        self.list()
            .into_iter()
            .find(|goal| goal.status == GoalStatus::Active)
    }

    /// The current goal: Active first, then the newest Paused goal.
    pub fn current(&self) -> Option<Goal> {
        let goals = self.list();
        goals
            .iter()
            .find(|g| g.status == GoalStatus::Active)
            .cloned()
            .or_else(|| goals.into_iter().find(|g| g.status == GoalStatus::Paused))
    }

    pub fn update<F>(&self, id: &str, f: F) -> Result<Goal, StoreError>
    where
        F: FnOnce(&mut Goal),
    {
        let mut goal = self.get(id)?;
        f(&mut goal);
        if goal.id != id {
            return Err(StoreError::invalid("goal update cannot change id"));
        }
        self.put(&goal)?;
        Ok(goal)
    }

    pub fn remove(&self, id: &str) -> Result<(), StoreError> {
        Self::validate_id(id)?;
        match fs::remove_file(self.goal_path(id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Remove the current goal (Active or newest Paused). Returns its id.
    pub fn clear_current(&self) -> Result<Option<String>, StoreError> {
        let Some(goal) = self.current() else {
            return Ok(None);
        };
        self.remove(&goal.id)?;
        Ok(Some(goal.id))
    }
}

/// Corrupt goal files skipped while listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoalList {
    pub goals: Vec<Goal>,
    pub skipped: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, GoalStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = GoalStore::new(dir.path().join("goals")).unwrap();
        (dir, store)
    }

    fn goal(id: &str, criteria: &[&str]) -> Goal {
        Goal::new(
            id,
            "Ship the feature",
            criteria.iter().map(|s| s.to_string()).collect(),
            GoalBudget::new(4, 600, 1000, 2, 100),
            100,
        )
    }

    #[test]
    fn completion_requires_evidence_for_every_criterion() {
        let mut g = goal("g1", &["tests pass", "docs updated"]);
        assert!(!g.is_complete());
        assert_eq!(g.missing_criteria().len(), 2);
        g.record_evidence(0, "cargo test: 42 passed", 101).unwrap();
        // Missing the second mandatory criterion -> still not complete.
        assert!(!g.is_complete());
        assert_eq!(g.missing_criteria(), vec!["docs updated".to_string()]);
        assert!(!g.complete_if_evidenced(102));
        assert_eq!(g.status, GoalStatus::Active);
        // Empty evidence is rejected.
        assert!(g.record_evidence(1, "   ", 103).is_err());
        g.record_evidence(1, "docs/STATUS.md updated", 104).unwrap();
        assert!(g.is_complete());
        assert!(g.complete_if_evidenced(105));
        assert_eq!(g.status, GoalStatus::Completed);
        assert_eq!(g.completed_at, Some(105));
    }

    #[test]
    fn one_active_goal_limit_and_persistence_round_trip() {
        let (_dir, store) = store();
        let g1 = goal("g1", &["a"]);
        store.put(&g1).unwrap();
        let g2 = goal("g2", &["b"]);
        assert!(store.put(&g2).is_err());
        // Paused goals do not consume the active slot.
        let mut paused = g1.clone();
        paused.status = GoalStatus::Paused;
        store.put(&paused).unwrap();
        store.put(&g2).unwrap();
        assert_eq!(store.active().unwrap().id, "g2");
        assert_eq!(store.current().unwrap().id, "g2");
        assert_eq!(store.get("g1").unwrap().criteria[0].label, "a");
        assert!(store.list_report().skipped.is_empty());
    }

    #[test]
    fn budget_exhaustion_checks_every_dimension() {
        let mut g = goal("g", &["a", "b"]);
        g.charge_turn(100);
        assert_eq!(g.budget_exhausted(100), None);
        g.charge_turn(100);
        assert_eq!(g.budget_exhausted(100), None);
        g.charge_turn(100);
        assert_eq!(g.budget_exhausted(100), None);
        g.charge_turn(100);
        assert_eq!(g.budget_exhausted(100), Some("max turns"));
        let mut g = goal("g", &["a"]);
        assert_eq!(g.budget_exhausted(100 + 600), Some("max seconds"));
        let mut g = goal("g", &["a"]);
        g.charge_turn(1000);
        assert_eq!(g.budget_exhausted(100), Some("max tokens"));
        let mut g = goal("g", &["a"]);
        g.charge_retry();
        g.charge_retry();
        assert_eq!(g.budget_exhausted(100), Some("max retries"));
        assert!(GoalStore::validate_goal(&Goal::new(
            "bad",
            "x",
            vec!["a".to_string()],
            GoalBudget::new(0, 1, 1, 1, 1),
            1
        ))
        .is_err());
    }

    #[test]
    fn checkpoints_and_tasks_are_bounded() {
        let mut g = goal("g", &["a"]);
        for i in 0..(MAX_GOAL_CHECKPOINTS + 10) {
            g.add_checkpoint(
                i as u32,
                &format!("step {i}"),
                Some("task-1"),
                100 + i as u64,
            )
            .unwrap();
        }
        assert_eq!(g.checkpoints.len(), MAX_GOAL_CHECKPOINTS);
        assert!(g.checkpoints.last().unwrap().note.contains("step 41"));
        for i in 0..MAX_GOAL_TASKS {
            g.attach_task(&format!("t{i}")).unwrap();
        }
        assert!(g.attach_task("one-too-many").is_err());
        // Duplicate attach is idempotent even at cap.
        g.attach_task("t0").unwrap();
    }

    #[test]
    fn corrupt_goal_files_are_isolated() {
        let (_dir, store) = store();
        store.put(&goal("good", &["a"])).unwrap();
        fs::write(store.goal_path("corrupt"), b"{nope").unwrap();
        let report = store.list_report();
        assert_eq!(report.goals.len(), 1);
        assert_eq!(report.goals[0].id, "good");
        assert_eq!(report.skipped, vec!["corrupt.json".to_string()]);
    }
}
