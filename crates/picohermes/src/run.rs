//! One-shot and shared turn pipeline: context assembly, model call, tools,
//! durable persistence. Used by `run`, the daemon worker and model schedules.

use std::path::Path;
use std::time::Duration;

use pico_agent::context::{
    ApprovedMemory, ContextLimits, ContextPlanner, ContextRequest, Message, Role, StableIdentity,
    ToolSchema, Turn,
};
use pico_agent::ToolSpec;
use pico_agent::{run_turn, CancelToken, TurnConfig, TurnInput, TurnOutcome};
use pico_store::memory::MemoryFile;
use pico_store::{CancelFlag, CompleteTurn, RecordKind, SkillStore, Store, TerminalState};
use pico_tools::policy::Policy;
use pico_tools::schema::{ToolName, ToolRegistry};
use pico_tools::Workspace;
use serde_json::{json, Value};

use crate::adapters::{http_client_with_ca, OpenAiModelClient, StoreSearch};
use crate::config::Config;
use crate::exit::ExitCode;
use crate::paths::{generate_session_id, validate_session_id, RuntimePaths};

pub const MAX_RECENT_TURNS: usize = 24;
pub const MAX_TOOL_ROUNDS: usize = 8;

#[derive(Debug, Clone)]
pub struct RunReport {
    pub session: String,
    pub turn: u64,
    pub terminal: String,
    pub final_text: String,
    pub limit_explanation: Option<String>,
}

#[derive(Debug)]
pub struct RunError {
    pub exit: ExitCode,
    pub kind: &'static str,
    pub message: String,
    pub final_text: Option<String>,
}

impl RunError {
    pub fn new(exit: ExitCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit,
            kind,
            message: message.into(),
            final_text: None,
        }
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
        instructions: "You are PicoHermes, a concise single-user infrastructure assistant. \
Use tools to check evidence instead of guessing. Report incidents honestly, distinguish \
a failed API from an unreachable host, and mark causes unknown unless supported by evidence."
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

fn payload_role_content(payload: &Value) -> Option<(Role, String)> {
    let role = payload.get("role").and_then(Value::as_str)?;
    let content = payload
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match role {
        "user" => Some((Role::User, content)),
        "assistant" => {
            if content.is_empty() && payload.get("tool_calls").is_some() {
                None
            } else {
                Some((Role::Assistant, content))
            }
        }
        "system" => Some((Role::System, content)),
        _ => None,
    }
}

fn history_turns(complete: &[CompleteTurn]) -> Vec<Turn> {
    let mut turns = Vec::new();
    for turn in complete {
        let mut messages = Vec::new();
        for event in &turn.events {
            if let Some((role, content)) = payload_role_content(&event.payload) {
                if role == Role::System {
                    continue;
                }
                messages.push(Message::text(role, content));
            }
        }
        if messages.is_empty() {
            continue;
        }
        turns.push(Turn {
            id: format!("{}#{}", turn.session, turn.turn),
            messages,
            completed: true,
        });
    }
    turns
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
) -> Result<(u64, Vec<Turn>), RunError> {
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
    let recent = store
        .recent_complete_turns(MAX_RECENT_TURNS)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let filtered: Vec<CompleteTurn> = recent
        .into_iter()
        .filter(|turn| turn.session == session)
        .collect();
    let turns = history_turns(&filtered);
    Ok((max_turn + 1, turns))
}

fn build_workspace(config: &Config, paths: &RuntimePaths) -> Result<Workspace, RunError> {
    std::fs::create_dir_all(&config.workspace).map_err(|e| RunError::storage(e.to_string()))?;
    let registry = ToolRegistry::read_only();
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
    .with_policy(Policy::allow_tools(ToolName::READ_ONLY))
    .with_owner(config.telegram.owner_id.to_string())
    .with_search(std::sync::Arc::new(search))
    .with_status(|| {
        "picohermes: local status available; monitoring state is in status.json".to_string()
    });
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
    if prompt.len() > pico_agent::context::MAX_USER_INPUT_BYTES {
        return Err(RunError::resource(format!(
            "prompt is {} bytes, exceeds user input limit of {} bytes",
            prompt.len(),
            pico_agent::context::MAX_USER_INPUT_BYTES
        )));
    }
    let session = match session {
        Some(id) => {
            if let Err((exit, kind, message)) = validate_session_id(id) {
                return Err(RunError::new(exit, kind, message));
            }
            id.to_string()
        }
        None => generate_session_id("cli"),
    };
    bundle_paths(paths).map_err(|e| RunError::storage(e.to_string()))?;

    if !config.model_turns_enabled() {
        return Err(RunError::upstream(
            "model turns are disabled: provider key file is missing or unreadable",
        ));
    }
    let api_key = std::fs::read_to_string(&config.provider.key_file)
        .map(|s| s.trim().to_string())
        .map_err(|e| RunError::upstream(format!("cannot read provider key file: {e}")))?;
    if api_key.is_empty() {
        return Err(RunError::upstream("provider key file is empty"));
    }

    let memory_md = read_optional_memory(&paths.memory_md)?;
    let user_md = read_optional_memory(&paths.user_md)?;
    let skill_store = SkillStore::open_with_state(&paths.skills_dir, &paths.skill_state_dir)
        .map_err(|e| RunError::storage(e.to_string()))?;
    let skills = load_skill_context(&skill_store, prompt);

    let (turn, turns) = read_history(config, paths, &session)?;

    let workspace = build_workspace(config, paths)?;
    let specs: Vec<ToolSpec> = pico_agent::ToolExecutor::specs(&workspace);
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
        summary: None,
        turns: &turns,
        current_request: prompt,
    };
    let planner = ContextPlanner::new(ContextLimits::new(
        config.provider.context_tokens,
        config.provider.reserve_output_tokens,
    ));
    let context = planner
        .assemble(&context_request)
        .map_err(|e| RunError::new(ExitCode::ResourceLimit, "resource_limit", e.to_string()))?;
    let mut messages_ctx = context.to_messages();
    // `run_turn` appends the current user request itself.
    messages_ctx.pop();
    let messages: Vec<Value> = messages_ctx.iter().map(message_value).collect();
    let prior_len = messages.len();

    let http =
        http_client_with_ca(config.provider.ca_file.as_deref()).map_err(RunError::upstream)?;
    let wire_client =
        pico_wire::openai::OpenAiClient::new(http, config.provider.base_url.clone(), api_key);
    let max_tokens = u32::try_from(config.provider.reserve_output_tokens).ok();
    let model = OpenAiModelClient::new(wire_client, config.provider.model.clone(), max_tokens);

    let mut workspace = workspace;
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
    let outcome = run_turn(&model, &mut workspace, input, &mut |_event| {}).await;

    persist_outcome(config, paths, &session, turn, prior_len, &outcome)?;

    let report = RunReport {
        session,
        turn,
        terminal: outcome.terminal.clone(),
        final_text: outcome.final_text.clone(),
        limit_explanation: outcome.limit_explanation.clone(),
    };

    if outcome.terminal == pico_agent::terminal::COMPLETED {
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
    Err(error.with_final_text(if outcome.final_text.is_empty() {
        explanation
    } else {
        outcome.final_text.clone()
    }))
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
