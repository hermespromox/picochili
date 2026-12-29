//! One-shot and shared turn pipeline: context assembly, model call, tools,
//! durable persistence. Used by `run`, the daemon worker and model schedules.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_agent::context::{
    extract_pinned_facts, plan_window, summarize_turns, ApprovedMemory, ContextLimits,
    ContextPlanner, ContextRequest, Message, Role, StableIdentity, ToolCall, ToolSchema, Turn,
};
use pico_agent::{
    run_turn, CancelToken, StreamEvent, ToolExecutor, ToolOutcome, ToolSpec, TurnConfig, TurnInput,
    TurnOutcome,
};
use pico_ext::{HookEvent, HookRegistry, DEFAULT_MAX_OUTPUT_BYTES};
use pico_store::memory::MemoryFile;
use pico_store::{
    CancelFlag, CompleteTurn, RecordKind, SkillStore, Store, SummaryInput, TerminalState,
};
use pico_tools::policy::Policy;
use pico_tools::schema::{ToolName, ToolRegistry};
use pico_tools::Workspace;
use pico_wire::attach::UserContent;
use serde_json::{json, Value};

use crate::adapters::{build_model_client_for, http_client_with_ca, StoreSearch};
use crate::agent_tools::{build_agent_tools, build_agent_tools_with_mcp};
use crate::approvals::WriteGate;
use crate::config::Config;
use crate::exit::ExitCode;
use crate::mcp::McpRuntime;
use crate::paths::{generate_session_id, validate_session_id, RuntimePaths};
use crate::semantic_refresh::SemanticRefresher;

pub const MAX_RECENT_TURNS: usize = 24;
pub const MAX_TOOL_ROUNDS: usize = 8;
/// Bounded history scan used to find older complete turns for a summary.
pub const HISTORY_SCAN_TURNS: usize = 128;
/// Deterministic summary bound kept well below the store's 16 KiB cap.
pub const SUMMARY_MAX_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub struct RunReport {
    pub session: String,
    pub turn: u64,
    pub terminal: String,
    pub final_text: String,
    pub limit_explanation: Option<String>,
    pub summary_used: bool,
    pub omitted_turns: usize,
    pub notices: Vec<String>,
}

#[derive(Debug)]
pub struct RunError {
    pub exit: ExitCode,
    pub kind: &'static str,
    pub message: String,
    pub final_text: Option<String>,
    pub notices: Vec<String>,
}

impl RunError {
    pub fn new(exit: ExitCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit,
            kind,
            message: message.into(),
            final_text: None,
            notices: Vec::new(),
        }
    }

    pub fn with_notices(mut self, notices: Vec<String>) -> Self {
        self.notices = notices;
        self
    }

    pub fn with_final_text(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        if !text.is_empty() {
            self.final_text = Some(text);
        }
        self
    }

    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new(ExitCode::Upstream, "upstream", message)
    }

    pub fn resource(message: impl Into<String>) -> Self {
        Self::new(ExitCode::ResourceLimit, "resource_limit", message)
    }

    pub fn storage(message: impl Into<String>) -> Self {
        Self::new(ExitCode::StorageRecovery, "storage", message)
    }
}

fn identity() -> StableIdentity {
    StableIdentity {
        id: "owner".to_string(),
        instructions: "You are PicoChili, a concise single-user software development agent. \
Help with code, code review, tests, technical documentation, and build or release tooling. \
Use tools to check evidence instead of guessing. Report failures honestly: distinguish \
a failed command or API from an unreachable host, and mark causes unknown unless supported by evidence. \
Decline requests outside software development (office or document work, household tasks, \
general-purpose news or monitoring, IoT control) and briefly explain that this profile covers \
software engineering only. Two modes are planned: direct work (\"Code\") and AIDV missions."
            .to_string(),
    }
}

fn bundle_paths(paths: &RuntimePaths) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.data_dir)?;
    std::fs::create_dir_all(&paths.memory_dir)?;
    Ok(())
}

fn read_optional_memory(path: &Path) -> Result<String, RunError> {
    if !path.exists() {
        return Ok(String::new());
    }
    let file = MemoryFile::open_default(path).map_err(|e| RunError::storage(e.to_string()))?;
    Ok(file.content().to_string())
}

fn skill_is_inactive(path: &Path) -> bool {
    path.parent()
        .map(|parent| parent.join(".inactive").exists())
        .unwrap_or(false)
}

struct SkillContext {
    catalog: Option<String>,
    active: Option<pico_agent::context::ActiveSkill>,
}

fn load_skill_context(store: &SkillStore, prompt: &str) -> SkillContext {
    let prompt_lower = prompt.to_ascii_lowercase();
    let mut catalog = String::new();
    let mut active = None;
    let mut page = 0usize;
    let mut stop = false;
    while page < 20 && !stop {
        let summaries = store.catalog(page, 50);
        if summaries.is_empty() {
            break;
        }
        page += 1;
        for summary in summaries {
            if skill_is_inactive(&summary.path) {
                continue;
            }
            if active.is_none()
                && !summary.name.is_empty()
                && prompt_lower.contains(&summary.name.to_ascii_lowercase())
            {
                if let Ok(body) = store.load(&summary.name) {
                    active = Some(pico_agent::context::ActiveSkill {
                        name: body.name,
                        body: body.body,
                    });
                }
            }
            let line = format!("{}: {}\n", summary.name, summary.description);
            if catalog.len() + line.len() > pico_agent::context::MAX_CATALOG_BYTES {
                stop = true;
                break;
            }
            catalog.push_str(&line);
        }
    }
    SkillContext {
        catalog: if catalog.is_empty() {
            None
        } else {
            Some(catalog)
        },
        active,
    }
}

fn payload_tool_calls(payload: &Value) -> Vec<ToolCall> {
    let Some(items) = payload.get("tool_calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?;
            let name = item
                .get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)?;
            let arguments = match item
                .get("function")
                .and_then(|f| f.get("arguments"))
                .or_else(|| item.get("arguments"))
            {
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            Some(ToolCall::new(id, name, arguments))
        })
        .collect()
}

fn history_messages(turn: &CompleteTurn) -> Vec<Message> {
    let mut messages = Vec::new();
    for event in &turn.events {
        let payload = &event.payload;
        let Some(role) = payload.get("role").and_then(Value::as_str) else {
            continue;
        };
        let content = payload
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match role {
            "user" => messages.push(Message::text(Role::User, content)),
            "assistant" => {
                let tool_calls = payload_tool_calls(payload);
                if !tool_calls.is_empty() {
                    messages.push(Message::assistant_tool_calls(content, tool_calls));
                } else if !content.is_empty() {
                    messages.push(Message::text(Role::Assistant, content));
                }
            }
            "tool" => {
                if let Some(id) = payload
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("id").and_then(Value::as_str))
                {
                    messages.push(Message::tool_result(id, content));
                }
            }
            _ => {}
        }
    }
    messages
}

