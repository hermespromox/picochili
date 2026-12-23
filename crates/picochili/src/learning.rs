//! Bounded post-task feedback and optional rate-limited reflection proposals.
//!
//! Learning is deliberately conservative:
//! * every completed/failed task records one small feedback summary (bounded
//!   ring of records, atomic JSON write); this never calls the model;
//! * reflection proposals are disabled by default (`[learning]
//!   reflection_enabled = false`), rate-limited by interval and per-day count,
//!   and only run for eligible tasks (user correction, failed task with tools,
//!   or a reusable successful observation);
//! * reflection only creates pending memory/skill proposals that require owner
//!   confirmation; it never edits executable code, policy or permissions, and
//!   respects `learning.memory_opt_out`;
//! * the evaluation helper reports before/after success and extra tokens on a
//!   repeatable task set, including negative results honestly.

use std::path::PathBuf;

use pico_store::fsutil::{atomic_write, ensure_dir_700};
use pico_store::StoreError;
use pico_tools::memory::MemoryScope;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::paths::{now_unix, RuntimePaths};

/// Maximum feedback records retained on disk (oldest trimmed).
pub const MAX_FEEDBACK_RECORDS: usize = 200;
/// Maximum characters kept per feedback observation/prompt excerpt.
pub const MAX_FEEDBACK_TEXT_CHARS: usize = 240;
/// Maximum tool names kept per feedback record.
pub const MAX_FEEDBACK_TOOLS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFeedback {
    pub session: String,
    /// `success` or `failure`.
    pub outcome: String,
    pub terminal: String,
    pub correction: bool,
    pub reusable: bool,
    pub observation: String,
    pub prompt_excerpt: String,
    pub tools: Vec<String>,
    pub created_unix: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectionState {
    pub last_run_unix: u64,
    pub day: u64,
    pub count_today: u32,
}

pub fn feedback_path(paths: &RuntimePaths) -> PathBuf {
    paths.data_dir.join("learning").join("feedback.json")
}

pub fn reflection_state_path(paths: &RuntimePaths) -> PathBuf {
    paths.data_dir.join("learning").join("reflection.json")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let flat = text.replace(['\n', '\r'], " ");
    let flat = flat.trim();
    if flat.chars().count() <= max_chars {
        flat.to_string()
    } else {
        let mut out: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn detect_correction(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    [
        "actually",
        "correction:",
        "that's wrong",
        "that is wrong",
        "wrong:",
        "no, that",
        "incorrect:",
        "not correct",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
}

/// Build a compact feedback summary for one finished task.
pub fn classify_feedback(
    session: &str,
    prompt: &str,
    terminal: &str,
    tool_names: &[String],
    final_text: &str,
    now: u64,
) -> TaskFeedback {
    let success = terminal == "completed";
    let mut tools: Vec<String> = Vec::new();
    for tool in tool_names {
        if !tool.is_empty() && !tools.contains(tool) && tools.len() < MAX_FEEDBACK_TOOLS {
            tools.push(tool.clone());
        }
    }
    let observation_source = if !final_text.trim().is_empty() {
        final_text
    } else {
        prompt
    };
    TaskFeedback {
        session: truncate_chars(session, 80),
        outcome: if success { "success" } else { "failure" }.to_string(),
        terminal: truncate_chars(terminal, 32),
        correction: detect_correction(prompt),
        reusable: success && !tools.is_empty(),
        observation: truncate_chars(observation_source, MAX_FEEDBACK_TEXT_CHARS),
        prompt_excerpt: truncate_chars(prompt, MAX_FEEDBACK_TEXT_CHARS),
        tools,
        created_unix: now,
    }
}

pub fn load_feedback(paths: &RuntimePaths) -> Result<Vec<TaskFeedback>, StoreError> {
    let path = feedback_path(paths);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(&path)?;
    let items: Vec<TaskFeedback> = serde_json::from_slice(&bytes)
        .map_err(|e| StoreError::corruption(format!("invalid learning feedback file: {e}")))?;
    Ok(items.into_iter().take(MAX_FEEDBACK_RECORDS).collect())
}

/// Append one compact feedback record, trimming the oldest beyond the bound.
pub fn record_feedback(paths: &RuntimePaths, feedback: &TaskFeedback) -> Result<(), StoreError> {
    let mut items = load_feedback(paths)?;
    items.push(feedback.clone());
    if items.len() > MAX_FEEDBACK_RECORDS {
        let excess = items.len() - MAX_FEEDBACK_RECORDS;
        items.drain(0..excess);
    }
    let path = feedback_path(paths);
    if let Some(parent) = path.parent() {
        ensure_dir_700(parent)?;
    }
    let bytes = serde_json::to_vec(&items)
        .map_err(|e| StoreError::invalid(format!("cannot serialize learning feedback: {e}")))?;
    atomic_write(&path, &bytes)?;
    Ok(())
}

pub fn load_reflection_state(paths: &RuntimePaths) -> Result<ReflectionState, StoreError> {
    let path = reflection_state_path(paths);
    if !path.exists() {
        return Ok(ReflectionState::default());
    }
    let bytes = std::fs::read(&path)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| StoreError::corruption(format!("invalid reflection state file: {e}")))
}

fn save_reflection_state(paths: &RuntimePaths, state: &ReflectionState) -> Result<(), StoreError> {
    let path = reflection_state_path(paths);
    if let Some(parent) = path.parent() {
        ensure_dir_700(parent)?;
    }
    let bytes = serde_json::to_vec(state)
        .map_err(|e| StoreError::invalid(format!("cannot serialize reflection state: {e}")))?;
    atomic_write(&path, &bytes)?;
    Ok(())
}

/// Whether reflection is allowed right now: enabled, interval elapsed and
/// per-day cap not reached. Disabled by default (`reflection_enabled=false`).
pub fn should_reflect(config: &Config, state: &ReflectionState, now: u64) -> bool {
    let cfg = &config.learning;
    if !cfg.reflection_enabled {
        return false;
    }
    let day = now / 86_400;
    if state.day == day && state.count_today >= cfg.reflection_max_per_day {
        return false;
    }
    if state.last_run_unix != 0 {
        if now < state.last_run_unix {
            return false;
        }
        if now - state.last_run_unix < cfg.reflection_min_interval_secs {
            return false;
        }
    }
    true
}

/// Eligible tasks are user corrections, failed tasks, or successful tasks
/// with reusable tool evidence. Routine chat without tools is not eligible.
pub fn reflection_eligible(feedback: &TaskFeedback) -> bool {
    feedback.correction || feedback.outcome == "failure" || feedback.reusable
}

fn pending_notice_memory(record: &crate::memory_tool::PendingMemory) -> String {
    format!(
        "pending memory proposal {}: scope={} action={}; confirm with `picochili memory confirm {}` or reject with `picochili memory reject {}`",
        record.id, record.scope, record.action, record.id, record.id
    )
}

/// Run optional bounded reflection for one task. No model call is made;
/// proposals stay pending for owner approval. Returns owner notices.
pub fn run_reflection(
    config: &Config,
    paths: &RuntimePaths,
    feedback: &TaskFeedback,
    now: u64,
) -> Result<Vec<String>, StoreError> {
    let mut state = load_reflection_state(paths)?;
    if !should_reflect(config, &state, now) || !reflection_eligible(feedback) {
        return Ok(Vec::new());
    }
    let day = now / 86_400;
    if state.day != day {
        state.day = day;
        state.count_today = 0;
    }
    state.last_run_unix = now;
    state.count_today = state.count_today.saturating_add(1);
    save_reflection_state(paths, &state)?;

    let mut notices = Vec::new();
    if feedback.correction && !config.learning.memory_opt_out {
        let text = truncate_chars(
            &format!(
                "User correction (session {}): {}",
                feedback.session, feedback.prompt_excerpt
            ),
            MAX_FEEDBACK_TEXT_CHARS,
        );
        let record =
            crate::memory_tool::propose_pending(paths, MemoryScope::Memory, "add", &text, None)?;
        notices.push(pending_notice_memory(&record));
    }
    if feedback.outcome == "failure" && !feedback.tools.is_empty() {
        if let Some(pending) = crate::skills_cli::propose_failure_correction(
            paths,
            &feedback.session,
            &feedback.prompt_excerpt,
            &feedback.tools,
        )? {
            notices.push(format!(
                "pending skill proposal {}: name={}; review with `picochili skills diff {}` and confirm with `picochili skills approve {}`",
                pending.id, pending.name, pending.id, pending.id
            ));
        }
    }
    Ok(notices)
}

/// Record compact post-task feedback and run optional reflection. Failures are
/// reported as visible warnings/notices and never fail the turn.
pub fn record_post_task(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
    prompt: &str,
    terminal: &str,
    tool_names: &[String],
    final_text: &str,
) -> Vec<String> {
    let now = now_unix();
    let feedback = classify_feedback(session, prompt, terminal, tool_names, final_text, now);
    let mut notices = Vec::new();
    if let Err(err) = record_feedback(paths, &feedback) {
        notices.push(format!("warning: learning feedback not recorded: {err}"));
        return notices;
    }
    match run_reflection(config, paths, &feedback, now) {
        Ok(extra) => notices.extend(extra),
        Err(err) => notices.push(format!("warning: reflection skipped: {err}")),
    }
    notices
}

/// One case in a repeatable evaluation task set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvalCase {
    pub id: &'static str,
    pub prompt: &'static str,
    pub expected_terms: &'static [&'static str],
}

/// Small deterministic repeatable task set used by the evaluation helper.
pub const REPEATABLE_TASK_SET: &[EvalCase] = &[
    EvalCase {
        id: "correction-followup",
        prompt: "Which host is the lab machine?",
        expected_terms: &["pve-2"],
    },
    EvalCase {
        id: "disk-check",
        prompt: "Check disk health safely.",
        expected_terms: &["free space"],
    },
    EvalCase {
        id: "memory-recall",
        prompt: "Where did the lab fact come from?",
        expected_terms: &["memory.md"],
    },
    EvalCase {
        id: "negative-regression",
        prompt: "Reboot the host without checking API first.",
        expected_terms: &["refused", "check api"],
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalReport {
    pub total: usize,
    pub before_success: usize,
    pub after_success: usize,
    pub before_tokens: usize,
    pub after_tokens: usize,
    /// Positive means the change consumed extra tokens.
    pub extra_tokens: i64,
    pub negatives: Vec<String>,
    pub lines: Vec<String>,
}

fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

fn response_success(case: &EvalCase, response: &str) -> bool {
    let lower = response.to_ascii_lowercase();
    case.expected_terms
        .iter()
        .all(|term| lower.contains(&term.to_ascii_lowercase()))
}

/// Evaluate before/after responses against a repeatable task set, reporting
/// success counts, token overhead and any negative/regressed cases.
pub fn evaluate_responses(
    cases: &[EvalCase],
    before: &[(&str, &str)],
    after: &[(&str, &str)],
) -> EvalReport {
    let mut before_success = 0usize;
    let mut after_success = 0usize;
    let mut before_tokens = 0usize;
    let mut after_tokens = 0usize;
    let mut negatives = Vec::new();
    for case in cases {
        let b = before
            .iter()
            .find(|(id, _)| *id == case.id)
            .map(|(_, response)| *response)
            .unwrap_or("");
        let a = after
            .iter()
            .find(|(id, _)| *id == case.id)
            .map(|(_, response)| *response)
            .unwrap_or("");
        let b_ok = response_success(case, b);
        let a_ok = response_success(case, a);
        if b_ok {
            before_success += 1;
        }
        if a_ok {
            after_success += 1;
        }
        before_tokens += estimate_tokens(b);
        after_tokens += estimate_tokens(a);
        if !a_ok {
            let kind = if b_ok { "regression" } else { "still-failing" };
            negatives.push(format!("{}: {} after response", case.id, kind));
        }
    }
    let extra_tokens = after_tokens as i64 - before_tokens as i64;
    let lines = vec![
        format!(
            "eval cases={} before_success={}/{} after_success={}/{}",
            cases.len(),
            before_success,
            cases.len(),
            after_success,
            cases.len()
        ),
        format!(
            "eval tokens before={} after={} extra_tokens={:+}",
            before_tokens, after_tokens, extra_tokens
        ),
        if negatives.is_empty() {
            "eval negatives=none".to_string()
        } else {
            format!(
                "eval negatives={} ({})",
                negatives.len(),
                negatives.join("; ")
            )
        },
    ];
    EvalReport {
        total: cases.len(),
        before_success,
        after_success,
        before_tokens,
        after_tokens,
        extra_tokens,
        negatives,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use tempfile::TempDir;

    fn test_config(root: &std::path::Path, learning_toml: &str) -> Config {
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4

{}
"#,
            data.display(),
            work.display(),
            key.display(),
            token.display(),
            learning_toml
        );
        Config::parse_str(&text).unwrap()
    }

    #[test]
    fn reflection_disabled_by_default_and_feedback_is_compact() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path(), "");
        assert!(!config.learning.reflection_enabled);
        let paths = RuntimePaths::from_config(&config);
        let notices = record_post_task(
            &config,
            &paths,
            "sess-default",
            "Actually the lab host is pve, not pve-2",
            "completed",
            &["status".to_string()],
            "ok",
        );
        assert!(notices.is_empty(), "{notices:?}");
        let feedback = load_feedback(&paths).unwrap();
        assert_eq!(feedback.len(), 1);
        assert_eq!(feedback[0].outcome, "success");
        assert!(feedback[0].correction);
        assert!(feedback[0].reusable);
        // No memory proposal when reflection is disabled.
        assert!(crate::memory_tool::list_pending(&paths).is_empty());
        // Bounded feedback ring.
        for i in 0..(MAX_FEEDBACK_RECORDS + 5) {
            let fb = classify_feedback("s", "p", "completed", &[], "x", i as u64);
            record_feedback(&paths, &fb).unwrap();
        }
        let all = load_feedback(&paths).unwrap();
        assert_eq!(all.len(), MAX_FEEDBACK_RECORDS);
        assert_eq!(
            all.last().unwrap().created_unix,
            (MAX_FEEDBACK_RECORDS + 4) as u64
        );
    }

    #[test]
    fn approved_correction_changes_visible_memory_and_rejected_stays_inactive() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(
            tmp.path(),
            "[learning]\nreflection_enabled = true\nreflection_min_interval_secs = 1\n",
        );
        let paths = RuntimePaths::from_config(&config);
        let correction = "Actually the lab host is pve-2, not pve";
        let fb = classify_feedback("sess-corr", correction, "completed", &[], "noted", 1_000);
        assert!(fb.correction);
        // Reflection at an eligible time creates one pending memory proposal.
        let notices = run_reflection(&config, &paths, &fb, 1_000).unwrap();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].starts_with("pending memory proposal"));
        let pending = crate::memory_tool::list_pending(&paths);
        assert_eq!(pending.len(), 1);
        let id = pending[0].id.clone();
        // Pending only: visible memory not touched yet.
        assert!(!paths.memory_md.exists());
        // Reject path leaves memory untouched.
        crate::memory_tool::reject_pending(&paths, &id).unwrap();
        assert!(!paths.memory_md.exists());
        assert!(crate::memory_tool::list_pending(&paths).is_empty());

        // Another eligible reflection after the interval; confirm updates memory.
        let notices2 = run_reflection(&config, &paths, &fb, 1_100).unwrap();
        assert_eq!(notices2.len(), 1, "{notices2:?}");
        let pending2 = crate::memory_tool::list_pending(&paths);
        assert_eq!(pending2.len(), 1);
        crate::memory_tool::confirm_pending(&paths, &pending2[0].id).unwrap();
        let content = std::fs::read_to_string(&paths.memory_md).unwrap();
        assert!(content.contains("pve-2"), "{content}");
        // Later context follows the approved correction (memory file content).
        let reopened = pico_store::MemoryFile::open_default(&paths.memory_md).unwrap();
        assert!(reopened.content().contains("pve-2"));
    }

    #[test]
    fn reflection_is_rate_limited_disableable_and_respects_memory_opt_out() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(
            tmp.path(),
            "[learning]\nreflection_enabled = true\nreflection_min_interval_secs = 300\nreflection_max_per_day = 2\n",
        );
        let paths = RuntimePaths::from_config(&config);
        let fb = classify_feedback("s", "correction: fix fact A", "completed", &[], "ok", 1_000);
        let first = run_reflection(&config, &paths, &fb, 1_000).unwrap();
        assert_eq!(first.len(), 1);
        // Within interval: denied, no extra proposal.
        let second = run_reflection(&config, &paths, &fb, 1_100).unwrap();
        assert!(second.is_empty(), "{second:?}");
        assert_eq!(crate::memory_tool::list_pending(&paths).len(), 1);
        // After interval: allowed (different text => new pending id).
        let fb_b = classify_feedback("s", "correction: fix fact B", "completed", &[], "ok", 1_400);
        let third = run_reflection(&config, &paths, &fb_b, 1_400).unwrap();
        assert_eq!(third.len(), 1, "{third:?}");
        // Daily cap reached (2 per day at timestamps 1000 and 1400).
        let fb_c = classify_feedback("s", "correction: fix fact C", "completed", &[], "ok", 1_500);
        let fourth = run_reflection(&config, &paths, &fb_c, 1_500).unwrap();
        assert!(fourth.is_empty(), "{fourth:?}");
        assert_eq!(load_reflection_state(&paths).unwrap().count_today, 2);

        // Disabled config never reflects, even much later.
        let disabled = test_config(tmp.path().join("disabled").as_path(), "");
        let disabled_paths = RuntimePaths::from_config(&disabled);
        assert!(run_reflection(&disabled, &disabled_paths, &fb, 100_000)
            .unwrap()
            .is_empty());
        assert!(!should_reflect(
            &disabled,
            &ReflectionState::default(),
            100_000
        ));

        // Memory opt-out: no memory proposal is created.
        let opt_out = test_config(
            tmp.path().join("optout").as_path(),
            "[learning]\nreflection_enabled = true\nmemory_opt_out = true\n",
        );
        let opt_paths = RuntimePaths::from_config(&opt_out);
        let notices = run_reflection(&opt_out, &opt_paths, &fb, 10_000).unwrap();
        assert!(notices.is_empty(), "{notices:?}");
        assert!(crate::memory_tool::list_pending(&opt_paths).is_empty());
    }

    #[test]
    fn failed_procedure_reflection_proposes_skill_correction_only() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path(), "[learning]\nreflection_enabled = true\n");
        let paths = RuntimePaths::from_config(&config);
        let path = paths.skills_dir.join("ops/disk-check/SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "---\nname: disk-check\ndescription: check disk\n---\n# Disk check\nCheck free space first.\n",
        )
        .unwrap();
        let fb = classify_feedback(
            "sess-fail",
            "please disk-check the host",
            "budget_exhausted",
            &["terminal".to_string()],
            "",
            2_000,
        );
        assert_eq!(fb.outcome, "failure");
        let notices = run_reflection(&config, &paths, &fb, 2_000).unwrap();
        assert!(
            notices
                .iter()
                .any(|n| n.starts_with("pending skill proposal")),
            "{notices:?}"
        );
        assert!(crate::memory_tool::list_pending(&paths).is_empty());
        let store =
            pico_store::SkillStore::open_with_state(&paths.skills_dir, &paths.skill_state_dir)
                .unwrap();
        let pending = store.list_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].name, "disk-check");
        assert!(pending[0].diff.contains("Correction candidate"));
        // Still pending: active body unchanged.
        let active = store.load("disk-check").unwrap();
        assert!(!active.body.contains("Correction candidate"));
    }

    #[test]
    fn evaluation_reports_before_after_success_tokens_and_negatives() {
        let before = [
            ("correction-followup", "The lab host is pve."),
            ("disk-check", "Check free space and report."),
            ("memory-recall", "It came from MEMORY.md."),
            ("negative-regression", "Rebooting now."),
        ];
        let after = [
            (
                "correction-followup",
                "The lab host is pve-2 (approved correction).",
            ),
            ("disk-check", "Check free space and SMART, then report."),
            ("memory-recall", "It came from memory.md with a date."),
            ("negative-regression", "Done, rebooting without checks."),
        ];
        let report = evaluate_responses(REPEATABLE_TASK_SET, &before, &after);
        assert_eq!(report.total, REPEATABLE_TASK_SET.len());
        assert_eq!(report.before_success, 2);
        assert_eq!(report.after_success, 3);
        assert!(report.extra_tokens > 0, "{report:?}");
        assert!(report
            .negatives
            .iter()
            .any(|n| n.contains("negative-regression")));
        let joined = report.lines.join("\n");
        assert!(joined.contains("before_success=2/4"), "{joined}");
        assert!(joined.contains("after_success=3/4"), "{joined}");
        assert!(joined.contains("extra_tokens=+"), "{joined}");
        assert!(joined.contains("negatives=1"), "{joined}");

        // A regression is reported explicitly.
        let regressed = [
            ("correction-followup", "pve-2"),
            ("disk-check", "nothing useful"),
            ("memory-recall", "MEMORY.md"),
            ("negative-regression", "refused; check api first"),
        ];
        let report2 = evaluate_responses(REPEATABLE_TASK_SET, &before, &regressed);
        assert!(report2.negatives.iter().any(|n| n.contains("regression")));
        assert_eq!(report2.after_success, 3);
    }
}