struct SessionHistory {
    turns: Vec<Turn>,
    /// `(first_sequence, terminal_sequence)` of each retained complete turn.
    sequences: Vec<(u64, u64)>,
}

fn history_from_complete(complete: &[CompleteTurn]) -> SessionHistory {
    let mut turns = Vec::new();
    let mut sequences = Vec::new();
    // `recent_complete_turns` returns newest-first; context planning expects
    // chronological (oldest-to-newest) turns.
    for turn in complete.iter().rev() {
        let messages = history_messages(turn);
        if messages.is_empty() {
            continue;
        }
        let start = turn
            .events
            .iter()
            .map(|event| event.sequence)
            .min()
            .unwrap_or(turn.terminal_sequence);
        let end = turn
            .events
            .iter()
            .map(|event| event.sequence)
            .max()
            .unwrap_or(turn.terminal_sequence)
            .max(turn.terminal_sequence);
        let mut planned = Turn {
            id: format!("{}#{}", turn.session, turn.turn),
            messages,
            completed: true,
        };
        // Never replay an incomplete tool call/result pairing: mark it
        // incomplete so the planner omits it visibly instead of splitting pairs.
        planned.completed = planned.pairing_valid();
        turns.push(planned);
        sequences.push((start, end));
    }
    SessionHistory { turns, sequences }
}

/// Appends `extra_system` (when non-empty) to the turn's system message,
/// inserting a system message first when none exists.
fn append_extra_system(messages: &mut Vec<Message>, extra_system: Option<&str>) {
    let Some(extra) = extra_system
        .map(str::trim)
        .filter(|extra| !extra.is_empty())
    else {
        return;
    };
    match messages
        .iter_mut()
        .find(|message| message.role == Role::System)
    {
        Some(system) => {
            system.content.push_str("\n\n");
            system.content.push_str(extra);
        }
        None => messages.insert(0, Message::text(Role::System, extra.to_string())),
    }
}

fn message_value(message: &Message) -> Value {
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut value = json!({"role": role, "content": message.content});
    if let Some(id) = &message.tool_call_id {
        value["tool_call_id"] = json!(id);
    }
    if let Some(name) = &message.tool_name {
        value["name"] = json!(name);
    }
    value
}

fn terminal_state(terminal: &str) -> TerminalState {
    match terminal {
        "completed" => TerminalState::Completed,
        "cancelled" => TerminalState::Cancelled,
        "budget_exhausted" => TerminalState::BudgetExhausted,
        "interrupted" => TerminalState::Interrupted,
        _ => TerminalState::Failed,
    }
}

fn message_kind(value: &Value) -> RecordKind {
    match value.get("role").and_then(Value::as_str) {
        Some("user") => RecordKind::User,
        Some("assistant") => {
            if value.get("tool_calls").is_some() {
                RecordKind::ToolCall
            } else {
                RecordKind::Assistant
            }
        }
        Some("tool") => RecordKind::ToolResult,
        Some("system") => RecordKind::System,
        _ => RecordKind::Assistant,
    }
}

fn persist_outcome(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
    turn: u64,
    prior_len: usize,
    outcome: &TurnOutcome,
) -> Result<(), RunError> {
    let store_config = crate::paths::store_config(config);
    let mut store = Store::open(&paths.sessions_dir, store_config)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let start = prior_len.min(outcome.messages.len());
    for message in &outcome.messages[start..] {
        store
            .append(session, turn, message_kind(message), message.clone())
            .map_err(|e| RunError::storage(e.to_string()))?;
    }
    store
        .commit_turn(session, turn, terminal_state(&outcome.terminal))
        .map_err(|e| RunError::storage(e.to_string()))?;
    Ok(())
}

/// Normalize a session id and compute the next turn number. The session store
/// is opened only for the read phase and dropped before any network await.
fn read_history(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
) -> Result<(u64, SessionHistory), RunError> {
    let store_config = crate::paths::store_config(config);
    let store = Store::open(&paths.sessions_dir, store_config)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let mut max_turn = 0u64;
    let cancel = CancelFlag::new();
    store
        .for_each_logical_event(&cancel, |event| {
            if event.session == session && event.turn > max_turn {
                max_turn = event.turn;
            }
            Ok(())
        })
        .map_err(|e| RunError::storage(e.to_string()))?;
    let undone = crate::sessions::undone_turns(&store, session)
        .map_err(|e| RunError::storage(e.to_string()))?;
    // Bounded scan: enough recent complete turns to find an older prefix that
    // needs summarizing without unbounded store reads.
    let recent = store
        .recent_complete_turns(HISTORY_SCAN_TURNS)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let filtered: Vec<CompleteTurn> = recent
        .into_iter()
        .filter(|turn| turn.session == session && !undone.contains(&turn.turn))
        .collect();
    let history = history_from_complete(&filtered);
    let history = scrub_history_for_tombstones(paths, history);
    Ok((max_turn + 1, history))
}

/// Drop historical turns containing a forgotten (`memory forget`) fact so the
/// next model turn cannot replay it from the session transcript. Dropping the
/// whole turn keeps assistant tool calls and tool results paired.
fn scrub_history_for_tombstones(paths: &RuntimePaths, history: SessionHistory) -> SessionHistory {
    let Ok(tombstones) = crate::memory_cli::load_tombstones(paths) else {
        return history;
    };
    if tombstones.is_empty() {
        return history;
    }
    let SessionHistory { turns, sequences } = history;
    let mut kept_turns = Vec::new();
    let mut kept_sequences = Vec::new();
    for (turn, seq) in turns.into_iter().zip(sequences) {
        let tainted = turn.messages.iter().any(|message| {
            crate::memory_cli::is_tombstoned(&tombstones, &message.content)
                || message
                    .tool_calls
                    .iter()
                    .any(|call| crate::memory_cli::is_tombstoned(&tombstones, &call.arguments))
        });
        if !tainted {
            kept_turns.push(turn);
            kept_sequences.push(seq);
        }
    }
    SessionHistory {
        turns: kept_turns,
        sequences: kept_sequences,
    }
}

struct ContextWindow {
    kept_turns: Vec<Turn>,
    summary: Option<String>,
    notices: Vec<String>,
}

/// Build a bounded summary text that keeps pinned facts at the head.
fn build_summary_text(turns: &[Turn], pinned: &str, cap: usize) -> String {
    let body = summarize_turns(turns, cap);
    if pinned.is_empty() || cap == 0 {
        return body;
    }
    let header = format!("Pinned facts: {}", pinned.replace(['\n', '\r'], "; "));
    let mut out = String::new();
    let mut end = header.len().min(cap);
    while end > 0 && !header.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&header[..end]);
    if out.len() < cap {
        out.push('\n');
        let remaining = cap.saturating_sub(out.len());
        let mut end = body.len().min(remaining);
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&body[..end]);
    }
    out
}

/// Persist a summary record; on any storage failure keep the deterministic
/// fallback summary and surface a visible warning instead of losing context.
fn persist_summary_with_fallback(
    store: &mut Store,
    session: &str,
    version: u32,
    start: u64,
    end: u64,
    fallback_text: String,
    keep_from: usize,
) -> (String, Vec<String>) {
    let input = SummaryInput {
        session,
        version,
        source_seq_start: start,
        source_seq_end: end,
        text: &fallback_text,
    };
    match store.append_summary(&input) {
        Ok(record) => (
            record.text,
            vec![format!(
                "context summary v{} persisted for {} earlier turn(s) (seq {}..={})",
                record.version, keep_from, record.source_seq_start, record.source_seq_end
            )],
        ),
        Err(err) => (
            fallback_text,
            vec![format!(
                "warning: summary persistence failed ({err}); using deterministic fallback for {} earlier turn(s)",
                keep_from
            )],
        ),
    }
}

/// Plan the recent-turn window. When older complete turns must be dropped,
/// reuse the latest stored summary if it already covers them, otherwise
/// generate and persist a new deterministic summary. Pinned facts from
/// MEMORY.md are preserved at the head of generated summaries, and a summary
/// persistence failure falls back to the deterministic text with a warning.
fn prepare_context_window(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
    history: SessionHistory,
    limits: &ContextLimits,
) -> Result<ContextWindow, RunError> {
    let SessionHistory { turns, sequences } = history;
    if turns.is_empty() {
        return Ok(ContextWindow {
            kept_turns: Vec::new(),
            summary: None,
            notices: Vec::new(),
        });
    }
    let window_start = turns.len().saturating_sub(MAX_RECENT_TURNS);
    let plan = plan_window(limits, &turns[window_start..]);
    let mut keep_from = window_start + plan.keep_from;
    if keep_from == 0 {
        return Ok(ContextWindow {
            kept_turns: turns,
            summary: None,
            notices: Vec::new(),
        });
    }

    let pinned = std::fs::read_to_string(&paths.memory_md)
        .map(|content| extract_pinned_facts(&content))
        .unwrap_or_default();
    let store_config = crate::paths::store_config(config);
    let mut store = Store::open(&paths.sessions_dir, store_config)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let latest = store
        .latest_summary(session)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let dropped_end = sequences[keep_from - 1].1;
    let mut notices = Vec::new();
    let covers_dropped = latest.as_ref().is_some_and(|latest| {
        latest.source_seq_start <= sequences[0].0
            && latest.source_seq_end >= dropped_end
            && !crate::memory_cli::is_text_tombstoned(paths, &latest.text).unwrap_or(true)
    });
    let summary = if let (true, Some(latest)) = (covers_dropped, latest) {
        // Stored summary already covers the dropped prefix; skip turns it
        // already includes so nothing is duplicated (repeated compaction is
        // bounded and never re-expands the input).
        while keep_from < turns.len() && sequences[keep_from].1 <= latest.source_seq_end {
            keep_from += 1;
        }
        notices.push(format!(
            "context summary v{} reused for {} earlier turn(s)",
            latest.version, keep_from
        ));
        latest.text
    } else {
        let version = store
            .latest_summary(session)
            .ok()
            .flatten()
            .map(|record| record.version.saturating_add(1))
            .unwrap_or(1);
        let text = build_summary_text(&turns[..keep_from], &pinned, SUMMARY_MAX_BYTES);
        if text.is_empty() {
            String::new()
        } else {
            let (persisted, extra) = persist_summary_with_fallback(
                &mut store,
                session,
                version,
                sequences[0].0,
                dropped_end,
                text,
                keep_from,
            );
            notices.extend(extra);
            persisted
        }
    };
    let summary = if summary.is_empty() {
        None
    } else {
        Some(summary)
    };
    let kept_turns = turns[keep_from..].to_vec();
    Ok(ContextWindow {
        kept_turns,
        summary,
        notices,
    })
}

/// Explicit bounded compaction (`/compact`): summarize older complete turns,
/// persist a versioned summary with its source sequence range, and report what
/// was kept/dropped. The original durable transcript is never deleted, so a
/// failed or rejected summary leaves the previous state recoverable.
pub fn compact_session(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
) -> Result<Vec<String>, RunError> {
    if let Err((exit, kind, message)) = validate_session_id(session) {
        return Err(RunError::new(exit, kind, message));
    }
    let (_next_turn, history) = read_history(config, paths, session)?;
    if history.turns.is_empty() {
        return Ok(vec![format!(
            "compact: no complete turns in session {session}"
        )]);
    }
    let limits = ContextLimits::new(
        config.provider.context_tokens,
        config.provider.reserve_output_tokens,
    );
    let SessionHistory { turns, sequences } = history;
    let window_start = turns.len().saturating_sub(MAX_RECENT_TURNS);
    let plan = plan_window(&limits, &turns[window_start..]);
    let mut keep_from = window_start + plan.keep_from;
    if keep_from == 0 {
        return Ok(vec![format!(
            "compact: nothing to drop; {} turn(s) fit context budget ({} tokens, reserve {})",
            turns.len(),
            limits.context_tokens,
            limits.reserve_output_tokens
        )]);
    }
    let pinned = std::fs::read_to_string(&paths.memory_md)
        .map(|content| extract_pinned_facts(&content))
        .unwrap_or_default();
    let store_config = crate::paths::store_config(config);
    let mut store = Store::open(&paths.sessions_dir, store_config)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let latest = store
        .latest_summary(session)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let dropped_end = sequences[keep_from - 1].1;
    let source_start = sequences[0].0;
    let mut lines = Vec::new();
    let covers_dropped = latest.as_ref().is_some_and(|latest| {
        latest.source_seq_start <= source_start && latest.source_seq_end >= dropped_end
    });
    if covers_dropped {
        let latest = latest.expect("checked above");
        while keep_from < turns.len() && sequences[keep_from].1 <= latest.source_seq_end {
            keep_from += 1;
        }
        lines.push(format!(
            "compact: reused summary v{} id={} source_seq={}..={}",
            latest.version, latest.id, latest.source_seq_start, latest.source_seq_end
        ));
    } else {
        let version = latest
            .map(|record| record.version.saturating_add(1))
            .unwrap_or(1);
        let text = build_summary_text(&turns[..keep_from], &pinned, SUMMARY_MAX_BYTES);
        if text.is_empty() {
            lines.push("compact: nothing to summarize (no summarizable turns)".to_string());
        } else {
            let (persisted, extra) = persist_summary_with_fallback(
                &mut store,
                session,
                version,
                source_start,
                dropped_end,
                text,
                keep_from,
            );
            let failed = extra.iter().any(|line| line.starts_with("warning:"));
            if failed {
                lines.extend(extra);
            } else if let Some(line) = extra.first() {
                lines.push(format!("compact: {line}"));
            }
            if persisted.is_empty() {
                lines.push("compact: summary is empty".to_string());
            }
        }
    }
    lines.push(format!(
        "compact: session={session} kept_turns={} dropped_turns={} source_seq={}..={}",
        turns.len().saturating_sub(keep_from),
        keep_from,
        source_start,
        dropped_end
    ));
    lines.push(format!(
        "compact: original transcript retained ({} logical turns scanned, pinned_facts={})",
        turns.len(),
        pinned.lines().count()
    ));
    Ok(lines)
}

/// Build the workspace used by the agent tool loop: read-only tools plus
/// gated mutating tools, backed by the segmented session search.
pub fn build_tool_workspace(config: &Config, paths: &RuntimePaths) -> Result<Workspace, RunError> {
    std::fs::create_dir_all(&config.workspace).map_err(|e| RunError::storage(e.to_string()))?;
    let registry = ToolRegistry::phase3();
    let search = StoreSearch::new(
        paths.sessions_dir.clone(),
        crate::paths::store_config(config),
    );
    let workspace = Workspace::with_limits(
        config.workspace.clone(),
        pico_tools::WorkspaceLimits::default(),
    )
    .map_err(|e| RunError::new(ExitCode::UsageConfig, "workspace", e.to_string()))?
    .with_registry(registry)
    .with_policy(Policy::allow_tools(ToolName::ALL))
    .with_owner(config.telegram.owner_id.to_string())
    .with_search(std::sync::Arc::new(search))
    .with_status(|| crate::monitoring::self_report().to_string());
    Ok(workspace)
}

/// Execute one complete model turn and persist all messages plus terminal state.
pub async fn execute_turn(
    config: &Config,
    paths: &RuntimePaths,
    session: Option<&str>,
    prompt: &str,
    cancel: Option<CancelToken>,
) -> Result<RunReport, RunError> {
    execute_turn_with(config, paths, session, prompt, cancel, WriteGate::Denied).await
}

/// Execute one complete model turn with an explicit write-approval gate.
pub async fn execute_turn_with(
    config: &Config,
    paths: &RuntimePaths,
    session: Option<&str>,
    prompt: &str,
    cancel: Option<CancelToken>,
    write_gate: WriteGate,
) -> Result<RunReport, RunError> {
    execute_turn_core(
        config,
        paths,
        session,
        prompt,
        cancel,
        write_gate,
        TurnExtras {
            attachments: None,
            mcp: None,
            preconnected_mcp: false,
            channel: "cli".to_string(),
            refresh: None,
            agent_runs: None,
            step_hooks: None,
            steering: None,
            extra_system: None,
        },
        &mut |_| {},
        None,
    )
    .await
}

/// Observer invoked around every tool dispatch so task runs can write durable
/// step checkpoints before the side effect and after the result.
pub trait ToolStepHooks {
    /// Called before dispatch; returns an opaque step token.
    fn before_tool(&mut self, name: &str, arguments_json: &str) -> Option<usize>;
    /// Called after dispatch with the bounded outcome text.
    fn after_tool(&mut self, token: Option<usize>, name: &str, ok: bool, outcome_text: &str);
}

/// Extra per-turn wiring shared by `run`, `tui` and the daemon.
pub struct TurnExtras {
    pub attachments: Option<UserContent>,
    pub mcp: Option<McpRuntime>,
    /// When true, use `mcp` as-is (even `None`) instead of connecting now.
    pub preconnected_mcp: bool,
    pub channel: String,
    /// Shared semantic-memory refresher; `None` builds a per-turn ephemeral one.
    pub refresh: Option<Arc<SemanticRefresher>>,
    /// Optional durable step-checkpoint observer around tool dispatch.
    pub step_hooks: Option<Box<dyn ToolStepHooks>>,
    /// Shared child agent-run registry (daemon/TUI/CLI).
    pub agent_runs: Option<Arc<crate::agent_runs::AgentRunManager>>,
    /// Optional mid-turn steering buffer (owner `/steer`); appended at safe
    /// boundaries and never changes tool permissions.
    pub steering: Option<Arc<Mutex<Vec<String>>>>,
    /// Optional extra system-prompt text appended to the turn's system message
    /// (e.g. the AIDV reasoning protocol when AIDV mode is active).
    pub extra_system: Option<String>,
}

impl TurnExtras {
    pub fn for_channel(channel: &str) -> Self {
        Self {
            attachments: None,
            mcp: None,
            preconnected_mcp: false,
            channel: channel.to_string(),
            refresh: None,
            step_hooks: None,
            agent_runs: None,
            steering: None,
            extra_system: None,
        }
    }
}

/// Compact progress events forwarded to interactive surfaces (Telegram).
/// Only visible answer text and tool lifecycle names are emitted: never hidden
/// prompts, chain-of-thought fields or raw tool arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEvent {
    TextDelta(String),
    ToolStarted {
        name: String,
    },
    ToolSucceeded {
        name: String,
    },
    ToolFailed {
        name: String,
    },
    /// Provider-reported token usage for one model call. Forwarded so surfaces
    /// can keep cumulative per-session counters without seeing hidden fields.
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
}

/// Wraps the concrete tool executor to report tool lifecycle around dispatch.
struct ObservedTools<'a, 'b> {
    inner: &'a mut dyn ToolExecutor,
    hooks: Option<Box<dyn ToolStepHooks>>,
    observer: Option<&'b mut dyn FnMut(TurnEvent)>,
}

impl ToolExecutor for ObservedTools<'_, '_> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        let token = self
            .hooks
            .as_deref_mut()
            .and_then(|h| h.before_tool(name, arguments_json));
        if let Some(observer) = self.observer.as_deref_mut() {
            observer(TurnEvent::ToolStarted {
                name: name.to_string(),
            });
        }
        let outcome = self.inner.execute(name, arguments_json);
        if let Some(observer) = self.observer.as_deref_mut() {
            let event = match &outcome {
                ToolOutcome::Ok(_) => TurnEvent::ToolSucceeded {
                    name: name.to_string(),
                },
                ToolOutcome::Err(_) | ToolOutcome::Denied(_) => TurnEvent::ToolFailed {
                    name: name.to_string(),
                },
            };
            observer(event);
        }
        if let Some(hooks) = self.hooks.as_deref_mut() {
            hooks.after_tool(token, name, !outcome.is_denied(), outcome.text());
        }
        outcome
    }
}

struct EventBridge<'a> {
    on_event: std::cell::RefCell<&'a mut dyn FnMut(TurnEvent)>,
}

impl EventBridge<'_> {
    fn emit(&self, event: TurnEvent) {
        (self.on_event.borrow_mut())(event);
    }
}

/// Execute a turn with compact progress events (visible text deltas and tool
/// lifecycle start/success/failure). Used by the daemon's Telegram worker.
#[allow(clippy::too_many_arguments)]
pub async fn execute_turn_events(
    config: &Config,
    paths: &RuntimePaths,
    session: Option<&str>,
    prompt: &str,
    cancel: Option<CancelToken>,
    write_gate: WriteGate,
    extras: TurnExtras,
    on_event: &mut dyn FnMut(TurnEvent),
) -> Result<RunReport, RunError> {
    let bridge = EventBridge {
        on_event: std::cell::RefCell::new(on_event),
    };
    let mut stream_event = |event: StreamEvent| match event {
        StreamEvent::TextDelta(delta) => {
            if !delta.is_empty() {
                bridge.emit(TurnEvent::TextDelta(delta));
            }
        }
        StreamEvent::Usage(usage) => bridge.emit(TurnEvent::Usage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        }),
        _ => {}
    };
    let mut tool_event = |event: TurnEvent| bridge.emit(event);
    execute_turn_core(
        config,
        paths,
        session,
        prompt,
        cancel,
        write_gate,
        extras,
        &mut stream_event,
        Some(&mut tool_event),
    )
    .await
}

/// Execute a turn with streaming events, attachments and a preconnected MCP
/// runtime (used by the TUI and one-shot CLI).
#[allow(clippy::too_many_arguments)]
pub async fn execute_turn_streaming(
    config: &Config,
    paths: &RuntimePaths,
    session: Option<&str>,
    prompt: &str,
    cancel: Option<CancelToken>,
    write_gate: WriteGate,
    extras: TurnExtras,
    on_event: &mut dyn FnMut(StreamEvent),
) -> Result<RunReport, RunError> {
    execute_turn_core(
        config, paths, session, prompt, cancel, write_gate, extras, on_event, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_turn_core(
    config: &Config,
    paths: &RuntimePaths,
    session: Option<&str>,
    prompt: &str,
    cancel: Option<CancelToken>,
    write_gate: WriteGate,
    extras: TurnExtras,
    on_event: &mut dyn FnMut(StreamEvent),
    tool_observer: Option<&mut dyn FnMut(TurnEvent)>,
) -> Result<RunReport, RunError> {
    if prompt.len() > pico_agent::context::MAX_USER_INPUT_BYTES {
        return Err(RunError::resource(format!(
            "prompt is {} bytes, exceeds user input limit of {} bytes",
            prompt.len(),
            pico_agent::context::MAX_USER_INPUT_BYTES
        )));
    }
    let TurnExtras {
        attachments,
        mcp,
        preconnected_mcp,
        channel,
        refresh,
        mut step_hooks,
        agent_runs,
        steering: _,
        extra_system,
    } = extras;
    let session = match session {
        Some(id) => {
            if let Err((exit, kind, message)) = validate_session_id(id) {
                return Err(RunError::new(exit, kind, message));
            }
            id.to_string()
        }
        None => generate_session_id(&channel),
    };
    bundle_paths(paths).map_err(|e| RunError::storage(e.to_string()))?;

    if !config.model_turns_enabled() {
        return Err(RunError::upstream(
            "model turns are disabled: provider key file is missing or unreadable",
        ));
    }

    let memory_md = read_optional_memory(&paths.memory_md)?;
    let user_md = read_optional_memory(&paths.user_md)?;
    let skill_store = SkillStore::open_with_state(&paths.skills_dir, &paths.skill_state_dir)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let skills = load_skill_context(&skill_store, prompt);

    let (turn, history) = read_history(config, paths, &session)?;

    let limits = ContextLimits::new(
        config.provider.context_tokens,
        config.provider.reserve_output_tokens,
    );
    let window = prepare_context_window(config, paths, &session, history, &limits)?;

    let mut tools = if preconnected_mcp {
        build_agent_tools_with_mcp(config, paths, write_gate, mcp)?
    } else {
        build_agent_tools(config, paths, write_gate)?
    };
    tools.set_session(session.clone());
    if let Some(manager) = &agent_runs {
        tools.set_agent_runs(Arc::clone(manager));
    }
    let hooks = if config.hooks.hooks.is_empty() {
        None
    } else {
        let parsed = config
            .hooks
            .parse_hooks()
            .map_err(|e| RunError::new(ExitCode::UsageConfig, "hooks", e.to_string()))?;
        Some(HookRegistry::new(parsed, DEFAULT_MAX_OUTPUT_BYTES))
    };
    if let Some(registry) = &hooks {
        let _ = registry.run(&HookEvent::TurnStart {
            channel: channel.clone(),
            session_id: session.clone(),
        });
    }
    let specs: Vec<ToolSpec> = pico_agent::ToolExecutor::specs(&tools);
    let tool_schemas: Vec<ToolSchema> = specs
        .into_iter()
        .map(|spec| ToolSchema {
            name: spec.name,
            description: spec.description,
            parameters: spec.parameters,
        })
        .collect();

    let memory = ApprovedMemory { memory_md, user_md };
    let context_request = ContextRequest {
        identity: &identity(),
        tools: &tool_schemas,
        memory: Some(&memory),
        active_skill: skills.active.as_ref(),
        catalog_excerpt: skills.catalog.as_deref(),
        summary: window.summary.as_deref(),
        turns: &window.kept_turns,
        current_request: prompt,
    };
    let planner = ContextPlanner::new(limits);
    let context = planner
        .assemble(&context_request)
        .map_err(|e| RunError::new(ExitCode::ResourceLimit, "resource_limit", e.to_string()))?;
    let mut notices = window.notices;
    if context.omitted_turns > 0 {
        notices.push(format!(
            "context notice: {} earlier turn(s) omitted to fit the context budget",
            context.omitted_turns
        ));
    }
    if window.summary.is_some() && !context.summary_used {
        notices
            .push("context notice: stored summary omitted to fit the context budget".to_string());
    }
    let mut messages_ctx = context.to_messages();
    // `run_turn` appends the current user request itself.
    messages_ctx.pop();
    append_extra_system(&mut messages_ctx, extra_system.as_deref());
    let messages: Vec<Value> = messages_ctx.iter().map(message_value).collect();
    let prior_len = messages.len();

    let http =
        http_client_with_ca(config.provider.ca_file.as_deref()).map_err(RunError::upstream)?;
    let model = build_model_client_for(config, &http, attachments)
        .await
        .map_err(RunError::upstream)?;

    let mut input = TurnInput::new(prompt)
        .with_messages(messages)
        .with_config(TurnConfig {
            max_tool_rounds: MAX_TOOL_ROUNDS,
            max_calls: config.limits.max_calls,
            max_text_bytes: pico_agent::stream::MAX_ASSEMBLED_TEXT_BYTES,
        })
        .with_deadline(Duration::from_secs(config.limits.turn_timeout_secs));
    if let Some(token) = cancel {
        input = input.with_cancel(token);
    }
    if let Some(steering) = extras.steering.clone() {
        input = input.with_steering(steering);
    }
    let outcome = {
        let mut observed = ObservedTools {
            inner: &mut tools,
            observer: tool_observer,
            hooks: step_hooks.take(),
        };
        run_turn(model.as_ref(), &mut observed, input, on_event).await
    };
    if let Some(registry) = &hooks {
        let _ = registry.run(&HookEvent::TurnEnd {
            channel: channel.clone(),
            session_id: session.clone(),
            ok: outcome.terminal == pico_agent::terminal::COMPLETED,
        });
    }
    // Owner notices for pending memory/skill proposals raised during the turn.
    notices.extend(tools.drain_owner_notices());
    for error in tools.mcp_errors() {
        notices.push(error);
    }

    persist_outcome(config, paths, &session, turn, prior_len, &outcome)
        .map_err(|error| error.with_notices(notices.clone()))?;

    // Post-task skill learning: propose a reusable Markdown skill after a
    // verified (completed with tool evidence) workflow, or a bounded correction
    // candidate after a failed procedure. Proposals stay pending until the
    // owner approves them; no executable assets or privilege changes occur.
    if !outcome.tool_calls.is_empty() {
        let tool_names: Vec<String> = outcome
            .tool_calls
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let proposal = if outcome.terminal == pico_agent::terminal::COMPLETED
            && !outcome.final_text.trim().is_empty()
        {
            crate::skills_cli::propose_verified_workflow(
                paths,
                &session,
                prompt,
                &outcome.final_text,
                &tool_names,
            )
        } else if outcome.terminal != pico_agent::terminal::COMPLETED {
            crate::skills_cli::propose_failure_correction(paths, &session, prompt, &tool_names)
        } else {
            Ok(None)
        };
        match proposal {
            Ok(Some(pending)) => notices.push(format!(
                "pending skill proposal {}: name={}; review with `picochili skills diff {}` and confirm with `picochili skills approve {}`",
                pending.id, pending.name, pending.id, pending.id
            )),
            Ok(None) => {}
            Err(err) => notices.push(format!(
                "warning: skill proposal skipped: {}",
                crate::memory_tool::truncate_notice(&err.to_string(), 200)
            )),
        }
    }

    let mut report = RunReport {
        session: session.clone(),
        turn,
        terminal: outcome.terminal.clone(),
        final_text: outcome.final_text.clone(),
        limit_explanation: outcome.limit_explanation.clone(),
        summary_used: context.summary_used,
        omitted_turns: context.omitted_turns,
        notices,
    };

    // Record compact post-task feedback and run optional rate-limited
    // reflection proposals (disabled by default; no model call). Proposals are
    // pending-only and never modify code, policy or permissions.
    let tool_names: Vec<String> = outcome
        .tool_calls
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    report.notices.extend(crate::learning::record_post_task(
        config,
        paths,
        &session,
        prompt,
        &outcome.terminal,
        &tool_names,
        &outcome.final_text,
    ));

    if outcome.terminal == pico_agent::terminal::COMPLETED {
        // Schedule a debounced background semantic re-index; never block the
        // reply path on embeddings or disk I/O.
        match &refresh {
            Some(refresher) => refresher.schedule(),
            None => {
                if let Some(refresher) = SemanticRefresher::from_config(config, paths) {
                    refresher.schedule();
                }
            }
        }
        return Ok(report);
    }

    let explanation = outcome
        .limit_explanation
        .clone()
        .unwrap_or_else(|| outcome.final_text.clone());
    let error = match outcome.terminal.as_str() {
        "budget_exhausted" => RunError::new(
            ExitCode::ResourceLimit,
            "resource_limit",
            explanation.clone(),
        ),
        "cancelled" => RunError::new(ExitCode::Policy, "cancelled", "turn cancelled"),
        "interrupted" => RunError::storage("turn interrupted"),
        _ => {
            if explanation.contains("deadline") {
                RunError::new(
                    ExitCode::ResourceLimit,
                    "resource_limit",
                    explanation.clone(),
                )
            } else {
                RunError::upstream(explanation.clone())
            }
        }
    };
    Err(error
        .with_final_text(if outcome.final_text.is_empty() {
            explanation
        } else {
            outcome.final_text.clone()
        })
        .with_notices(report.notices))
}

/// Test helper: read a session's persisted logical events count and latest
/// assistant text through the public store query API.
pub fn latest_assistant_text(
    config: &Config,
    paths: &RuntimePaths,
    session: &str,
) -> Result<Option<String>, RunError> {
    let store = Store::open(&paths.sessions_dir, crate::paths::store_config(config))
        .map_err(|e| RunError::storage(e.to_string()))?;
    let turns = store
        .recent_complete_turns(MAX_RECENT_TURNS)
        .map_err(|e| RunError::storage(e.to_string()))?;
    for turn in turns {
        if turn.session != session {
            continue;
        }
        for event in turn.events.iter().rev() {
            if event.kind == RecordKind::Assistant {
                if let Some(text) = event.payload.get("content").and_then(Value::as_str) {
                    return Ok(Some(text.to_string()));
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn summary_config(root: &Path, context_tokens: usize) -> Config {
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
context_tokens = {}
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
"#,
            data.display(),
            work.display(),
            key.display(),
            context_tokens,
            token.display()
        );
        Config::parse_str(&text).unwrap()
    }

    fn history_for(config: &Config, paths: &RuntimePaths, session: &str) -> SessionHistory {
        let store = Store::open(&paths.sessions_dir, crate::paths::store_config(config)).unwrap();
        let recent = store.recent_complete_turns(HISTORY_SCAN_TURNS).unwrap();
        let filtered: Vec<CompleteTurn> = recent
            .into_iter()
            .filter(|turn| turn.session == session)
            .collect();
        history_from_complete(&filtered)
    }

    #[test]
    fn tombstoned_fact_is_scrubbed_from_replayed_history() {
        let tmp = TempDir::new().unwrap();
        let config = summary_config(tmp.path(), 4096);
        let paths = RuntimePaths::from_config(&config);
        std::fs::create_dir_all(&paths.memory_dir).unwrap();
        crate::memory_cli::add_tombstone(&paths, "the launch code is swordfish").unwrap();
        let history = SessionHistory {
            turns: vec![
                Turn {
                    id: "1".into(),
                    messages: vec![Message::text(
                        Role::User,
                        "remember the launch code is swordfish",
                    )],
                    completed: true,
                },
                Turn {
                    id: "2".into(),
                    messages: vec![Message::text(Role::User, "unrelated weather question")],
                    completed: true,
                },
            ],
            sequences: vec![(1, 2), (3, 4)],
        };
        let scrubbed = scrub_history_for_tombstones(&paths, history);
        assert_eq!(scrubbed.turns.len(), 1);
        assert_eq!(scrubbed.turns[0].id, "2");
        assert_eq!(scrubbed.sequences, vec![(3, 4)]);
    }

    #[test]
    fn agent_tool_specs_include_workspace_memory_and_skill() {
        let tmp = TempDir::new().unwrap();
        let config = summary_config(tmp.path(), 4096);
        let paths = RuntimePaths::from_config(&config);
        let tools = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&tools)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        for expected in [
            "read_file",
            "list_dir",
            "session_search",
            "status",
            "write_file",
            "patch_file",
            "memory",
            "skill",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "missing tool {expected} in {names:?}"
            );
        }
    }

    #[test]
    fn observed_tools_emit_lifecycle_without_arguments() {
        let tmp = TempDir::new().unwrap();
        let config = summary_config(tmp.path(), 4096);
        let paths = RuntimePaths::from_config(&config);
        std::fs::write(tmp.path().join("work/hello.txt"), "hello").unwrap();
        let mut tools = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let mut events = Vec::new();
        {
            let mut observer = |event: TurnEvent| events.push(event);
            let mut observed = ObservedTools {
                inner: &mut tools,
                observer: Some(&mut observer),
                hooks: None,
            };
            let ok = observed.execute("read_file", r#"{"path":"hello.txt"}"#);
            assert!(matches!(ok, ToolOutcome::Ok(_)), "{ok:?}");
            let missing = observed.execute("read_file", r#"{"path":"nope.txt"}"#);
            assert!(!matches!(missing, ToolOutcome::Ok(_)), "{missing:?}");
            let denied = observed.execute(
                "write_file",
                r#"{"path":"x.txt","content":"TOPSECRET-ARG"}"#,
            );
            assert!(matches!(denied, ToolOutcome::Denied(_)), "{denied:?}");
        }
        assert_eq!(
            events[0],
            TurnEvent::ToolStarted {
                name: "read_file".to_string()
            }
        );
        assert_eq!(
            events[1],
            TurnEvent::ToolSucceeded {
                name: "read_file".to_string()
            }
        );
        assert_eq!(
            events[2],
            TurnEvent::ToolStarted {
                name: "read_file".to_string()
            }
        );
        assert_eq!(
            events[3],
            TurnEvent::ToolFailed {
                name: "read_file".to_string()
            }
        );
        assert_eq!(
            events[4],
            TurnEvent::ToolStarted {
                name: "write_file".to_string()
            }
        );
        assert_eq!(
            events[5],
            TurnEvent::ToolFailed {
                name: "write_file".to_string()
            }
        );
        let debug = format!("{events:?}");
        assert!(!debug.contains("TOPSECRET-ARG"));
        assert!(!debug.contains("hello.txt"));
    }

    #[test]
    fn agent_tool_specs_include_web_and_terminal_only_when_enabled() {
        let tmp = TempDir::new().unwrap();
        let mut config = summary_config(tmp.path(), 4096);
        let paths = RuntimePaths::from_config(&config);
        let tool_names = |config: &Config| -> Vec<String> {
            let tools = build_agent_tools(config, &paths, WriteGate::Denied).unwrap();
            pico_agent::ToolExecutor::specs(&tools)
                .into_iter()
                .map(|spec| spec.name)
                .collect()
        };

        // Enabled by default since 0.3.5 (still owner-approval gated).
        let enabled = tool_names(&config);
        for expected in ["web_fetch", "web_search", "terminal"] {
            assert!(
                enabled.iter().any(|n| n == expected),
                "missing default tool {expected} in {enabled:?}"
            );
        }

        config.tools.web.enabled = false;
        config.tools.terminal.enabled = false;
        let disabled = tool_names(&config);
        for absent in ["web_fetch", "web_search", "terminal"] {
            assert!(
                !disabled.iter().any(|n| n == absent),
                "tool {absent} should be absent when disabled: {disabled:?}"
            );
        }

        config.tools.web.enabled = true;
        config.tools.terminal.enabled = true;
        config.tools.terminal.shell = false;
        config.tools.terminal.allow_commands = vec!["touch".to_string()];
        let reenabled = tool_names(&config);
        for expected in ["web_fetch", "web_search", "terminal"] {
            assert!(
                reenabled.iter().any(|n| n == expected),
                "missing tool {expected} in {reenabled:?}"
            );
        }

        // Disabled tools still refuse execution if called directly.
        let mut off = summary_config(tmp.path(), 4096);
        off.tools.web.enabled = false;
        off.tools.terminal.enabled = false;
        let mut tools = build_agent_tools(&off, &paths, WriteGate::Denied).unwrap();
        let outcome = pico_agent::ToolExecutor::execute(
            &mut tools,
            "terminal",
            &serde_json::json!({"command": "touch nope.txt"}).to_string(),
        );
        assert!(
            matches!(outcome, pico_agent::ToolOutcome::Denied(_)),
            "{outcome:?}"
        );
    }

    #[test]
    fn summary_is_persisted_then_reused_for_same_dropped_window() {
        let tmp = TempDir::new().unwrap();
        let config = summary_config(tmp.path(), 4096);
        let paths = RuntimePaths::from_config(&config);
        {
            let mut store =
                Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
            for turn in 1..=60u64 {
                let padding = "x".repeat(240);
                store
                    .append(
                        "sess-reuse",
                        turn,
                        RecordKind::User,
                        json!({"role": "user", "content": format!("turn {turn} {padding}")}),
                    )
                    .unwrap();
                store
                    .append(
                        "sess-reuse",
                        turn,
                        RecordKind::Assistant,
                        json!({"role": "assistant", "content": format!("answer {turn} {padding}")}),
                    )
                    .unwrap();
                store
                    .commit_turn("sess-reuse", turn, TerminalState::Completed)
                    .unwrap();
            }
        }
        let limits = ContextLimits::new(
            config.provider.context_tokens,
            config.provider.reserve_output_tokens,
        );

        let first = prepare_context_window(
            &config,
            &paths,
            "sess-reuse",
            history_for(&config, &paths, "sess-reuse"),
            &limits,
        )
        .unwrap();
        assert!(first.summary.is_some());
        assert!(first.notices.iter().any(|n| n.contains("persisted")));
        let store = Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
        let record = store.latest_summary("sess-reuse").unwrap().unwrap();
        assert_eq!(record.version, 1);
        drop(store);

        let second = prepare_context_window(
            &config,
            &paths,
            "sess-reuse",
            history_for(&config, &paths, "sess-reuse"),
            &limits,
        )
        .unwrap();
        assert!(
            second.notices.iter().any(|n| n.contains("reused")),
            "{:?}",
            second.notices
        );
        assert_eq!(second.summary.as_deref(), Some(record.text.as_str()));
        let store = Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
        let record_after = store.latest_summary("sess-reuse").unwrap().unwrap();
        assert_eq!(record_after.version, 1);
        assert_eq!(record_after.id, record.id);
    }

    #[test]
    fn summary_persistence_failure_keeps_fallback_with_warning() {
        let tmp = TempDir::new().unwrap();
        let config = summary_config(tmp.path(), 4096);
        let paths = RuntimePaths::from_config(&config);
        let mut store =
            Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
        // Invalid source range forces append_summary to fail without writing.
        let (text, notices) = persist_summary_with_fallback(
            &mut store,
            "sess-fail",
            1,
            10,
            5,
            "fallback body".into(),
            3,
        );
        assert_eq!(text, "fallback body");
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0].starts_with("warning: summary persistence failed"),
            "{notices:?}"
        );
        assert!(notices[0].contains("deterministic fallback"));
        // Previous state stays intact and readable.
        assert!(store.latest_summary("sess-fail").unwrap().is_none());
    }

    #[test]
    fn explicit_compact_reports_and_reuses_summary() {
        let tmp = TempDir::new().unwrap();
        let config = summary_config(tmp.path(), 1600);
        let paths = RuntimePaths::from_config(&config);
        std::fs::create_dir_all(&paths.memory_dir).unwrap();
        std::fs::write(&paths.memory_md, "PIN: lab host is pve\n").unwrap();
        {
            let mut store =
                Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
            for turn in 1..=20u64 {
                let padding = "x".repeat(180);
                store
                    .append(
                        "sess-compact",
                        turn,
                        RecordKind::User,
                        json!({"role": "user", "content": format!("turn {turn} {padding}")}),
                    )
                    .unwrap();
                store
                    .append(
                        "sess-compact",
                        turn,
                        RecordKind::Assistant,
                        json!({"role": "assistant", "content": format!("answer {turn} {padding}")}),
                    )
                    .unwrap();
                store
                    .commit_turn("sess-compact", turn, TerminalState::Completed)
                    .unwrap();
            }
        }
        let lines = compact_session(&config, &paths, "sess-compact").unwrap();
        let joined = lines.join("\n");
        assert!(joined.contains("dropped_turns="), "{joined}");
        assert!(joined.contains("original transcript retained"), "{joined}");
        let store = Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
        let record = store.latest_summary("sess-compact").unwrap().unwrap();
        assert_eq!(record.version, 1);
        assert!(
            record.text.contains("Pinned facts: lab host is pve"),
            "{}",
            record.text
        );
        assert!(record.source_seq_end >= record.source_seq_start);
        // Transcript is retained (all 20 complete turns still readable).
        assert_eq!(store.recent_complete_turns(64).unwrap().len(), 20);
        drop(store);
        // Repeated explicit compaction reuses the stored summary and is bounded.
        let again = compact_session(&config, &paths, "sess-compact").unwrap();
        assert!(
            again.iter().any(|line| line.contains("reused summary v1")),
            "{again:?}"
        );
        let store = Store::open(&paths.sessions_dir, crate::paths::store_config(&config)).unwrap();
        assert_eq!(
            store
                .latest_summary("sess-compact")
                .unwrap()
                .unwrap()
                .version,
            1
        );
    }

    #[test]
    fn history_reconstructs_tool_pairs_and_omits_invalid_pairings() {
        let turn = CompleteTurn {
            session: "s".into(),
            turn: 1,
            terminal: "completed".into(),
            terminal_sequence: 5,
            events: vec![
                pico_store::LogicalEvent {
                    sequence: 1,
                    session: "s".into(),
                    turn: 1,
                    kind: RecordKind::User,
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    payload: json!({"role": "user", "content": "check host"}),
                },
                pico_store::LogicalEvent {
                    sequence: 2,
                    session: "s".into(),
                    turn: 1,
                    kind: RecordKind::ToolCall,
                    timestamp: "2026-01-01T00:00:01Z".into(),
                    payload: json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {"name": "status", "arguments": "{}"}
                        }]
                    }),
                },
                pico_store::LogicalEvent {
                    sequence: 3,
                    session: "s".into(),
                    turn: 1,
                    kind: RecordKind::ToolResult,
                    timestamp: "2026-01-01T00:00:02Z".into(),
                    payload: json!({"role": "tool", "tool_call_id": "call_1", "content": "ok"}),
                },
                pico_store::LogicalEvent {
                    sequence: 4,
                    session: "s".into(),
                    turn: 1,
                    kind: RecordKind::Assistant,
                    timestamp: "2026-01-01T00:00:03Z".into(),
                    payload: json!({"role": "assistant", "content": "all green"}),
                },
            ],
        };
        let messages = history_messages(&turn);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].tool_calls.len(), 1);
        assert_eq!(messages[1].tool_calls[0].id, "call_1");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
        let history = history_from_complete(std::slice::from_ref(&turn));
        assert_eq!(history.turns.len(), 1);
        assert!(history.turns[0].completed);
        assert!(history.turns[0].pairing_valid());

        // An orphaned tool result (missing call) is marked incomplete so the
        // planner omits it rather than replaying a broken pair.
        let mut broken = turn.clone();
        broken.events.truncate(3);
        broken.events.remove(1);
        let history = history_from_complete(std::slice::from_ref(&broken));
        assert_eq!(history.turns.len(), 1);
        assert!(!history.turns[0].completed);
    }

    #[test]
    fn extra_system_appends_to_the_system_prompt_without_breaking_it() {
        let mut messages = vec![
            Message::text(Role::System, "base instructions"),
            Message::text(Role::User, "hello"),
        ];
        append_extra_system(&mut messages, None);
        append_extra_system(&mut messages, Some("   "));
        assert_eq!(messages[0].content, "base instructions");

        append_extra_system(&mut messages, Some("AIDV MODE IS ACTIVE"));
        assert_eq!(
            messages[0].content,
            "base instructions\n\nAIDV MODE IS ACTIVE"
        );
        assert_eq!(messages[1].content, "hello");

        let mut no_system = vec![Message::text(Role::User, "hello")];
        append_extra_system(&mut no_system, Some("extra"));
        assert_eq!(no_system.len(), 2);
        assert_eq!(no_system[0].role, Role::System);
        assert_eq!(no_system[0].content, "extra");
    }

    #[test]
    fn identity_is_a_software_development_agent() {
        let identity = identity();
        assert!(!identity.instructions.contains("infrastructure assistant"));
        let lower = identity.instructions.to_ascii_lowercase();
        assert!(
            lower.contains("software development"),
            "{}",
            identity.instructions
        );
        assert!(lower.contains("code review"), "{}", identity.instructions);
        assert!(lower.contains("decline"), "{}", identity.instructions);
    }
}
