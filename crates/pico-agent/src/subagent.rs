//! Sub-agent delegation primitives (Addendum v9).
//!
//! A sub-agent runs a nested, bounded conversation with its own message list
//! (system prompt + user task). It reuses the neutral [`ModelClient`] and
//! stream/tool machinery from [`crate::turn`], filters the parent's
//! [`ToolExecutor`] down to an explicit allowlist, and shares a
//! [`DelegationBudget`] plus [`CancelToken`] with its parent.
//!
//! Recursion is denied by default: any tool whose name looks like a delegation
//! tool (`delegate` / `subagent`) is never exposed to, or executable from, a
//! sub-agent even if it appears in `allowed_tools`.

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::stream::{
    AssemblyError, CompletedResponse, StreamEvent, ToolCallAssembler, MAX_ASSEMBLED_TEXT_BYTES,
    MAX_ASSEMBLED_TOOL_CALL_BYTES,
};
use crate::tool_calls::ToolOutcome;
use crate::turn::{
    bound_tool_output, openai_tool_schemas, CancelToken, ModelClient, ToolExecutor, ToolSpec,
    MAX_TOOL_OUTPUT_EXPOSED_BYTES,
};

/// Default maximum model turns for a sub-agent.
pub const DEFAULT_SUBAGENT_MAX_TURNS: u32 = 4;
/// Hard cap on a sub-agent's model turns.
pub const MAX_SUBAGENT_TURNS: u32 = 8;
/// Default byte cap for a sub-agent summary.
pub const DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES: usize = 8192;
/// Default tool-call cap for a sub-agent.
pub const DEFAULT_SUBAGENT_MAX_TOOL_CALLS: u32 = 16;

/// Maximum bytes of optional parent context forwarded to a child. Children never
/// copy the complete parent transcript by default; callers must opt in and are
/// bounded to this cap.
pub const MAX_SUBAGENT_PARENT_CONTEXT_BYTES: usize = 4096;

/// Typed per-run toolset offered to a delegated child.
///
/// The toolset only declares the names a child may *request*; the parent
/// executor still intersects this list with the tools it actually exposes, so a
/// child can never expand the parent's permissions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentToolset {
    /// Conservative default: read-only workspace and status tools.
    #[default]
    ReadOnly,
    /// Read-only plus web tools when they are enabled in the parent.
    Research,
    /// Read-only confined code review (workspace documents included).
    Reviewer,
    /// Read-only plus approval-gated scoped writes and terminal.
    Engineering,
}

impl AgentToolset {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read_only" | "read-only" | "readonly" => Some(Self::ReadOnly),
            "research" | "researcher" => Some(Self::Research),
            "reviewer" | "review" => Some(Self::Reviewer),
            "engineering" | "engineer" | "developer" => Some(Self::Engineering),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Research => "research",
            Self::Reviewer => "reviewer",
            Self::Engineering => "engineering",
        }
    }

    pub fn is_read_only(self) -> bool {
        !matches!(self, Self::Engineering)
    }

    /// Tool names this toolset requests. Parent intersection still applies.
    pub fn tool_names(self) -> &'static [&'static str] {
        match self {
            Self::ReadOnly => &["read_file", "list_dir", "session_search", "status"],
            Self::Research => &[
                "read_file",
                "list_dir",
                "session_search",
                "status",
                "web_fetch",
                "web_search",
            ],
            Self::Reviewer => &[
                "read_file",
                "list_dir",
                "session_search",
                "status",
                "document_read",
            ],
            Self::Engineering => &[
                "read_file",
                "list_dir",
                "session_search",
                "status",
                "write_file",
                "patch_file",
                "terminal",
                "document_read",
            ],
        }
    }

    pub fn allows_tool(self, name: &str) -> bool {
        if is_delegation_tool_name(name) {
            return false;
        }
        let lower = name.to_ascii_lowercase();
        self.tool_names().iter().any(|tool| *tool == lower)
    }
}

/// Where approval requests from a delegated child are routed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRoute {
    /// No privileged approvals: mutating tools are denied (read-only default).
    #[default]
    Denied,
    /// Forward approvals to the owner broker with exact action binding.
    Owner,
}

/// Static description of a delegated sub-agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentSpec {
    pub name: String,
    pub system_prompt: String,
    /// Maximum model turns; defaults to 4 and is capped at 8 when run.
    pub max_turns: u32,
    /// Tools exposed to this sub-agent. Empty means no tools at all.
    pub allowed_tools: Vec<String>,
    /// Maximum summary byte length.
    pub max_output_bytes: usize,
    /// Maximum tool calls for this child (used for resource reservations).
    pub max_tool_calls: u32,
    /// Typed per-run toolset requested by the caller.
    pub toolset: AgentToolset,
    /// Optional provider identity override (must be authorized).
    pub provider: Option<String>,
    /// Optional model override (must be authorized).
    pub model: Option<String>,
    /// Optional confined workspace subdirectory, relative to the parent root.
    pub workspace_subdir: Option<String>,
    /// Optional explicit child session id (isolated store path either way).
    pub session_id: Option<String>,
    /// Optional confined terminal working directory, relative to the child root.
    pub cwd_subdir: Option<String>,
    /// Optional private memory namespace for a named profile.
    pub memory_namespace: Option<String>,
    /// Optional resolved named profile (versioned role).
    pub profile: Option<String>,
    /// Approval routing for privileged child tool calls.
    pub approval_route: ApprovalRoute,
    /// Optional bounded parent context (never the full parent transcript).
    pub parent_context: Option<String>,
}

impl Default for SubAgentSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            system_prompt: String::new(),
            max_turns: DEFAULT_SUBAGENT_MAX_TURNS,
            allowed_tools: Vec::new(),
            max_output_bytes: DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES,
            max_tool_calls: DEFAULT_SUBAGENT_MAX_TOOL_CALLS,
            toolset: AgentToolset::ReadOnly,
            provider: None,
            model: None,
            workspace_subdir: None,
            session_id: None,
            cwd_subdir: None,
            memory_namespace: None,
            profile: None,
            approval_route: ApprovalRoute::Denied,
            parent_context: None,
        }
    }
}

/// Validate a relative workspace/cwd subdirectory path (no absolute paths,
/// parent traversal, NUL or secret-looking components).
pub fn validate_relative_subdir(field: &str, value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if trimmed.contains('\0') {
        return Err(format!("{field} must not contain NUL"));
    }
    if trimmed.len() > 256 {
        return Err(format!("{field} exceeds 256 bytes"));
    }
    let path = std::path::Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!("{field} must be a relative path"));
    }
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                return Err(format!("{field} must not contain `..`"));
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(format!("{field} must be a relative path"));
            }
            _ => {}
        }
    }
    Ok(())
}

impl SubAgentSpec {
    pub fn new(name: impl Into<String>, system_prompt: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            system_prompt: system_prompt.into(),
            ..Self::default()
        }
    }

    pub fn with_max_turns(mut self, max_turns: u32) -> Self {
        self.max_turns = max_turns;
        self
    }

    pub fn with_allowed_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    pub fn with_max_tool_calls(mut self, max_tool_calls: u32) -> Self {
        self.max_tool_calls = max_tool_calls;
        self
    }

    /// Set the typed toolset and derive the requested allowlist from it.
    pub fn with_toolset(mut self, toolset: AgentToolset) -> Self {
        self.toolset = toolset;
        self.allowed_tools = toolset
            .tool_names()
            .iter()
            .map(|tool| (*tool).to_string())
            .collect();
        self
    }

    pub fn with_model_override(mut self, provider: Option<String>, model: Option<String>) -> Self {
        self.provider = provider;
        self.model = model;
        self
    }

    pub fn with_workspace_subdir(mut self, subdir: impl Into<String>) -> Self {
        self.workspace_subdir = Some(subdir.into());
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    pub fn with_cwd_subdir(mut self, cwd: impl Into<String>) -> Self {
        self.cwd_subdir = Some(cwd.into());
        self
    }

    pub fn with_memory_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.memory_namespace = Some(namespace.into());
        self
    }

    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    pub fn with_approval_route(mut self, route: ApprovalRoute) -> Self {
        self.approval_route = route;
        self
    }

    /// Attach bounded parent context (truncated to the hard cap).
    pub fn with_parent_context(mut self, context: impl Into<String>) -> Self {
        self.parent_context = Some(bound_tool_output(
            &context.into(),
            MAX_SUBAGENT_PARENT_CONTEXT_BYTES,
        ));
        self
    }

    /// Effective allowlist: explicit tools intersected with the typed toolset.
    pub fn effective_allowed_tools(&self) -> Vec<String> {
        self.allowed_tools
            .iter()
            .filter(|tool| self.toolset.allows_tool(tool))
            .cloned()
            .collect()
    }
}

/// Why a sub-agent stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubAgentStop {
    Completed,
    MaxTurns,
    BudgetExhausted,
    Cancelled,
    Error(String),
}

/// Result of one delegated sub-agent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubAgentResult {
    pub name: String,
    pub summary: String,
    pub turns: u32,
    pub tool_calls: u32,
    pub stopped: SubAgentStop,
}

/// Maximum queued steering messages per child.
pub const MAX_STEER_MESSAGES: usize = 4;
/// Maximum byte length of one steering message.
pub const MAX_STEER_MESSAGE_BYTES: usize = 2048;
/// Maximum serialized size of a continuation checkpoint.
pub const MAX_CHECKPOINT_BYTES: usize = 128 * 1024;
/// Maximum number of tool calls tracked as pending in a checkpoint.
pub const MAX_CHECKPOINT_PENDING_CALLS: usize = 16;

/// One steering message queued for a child. `seq` makes delivery idempotent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerMessage {
    pub seq: u64,
    pub text: String,
}

/// Bounded, thread-safe mailbox of steering messages. Steering only adds
/// plain user-content text at a safe boundary; it can never change the tool
/// allowlist, write gate or any other policy.
#[derive(Debug, Clone, Default)]
pub struct SteerMailbox {
    inner: Arc<Mutex<VecDeque<SteerMessage>>>,
}

impl SteerMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, seq: u64, text: &str) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("steer message must not be empty".to_string());
        }
        if text.len() > MAX_STEER_MESSAGE_BYTES {
            return Err(format!(
                "steer message exceeds {MAX_STEER_MESSAGE_BYTES} bytes"
            ));
        }
        let mut queue = self
            .inner
            .lock()
            .map_err(|_| "steer mailbox lock poisoned".to_string())?;
        if queue.len() >= MAX_STEER_MESSAGES {
            return Err(format!(
                "steer mailbox is full (max {MAX_STEER_MESSAGES} messages)"
            ));
        }
        queue.push_back(SteerMessage {
            seq,
            text: text.to_string(),
        });
        Ok(())
    }

    /// Take every queued message. Delivery is at-most-once per push: after
    /// draining, the same message is not delivered again.
    pub fn drain(&self) -> Vec<SteerMessage> {
        match self.inner.lock() {
            Ok(mut queue) => queue.drain(..).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|queue| queue.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A tool call announced by the model whose result was not yet recorded at
/// the last checkpoint. On continuation it is marked as not replayed instead
/// of being executed again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingToolCall {
    pub id: String,
    pub name: String,
}

/// Explicit last safe checkpoint of a child agent. Continuation starts from
/// this message history with a fresh bounded budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubAgentCheckpoint {
    pub messages: Vec<Value>,
    pub turns: u32,
    pub tool_calls: u32,
    pub pending_calls: Vec<PendingToolCall>,
    pub delivered_steer_seq: u64,
    pub resumed: u32,
    #[serde(default)]
    pub last_tool: Option<String>,
}

/// Control surface for one controlled child run: cancellation, steering,
/// deadline and optional resume checkpoint.
#[derive(Clone)]
pub struct RunControl {
    pub cancel: CancelToken,
    pub steer: SteerMailbox,
    pub deadline: Option<tokio::time::Instant>,
    pub resume: Option<SubAgentCheckpoint>,
}

impl Default for RunControl {
    fn default() -> Self {
        Self {
            cancel: CancelToken::new(),
            steer: SteerMailbox::new(),
            deadline: None,
            resume: None,
        }
    }
}

impl RunControl {
    pub fn new(cancel: CancelToken) -> Self {
        Self {
            cancel,
            ..Self::default()
        }
    }

    pub fn with_steer(mut self, steer: SteerMailbox) -> Self {
        self.steer = steer;
        self
    }

    pub fn with_deadline(mut self, deadline: tokio::time::Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn with_resume(mut self, checkpoint: SubAgentCheckpoint) -> Self {
        self.resume = Some(checkpoint);
        self
    }
}

/// Delegation budget shared between a parent and its sub-agents via
/// `Arc<Mutex<DelegationBudget>>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationBudget {
    pub max_turns_total: u32,
    pub max_tool_calls_total: u32,
    pub turns_used: u32,
    pub tool_calls_used: u32,
}

impl Default for DelegationBudget {
    fn default() -> Self {
        Self::new(64, 128)
    }
}

impl DelegationBudget {
    pub fn new(max_turns_total: u32, max_tool_calls_total: u32) -> Self {
        Self {
            max_turns_total,
            max_tool_calls_total,
            turns_used: 0,
            tool_calls_used: 0,
        }
    }

    /// Consume one model turn, returning `false` when the budget is exhausted.
    pub fn try_consume_turn(&mut self) -> bool {
        if self.turns_used >= self.max_turns_total {
            return false;
        }
        self.turns_used += 1;
        true
    }

    /// Consume one tool call, returning `false` when the budget is exhausted.
    pub fn try_consume_tool_call(&mut self) -> bool {
        if self.tool_calls_used >= self.max_tool_calls_total {
            return false;
        }
        self.tool_calls_used += 1;
        true
    }

    pub fn turns_remaining(&self) -> u32 {
        self.max_turns_total.saturating_sub(self.turns_used)
    }

    pub fn tool_calls_remaining(&self) -> u32 {
        self.max_tool_calls_total
            .saturating_sub(self.tool_calls_used)
    }
}

/// True when `name` looks like a delegation/recursion tool.
pub fn is_delegation_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("delegate") || lower.contains("subagent") || lower.contains("sub_agent")
}

/// Wrapper around a parent [`ToolExecutor`] that only exposes tools in its
/// allowlist. An empty allowlist exposes nothing. Delegation tools are always
/// denied, even if explicitly allowlisted.
pub struct FilteredToolExecutor<'a> {
    inner: &'a mut dyn ToolExecutor,
    allowed: Vec<String>,
}

impl<'a> FilteredToolExecutor<'a> {
    pub fn new(inner: &'a mut dyn ToolExecutor, allowed_tools: &[String]) -> Self {
        Self {
            inner,
            allowed: allowed_tools
                .iter()
                .map(|tool| tool.to_ascii_lowercase())
                .collect(),
        }
    }

    pub fn is_allowed(&self, name: &str) -> bool {
        if is_delegation_tool_name(name) {
            return false;
        }
        let lower = name.to_ascii_lowercase();
        self.allowed.iter().any(|allowed| allowed == &lower)
    }

    /// Parent policy intersection: the parent must actually expose the tool.
    pub fn parent_exposes(&self, name: &str) -> bool {
        self.inner
            .specs()
            .iter()
            .any(|spec| spec.name.eq_ignore_ascii_case(name))
    }
}

impl ToolExecutor for FilteredToolExecutor<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner
            .specs()
            .into_iter()
            .filter(|spec| self.is_allowed(&spec.name))
            .collect()
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if is_delegation_tool_name(name) {
            return ToolOutcome::Denied(format!(
                "delegation tool `{name}` is denied to sub-agents"
            ));
        }
        if !self.is_allowed(name) {
            return ToolOutcome::Denied(format!("tool `{name}` is not allowed for this sub-agent"));
        }
        if !self.parent_exposes(name) {
            return ToolOutcome::Denied(format!(
                "tool `{name}` is not granted by the parent policy"
            ));
        }
        self.inner.execute(name, arguments_json)
    }
}

/// Runs nested sub-agent conversations against an injected model client and
/// tool executor, enforcing a shared budget and cancellation token.
pub struct SubAgentRunner {
    budget: Arc<Mutex<DelegationBudget>>,
    reservation: Option<Arc<Mutex<crate::resources::Reservation>>>,
    cancel: CancelToken,
}

impl Default for SubAgentRunner {
    fn default() -> Self {
        Self::new(Arc::new(Mutex::new(DelegationBudget::default())))
    }
}

impl SubAgentRunner {
    pub fn new(budget: Arc<Mutex<DelegationBudget>>) -> Self {
        Self {
            budget,
            reservation: None,
            cancel: CancelToken::new(),
        }
    }

    pub fn with_budget(budget: Arc<Mutex<DelegationBudget>>) -> Self {
        Self::new(budget)
    }

    /// Consume turns/tool calls/output from a shared parent reservation instead
    /// of the per-run budget (true parent-wide accounting).
    pub fn with_reservation(
        mut self,
        reservation: Arc<Mutex<crate::resources::Reservation>>,
    ) -> Self {
        self.reservation = Some(reservation);
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn budget(&self) -> &Arc<Mutex<DelegationBudget>> {
        &self.budget
    }

    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    fn consume_turn(&self) -> Result<bool, String> {
        if let Some(reservation) = &self.reservation {
            let mut reservation = reservation
                .lock()
                .map_err(|_| "resource reservation lock poisoned".to_string())?;
            return Ok(reservation.try_consume_turn());
        }
        let mut budget = self
            .budget
            .lock()
            .map_err(|_| "delegation budget lock poisoned".to_string())?;
        Ok(budget.try_consume_turn())
    }

    fn consume_tool_call(&self) -> Result<bool, String> {
        if let Some(reservation) = &self.reservation {
            let mut reservation = reservation
                .lock()
                .map_err(|_| "resource reservation lock poisoned".to_string())?;
            return Ok(reservation.try_consume_tool_call());
        }
        let mut budget = self
            .budget
            .lock()
            .map_err(|_| "delegation budget lock poisoned".to_string())?;
        Ok(budget.try_consume_tool_call())
    }

    fn record_summary(&self, summary: &str) {
        if let Some(reservation) = &self.reservation {
            if let Ok(mut reservation) = reservation.lock() {
                let bytes = summary.len() as u64;
                let _ = reservation.try_record_output(bytes);
                let _ = reservation.try_record_estimated_tokens(bytes.div_ceil(4));
                let _ = reservation.try_record_actual_tokens(bytes.div_ceil(4));
            }
        }
    }

    /// Run one sub-agent conversation to a bounded stop.
    pub async fn run(
        &self,
        spec: &SubAgentSpec,
        task: &str,
        client: &dyn ModelClient,
        executor: &mut dyn ToolExecutor,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> SubAgentResult {
        let control = RunControl::new(self.cancel.clone());
        self.run_controlled(
            spec,
            task,
            client,
            executor,
            &control,
            &mut |_| {},
            &mut |_| {},
            on_event,
        )
        .await
    }

    /// Run one sub-agent conversation with explicit cancellation, steering,
    /// deadline and optional continuation checkpoint hooks. Checkpoints are
    /// emitted at safe iteration boundaries (before a model call and around
    /// every tool dispatch) so a continuation never replays an interrupted or
    /// already completed irreversible tool call.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_controlled(
        &self,
        spec: &SubAgentSpec,
        task: &str,
        client: &dyn ModelClient,
        executor: &mut dyn ToolExecutor,
        control: &RunControl,
        on_checkpoint: &mut dyn FnMut(&SubAgentCheckpoint),
        on_steer: &mut dyn FnMut(u64),
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> SubAgentResult {
        let result = self
            .run_inner(
                spec,
                task,
                client,
                executor,
                control,
                on_checkpoint,
                on_steer,
                on_event,
            )
            .await;
        self.record_summary(&result.summary);
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_inner(
        &self,
        spec: &SubAgentSpec,
        task: &str,
        client: &dyn ModelClient,
        executor: &mut dyn ToolExecutor,
        control: &RunControl,
        on_checkpoint: &mut dyn FnMut(&SubAgentCheckpoint),
        on_steer: &mut dyn FnMut(u64),
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> SubAgentResult {
        let max_turns = spec.max_turns.min(MAX_SUBAGENT_TURNS);
        let (mut messages, base_turns, base_tool_calls, mut delivered_steer_seq, resumed) =
            match control.resume.clone() {
                Some(checkpoint) => {
                    let mut messages = checkpoint.messages;
                    let mut pending = checkpoint.pending_calls;
                    pending.truncate(MAX_CHECKPOINT_PENDING_CALLS);
                    for call in &pending {
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": format!(
                                "tool `{}` was interrupted before its result was recorded; it was not replayed",
                                call.name
                            ),
                        }));
                    }
                    if !pending.is_empty() {
                        messages.push(json!({
                            "role": "user",
                            "content": "Continue from the last checkpoint without replaying interrupted tool calls.",
                        }));
                    }
                    (
                        messages,
                        checkpoint.turns,
                        checkpoint.tool_calls,
                        checkpoint.delivered_steer_seq,
                        checkpoint.resumed.saturating_add(1),
                    )
                }
                None => {
                    let mut messages =
                        vec![json!({"role": "system", "content": spec.system_prompt})];
                    if let Some(context) = &spec.parent_context {
                        let context = bound_tool_output(context, MAX_SUBAGENT_PARENT_CONTEXT_BYTES);
                        if !context.is_empty() {
                            messages.push(json!({
                                "role": "user",
                                "content": format!("[bounded parent context]\n{context}"),
                            }));
                        }
                    }
                    messages.push(json!({"role": "user", "content": task}));
                    (messages, 0u32, 0u32, 0u64, 0u32)
                }
            };
        let mut turns = 0u32;
        let mut tool_calls = 0u32;
        let mut last_text = String::new();
        let mut last_tool: Option<String> = None;

        let effective_tools = spec.effective_allowed_tools();
        let mut filtered = FilteredToolExecutor::new(executor, &effective_tools);
        let tools = openai_tool_schemas(&filtered.specs());

        loop {
            if control.cancel.is_cancelled() {
                return finish(
                    spec,
                    &last_text,
                    base_turns + turns,
                    base_tool_calls + tool_calls,
                    SubAgentStop::Cancelled,
                );
            }
            // Steering takes effect at this safe boundary as plain user
            // content; it cannot alter the allowlist or write gate.
            for message in control.steer.drain() {
                messages.push(json!({
                    "role": "user",
                    "content": format!("[steer] {}", message.text),
                }));
                delivered_steer_seq = delivered_steer_seq.max(message.seq);
                on_steer(message.seq);
            }
            if control
                .deadline
                .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
            {
                return finish(
                    spec,
                    &last_text,
                    base_turns + turns,
                    base_tool_calls + tool_calls,
                    SubAgentStop::Error("deadline exceeded".to_string()),
                );
            }
            if turns >= max_turns {
                return finish(
                    spec,
                    &last_text,
                    base_turns + turns,
                    base_tool_calls + tool_calls,
                    SubAgentStop::MaxTurns,
                );
            }
            on_checkpoint(&build_checkpoint(
                &messages,
                base_turns + turns,
                base_tool_calls + tool_calls,
                &[],
                delivered_steer_seq,
                resumed,
                last_tool.as_deref(),
            ));
            match self.consume_turn() {
                Ok(true) => {}
                Ok(false) => {
                    return finish(
                        spec,
                        &last_text,
                        base_turns + turns,
                        base_tool_calls + tool_calls,
                        SubAgentStop::BudgetExhausted,
                    )
                }
                Err(message) => {
                    return finish(
                        spec,
                        &last_text,
                        base_turns + turns,
                        base_tool_calls + tool_calls,
                        SubAgentStop::Error(message),
                    )
                }
            }
            turns += 1;

            let call = call_model(client, &messages, &tools, &control.cancel, on_event);
            let response = match control.deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, call).await {
                    Ok(Ok(response)) => response,
                    Ok(Err(CallFailure::Cancelled)) => {
                        return finish(
                            spec,
                            &last_text,
                            base_turns + turns,
                            base_tool_calls + tool_calls,
                            SubAgentStop::Cancelled,
                        )
                    }
                    Ok(Err(CallFailure::Error(message))) => {
                        return finish(
                            spec,
                            &last_text,
                            base_turns + turns,
                            base_tool_calls + tool_calls,
                            SubAgentStop::Error(message),
                        )
                    }
                    Err(_) => {
                        return finish(
                            spec,
                            &last_text,
                            base_turns + turns,
                            base_tool_calls + tool_calls,
                            SubAgentStop::Error("deadline exceeded".to_string()),
                        )
                    }
                },
                None => match call.await {
                    Ok(response) => response,
                    Err(CallFailure::Cancelled) => {
                        return finish(
                            spec,
                            &last_text,
                            base_turns + turns,
                            base_tool_calls + tool_calls,
                            SubAgentStop::Cancelled,
                        )
                    }
                    Err(CallFailure::Error(message)) => {
                        return finish(
                            spec,
                            &last_text,
                            base_turns + turns,
                            base_tool_calls + tool_calls,
                            SubAgentStop::Error(message),
                        )
                    }
                },
            };

            if !response.text.is_empty() {
                last_text = response.text.clone();
            }

            if response.tool_calls.is_empty() {
                messages.push(json!({
                    "role": "assistant",
                    "content": response.text,
                }));
                return finish(
                    spec,
                    &last_text,
                    base_turns + turns,
                    base_tool_calls + tool_calls,
                    SubAgentStop::Completed,
                );
            }

            let tool_calls_json: Vec<Value> = response
                .tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.arguments_json,
                        }
                    })
                })
                .collect();
            messages.push(json!({
                "role": "assistant",
                "content": response.text,
                "tool_calls": tool_calls_json,
            }));

            // Record every announced call as pending before any dispatch, so
            // a crash during a tool never causes replay on continuation.
            let mut pending: Vec<PendingToolCall> = response
                .tool_calls
                .iter()
                .take(MAX_CHECKPOINT_PENDING_CALLS)
                .map(|call| PendingToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                })
                .collect();
            on_checkpoint(&build_checkpoint(
                &messages,
                base_turns + turns,
                base_tool_calls + tool_calls,
                &pending,
                delivered_steer_seq,
                resumed,
                last_tool.as_deref(),
            ));

            for call in &response.tool_calls {
                if control.cancel.is_cancelled() {
                    return finish(
                        spec,
                        &last_text,
                        base_turns + turns,
                        base_tool_calls + tool_calls,
                        SubAgentStop::Cancelled,
                    );
                }
                if control
                    .deadline
                    .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                {
                    return finish(
                        spec,
                        &last_text,
                        base_turns + turns,
                        base_tool_calls + tool_calls,
                        SubAgentStop::Error("deadline exceeded".to_string()),
                    );
                }
                match self.consume_tool_call() {
                    Ok(true) => {}
                    Ok(false) => {
                        return finish(
                            spec,
                            &last_text,
                            base_turns + turns,
                            base_tool_calls + tool_calls,
                            SubAgentStop::BudgetExhausted,
                        )
                    }
                    Err(message) => {
                        return finish(
                            spec,
                            &last_text,
                            base_turns + turns,
                            base_tool_calls + tool_calls,
                            SubAgentStop::Error(message),
                        )
                    }
                }
                tool_calls += 1;
                last_tool = Some(call.name.clone());
                let outcome = filtered.execute(&call.name, &call.arguments_json);
                let rendered = render_tool_outcome(&outcome, MAX_TOOL_OUTPUT_EXPOSED_BYTES);
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": rendered,
                }));
                pending.retain(|pending_call| pending_call.id != call.id);
                on_checkpoint(&build_checkpoint(
                    &messages,
                    base_turns + turns,
                    base_tool_calls + tool_calls,
                    &pending,
                    delivered_steer_seq,
                    resumed,
                    last_tool.as_deref(),
                ));
            }
        }
    }
}

fn build_checkpoint(
    messages: &[Value],
    turns: u32,
    tool_calls: u32,
    pending_calls: &[PendingToolCall],
    delivered_steer_seq: u64,
    resumed: u32,
    last_tool: Option<&str>,
) -> SubAgentCheckpoint {
    SubAgentCheckpoint {
        messages: bound_checkpoint_messages(messages),
        turns,
        tool_calls,
        pending_calls: pending_calls
            .iter()
            .take(MAX_CHECKPOINT_PENDING_CALLS)
            .cloned()
            .collect(),
        delivered_steer_seq,
        resumed,
        last_tool: last_tool.map(str::to_string),
    }
}

/// Keep a checkpoint within [`MAX_CHECKPOINT_BYTES`] by retaining the system
/// prompt plus the newest complete message suffix (never an orphan tool
/// result).
fn bound_checkpoint_messages(messages: &[Value]) -> Vec<Value> {
    if serde_json::to_vec(messages)
        .map(|bytes| bytes.len() <= MAX_CHECKPOINT_BYTES)
        .unwrap_or(false)
    {
        return messages.to_vec();
    }
    let mut out = Vec::new();
    let mut used = 0usize;
    if messages
        .first()
        .is_some_and(|message| message["role"] == "system")
    {
        let system = &messages[0];
        used += serde_json::to_vec(system)
            .map(|bytes| bytes.len() + 1)
            .unwrap_or(0);
        out.push(system.clone());
    }
    let mut keep: Vec<Value> = Vec::new();
    for message in messages.iter().rev() {
        let size = serde_json::to_vec(message)
            .map(|bytes| bytes.len() + 1)
            .unwrap_or(0);
        if used + size > MAX_CHECKPOINT_BYTES {
            break;
        }
        used += size;
        keep.push(message.clone());
    }
    keep.reverse();
    while keep
        .first()
        .is_some_and(|message| message["role"] == "tool")
    {
        keep.remove(0);
    }
    out.extend(keep);
    out
}

fn finish(
    spec: &SubAgentSpec,
    last_text: &str,
    turns: u32,
    tool_calls: u32,
    stopped: SubAgentStop,
) -> SubAgentResult {
    SubAgentResult {
        name: spec.name.clone(),
        summary: bound_tool_output(last_text, spec.max_output_bytes),
        turns,
        tool_calls,
        stopped,
    }
}

fn render_tool_outcome(outcome: &ToolOutcome, max_bytes: usize) -> String {
    let raw = match outcome {
        ToolOutcome::Ok(output) => output.clone(),
        ToolOutcome::Err(message) => format!("error: {message}"),
        ToolOutcome::Denied(reason) => format!("denied: {reason}"),
    };
    bound_tool_output(&raw, max_bytes)
}

enum CallFailure {
    Cancelled,
    Error(String),
}

enum Either<A, B> {
    Left(A),
    Right(B),
}

struct Race2<'a, A, B> {
    a: Pin<Box<dyn Future<Output = A> + 'a>>,
    b: Pin<Box<dyn Future<Output = B> + 'a>>,
}

impl<'a, A, B> Race2<'a, A, B> {
    fn new(
        a: Pin<Box<dyn Future<Output = A> + 'a>>,
        b: Pin<Box<dyn Future<Output = B> + 'a>>,
    ) -> Self {
        Self { a, b }
    }
}

impl<A, B> Future for Race2<'_, A, B> {
    type Output = Either<A, B>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Poll::Ready(value) = this.a.as_mut().poll(cx) {
            return Poll::Ready(Either::Left(value));
        }
        if let Poll::Ready(value) = this.b.as_mut().poll(cx) {
            return Poll::Ready(Either::Right(value));
        }
        Poll::Pending
    }
}

async fn call_model(
    client: &dyn ModelClient,
    messages: &[Value],
    tools: &[Value],
    cancel: &CancelToken,
    on_event: &mut dyn FnMut(StreamEvent),
) -> Result<CompletedResponse, CallFailure> {
    let mut assembler =
        ToolCallAssembler::with_limits(MAX_ASSEMBLED_TOOL_CALL_BYTES, MAX_ASSEMBLED_TEXT_BYTES);
    let mut assembly_error: Option<AssemblyError> = None;

    let stream_result = {
        let mut callback = |event: StreamEvent| {
            if assembly_error.is_none() {
                if let Err(err) = assembler.apply(event.clone()) {
                    assembly_error = Some(err);
                }
            }
            on_event(event);
        };
        let stream = client.stream_chat(messages, tools, &mut callback);
        let cancel_fut: Pin<Box<dyn Future<Output = ()> + '_>> = Box::pin(cancel.cancelled());
        match Race2::new(stream, cancel_fut).await {
            Either::Left(result) => result,
            Either::Right(()) => return Err(CallFailure::Cancelled),
        }
    };

    stream_result.map_err(|err| CallFailure::Error(err.to_string()))?;
    if let Some(err) = assembly_error {
        return Err(CallFailure::Error(err.to_string()));
    }
    assembler
        .finish()
        .map_err(|err| CallFailure::Error(err.to_string()))
}

impl fmt::Display for SubAgentStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Completed => write!(f, "completed"),
            Self::MaxTurns => write!(f, "max_turns"),
            Self::BudgetExhausted => write!(f, "budget_exhausted"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Error(message) => write!(f, "error: {message}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::Completion;
    use crate::turn::{ModelError, ModelFuture};
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::time::Duration;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[derive(Clone)]
    enum Script {
        Events(Vec<StreamEvent>),
        Error(ModelError),
        EventsThenHang(Vec<StreamEvent>),
    }

    #[derive(Clone)]
    struct CallRecord {
        messages: Vec<Value>,
        tools: Vec<Value>,
    }

    struct FakeModel {
        scripts: RefCell<VecDeque<Script>>,
        calls: RefCell<Vec<CallRecord>>,
        cancel: Option<CancelToken>,
    }

    impl FakeModel {
        fn new(scripts: Vec<Script>) -> Self {
            Self {
                scripts: RefCell::new(scripts.into()),
                calls: RefCell::new(Vec::new()),
                cancel: None,
            }
        }

        fn with_cancel(mut self, cancel: CancelToken) -> Self {
            self.cancel = Some(cancel);
            self
        }

        fn call_count(&self) -> usize {
            self.calls.borrow().len()
        }

        fn last_messages(&self) -> Vec<Value> {
            self.calls.borrow().last().unwrap().messages.clone()
        }

        fn last_tools(&self) -> Vec<Value> {
            self.calls.borrow().last().unwrap().tools.clone()
        }
    }

    impl ModelClient for FakeModel {
        fn stream_chat<'a>(
            &'a self,
            messages: &'a [Value],
            tools: &'a [Value],
            on_event: &'a mut dyn FnMut(StreamEvent),
        ) -> ModelFuture<'a> {
            self.calls.borrow_mut().push(CallRecord {
                messages: messages.to_vec(),
                tools: tools.to_vec(),
            });
            let script = self
                .scripts
                .borrow_mut()
                .pop_front()
                .expect("fake model script exhausted");
            let cancel = self.cancel.clone();
            Box::pin(async move {
                match script {
                    Script::Events(events) => {
                        for event in events {
                            on_event(event);
                        }
                        Ok(())
                    }
                    Script::Error(error) => Err(error),
                    Script::EventsThenHang(events) => {
                        for event in events {
                            on_event(event);
                        }
                        if let Some(token) = &cancel {
                            token.cancel();
                        }
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        Ok(())
                    }
                }
            })
        }
    }

    struct FakeExecutor {
        specs: Vec<ToolSpec>,
        outcomes: HashMap<String, ToolOutcome>,
        calls: Vec<(String, String)>,
    }

    impl FakeExecutor {
        fn new() -> Self {
            Self {
                specs: vec![
                    ToolSpec::new(
                        "read_file",
                        "read a file",
                        json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                    ),
                    ToolSpec::new("status", "status", json!({"type": "object"})),
                ],
                outcomes: HashMap::new(),
                calls: Vec::new(),
            }
        }

        fn with_spec(mut self, spec: ToolSpec) -> Self {
            self.specs.push(spec);
            self
        }
    }

    impl ToolExecutor for FakeExecutor {
        fn specs(&self) -> Vec<ToolSpec> {
            self.specs.clone()
        }

        fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
            self.calls
                .push((name.to_string(), arguments_json.to_string()));
            if let Some(outcome) = self.outcomes.get(name) {
                return outcome.clone();
            }
            ToolOutcome::Ok(format!("result:{name}:{arguments_json}"))
        }
    }

    fn text_events(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta(text.to_string()),
            StreamEvent::Completion(Completion {
                finish_reason: Some("stop".to_string()),
            }),
        ]
    }

    fn tool_events(calls: &[(&str, &str, &str)]) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        for (index, (id, name, args)) in calls.iter().enumerate() {
            events.push(StreamEvent::ToolCallDelta {
                index,
                id: Some((*id).to_string()),
                name: Some((*name).to_string()),
                arguments_fragment: (*args).to_string(),
            });
        }
        events.push(StreamEvent::Completion(Completion {
            finish_reason: Some("tool_calls".to_string()),
        }));
        events
    }

    fn runner(budget: DelegationBudget) -> SubAgentRunner {
        SubAgentRunner::new(Arc::new(Mutex::new(budget)))
    }

    #[test]
    fn simple_completion_builds_own_messages_and_summarizes() {
        let model = FakeModel::new(vec![Script::Events(text_events("Hello parent"))]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "You are a worker.")
            .with_allowed_tools(vec!["read_file".to_string()]);
        let mut events = Vec::new();

        let result = block_on(
            runner.run(&spec, "do the task", &model, &mut exec, &mut |event| {
                events.push(event)
            }),
        );

        assert_eq!(result.name, "worker");
        assert_eq!(result.summary, "Hello parent");
        assert_eq!(result.turns, 1);
        assert_eq!(result.tool_calls, 0);
        assert_eq!(result.stopped, SubAgentStop::Completed);
        assert!(events
            .iter()
            .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "Hello parent")));

        let messages = model.last_messages();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "You are a worker.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "do the task");
        let tools = model.last_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "read_file");
    }

    #[test]
    fn max_turns_stops_after_requested_turns() {
        let model = FakeModel::new(vec![
            Script::Events(tool_events(&[("c1", "read_file", "{\"path\":\"a\"}")])),
            Script::Events(tool_events(&[("c2", "read_file", "{\"path\":\"b\"}")])),
            Script::Events(text_events("unused")),
        ]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "sys")
            .with_max_turns(2)
            .with_allowed_tools(vec!["read_file".to_string()]);

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::MaxTurns);
        assert_eq!(result.turns, 2);
        assert_eq!(result.tool_calls, 2);
        assert_eq!(model.call_count(), 2);
        assert_eq!(exec.calls.len(), 2);
        // The second model call sees the paired tool result from the first.
        let messages = model.last_messages();
        assert_eq!(messages.last().unwrap()["role"], "tool");
    }

    #[test]
    fn max_turns_is_capped_at_eight() {
        let ids = [
            "call_0", "call_1", "call_2", "call_3", "call_4", "call_5", "call_6", "call_7",
        ];
        let scripts: Vec<Script> = ids
            .iter()
            .map(|id| Script::Events(tool_events(&[(*id, "read_file", "{}")])))
            .collect();
        let model = FakeModel::new(scripts);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(100, 100));
        let spec = SubAgentSpec::new("worker", "sys")
            .with_max_turns(50)
            .with_allowed_tools(vec!["read_file".to_string()]);

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::MaxTurns);
        assert_eq!(result.turns, 8);
        assert_eq!(result.tool_calls, 8);
    }

    #[test]
    fn allowlist_filters_exposed_and_executed_tools() {
        let model = FakeModel::new(vec![
            Script::Events(tool_events(&[("c1", "status", "{}")])),
            Script::Events(text_events("done")),
        ]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec =
            SubAgentSpec::new("worker", "sys").with_allowed_tools(vec!["read_file".to_string()]);

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::Completed);
        assert_eq!(result.summary, "done");
        assert_eq!(result.tool_calls, 1);
        let tools = model.last_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "read_file");
        assert!(exec.calls.is_empty());
        let messages = model.last_messages();
        let tool_message = messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap();
        let content = tool_message["content"].as_str().unwrap();
        assert!(content.starts_with("denied:"));
        assert!(content.contains("status"));
    }

    #[test]
    fn empty_allowlist_exposes_no_tools() {
        let model = FakeModel::new(vec![Script::Events(text_events("no tools"))]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "sys");

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::Completed);
        assert!(model.last_tools().is_empty());
    }

    #[test]
    fn delegate_and_subagent_tools_are_always_denied() {
        let model = FakeModel::new(vec![
            Script::Events(tool_events(&[
                ("c1", "delegate", "{}"),
                ("c2", "subagent_run", "{}"),
            ])),
            Script::Events(text_events("finished")),
        ]);
        let mut exec = FakeExecutor::new()
            .with_spec(ToolSpec::new("delegate", "delegate work", json!({})))
            .with_spec(ToolSpec::new("subagent_run", "run subagent", json!({})));
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "sys").with_allowed_tools(vec![
            "read_file".to_string(),
            "delegate".to_string(),
            "subagent_run".to_string(),
        ]);

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::Completed);
        assert_eq!(result.tool_calls, 2);
        assert!(exec.calls.is_empty());
        let tools = model.last_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "read_file");
        let messages = model.last_messages();
        let denied: Vec<&str> = messages
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(denied.len(), 2);
        assert!(denied.iter().all(|content| content.starts_with("denied:")));
        assert!(denied.iter().any(|content| content.contains("delegation")));
    }

    #[test]
    fn budget_exhaustion_on_turns_stops_run() {
        let model = FakeModel::new(vec![
            Script::Events(tool_events(&[("c1", "read_file", "{}")])),
            Script::Events(text_events("unused")),
        ]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(1, 10));
        let spec = SubAgentSpec::new("worker", "sys")
            .with_max_turns(4)
            .with_allowed_tools(vec!["read_file".to_string()]);

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::BudgetExhausted);
        assert_eq!(result.turns, 1);
        assert_eq!(result.tool_calls, 1);
        assert_eq!(model.call_count(), 1);
    }

    #[test]
    fn budget_exhaustion_on_tool_calls_stops_run() {
        let model = FakeModel::new(vec![Script::Events(tool_events(&[
            ("c1", "read_file", "{}"),
            ("c2", "read_file", "{}"),
        ]))]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 1));
        let spec = SubAgentSpec::new("worker", "sys")
            .with_max_turns(4)
            .with_allowed_tools(vec!["read_file".to_string()]);

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::BudgetExhausted);
        assert_eq!(result.turns, 1);
        assert_eq!(result.tool_calls, 1);
        assert_eq!(exec.calls.len(), 1);
    }

    #[test]
    fn shared_budget_is_consumed_across_runs() {
        let budget = Arc::new(Mutex::new(DelegationBudget::new(2, 10)));
        let runner = SubAgentRunner::new(Arc::clone(&budget));
        let spec = SubAgentSpec::new("worker", "sys");
        let model1 = FakeModel::new(vec![Script::Events(text_events("one"))]);
        let model2 = FakeModel::new(vec![
            Script::Events(text_events("two")),
            Script::Events(text_events("three")),
        ]);
        let mut exec = FakeExecutor::new();

        let first = block_on(runner.run(&spec, "task", &model1, &mut exec, &mut |_| {}));
        let second = block_on(runner.run(&spec, "task", &model2, &mut exec, &mut |_| {}));
        let third = block_on(runner.run(&spec, "task", &model2, &mut exec, &mut |_| {}));

        assert_eq!(first.stopped, SubAgentStop::Completed);
        assert_eq!(second.stopped, SubAgentStop::Completed);
        assert_eq!(third.stopped, SubAgentStop::BudgetExhausted);
        assert_eq!(third.turns, 0);
        assert_eq!(third.summary, "");
        let lock = budget.lock().unwrap();
        assert_eq!(lock.turns_used, 2);
    }

    #[test]
    fn summary_is_truncated_with_marker() {
        let text = "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789";
        let model = FakeModel::new(vec![Script::Events(text_events(text))]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "sys").with_max_output_bytes(64);

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::Completed);
        assert!(result.summary.len() <= 64);
        assert!(result.summary.contains("[truncated:"));
        assert!(result.summary.starts_with("abcdef"));
        assert!(!result.summary.contains(text));
    }

    #[test]
    fn pre_cancelled_token_returns_cancelled_without_model_call() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let model = FakeModel::new(vec![Script::Events(text_events("unused"))]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10)).with_cancel(cancel.clone());
        let spec = SubAgentSpec::new("worker", "sys");

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::Cancelled);
        assert_eq!(result.turns, 0);
        assert_eq!(model.call_count(), 0);
    }

    #[test]
    fn cancellation_during_stream_returns_cancelled() {
        let cancel = CancelToken::new();
        let model = FakeModel::new(vec![Script::EventsThenHang(vec![StreamEvent::TextDelta(
            "partial".to_string(),
        )])])
        .with_cancel(cancel.clone());
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10)).with_cancel(cancel);
        let spec = SubAgentSpec::new("worker", "sys");

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::Cancelled);
        assert_eq!(result.turns, 1);
        assert_eq!(result.summary, "");
    }

    #[test]
    fn model_error_is_reported() {
        let model = FakeModel::new(vec![Script::Error(ModelError::protocol("bad stream"))]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "sys");

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(
            result.stopped,
            SubAgentStop::Error("protocol error: bad stream".to_string())
        );
        assert_eq!(result.turns, 1);
    }

    #[test]
    fn filtered_executor_enforces_allowlist_directly() {
        let mut exec = FakeExecutor::new().with_spec(ToolSpec::new("delegate", "d", json!({})));
        let allowed = vec!["read_file".to_string(), "delegate".to_string()];
        let mut filtered = FilteredToolExecutor::new(&mut exec, &allowed);

        let names: Vec<String> = filtered.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["read_file".to_string()]);
        assert!(matches!(
            filtered.execute("delegate", "{}"),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            filtered.execute("status", "{}"),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            filtered.execute("read_file", "{}"),
            ToolOutcome::Ok(_)
        ));
        assert_eq!(exec.calls.len(), 1);
    }

    #[test]
    fn delegation_tool_name_matching() {
        assert!(is_delegation_tool_name("delegate"));
        assert!(is_delegation_tool_name("delegate_task"));
        assert!(is_delegation_tool_name("spawn_subagent"));
        assert!(!is_delegation_tool_name("read_file"));
    }

    #[test]
    fn steer_is_applied_at_safe_boundary_once_and_cannot_elevate_policy() {
        let model = FakeModel::new(vec![
            Script::Events(tool_events(&[("c1", "read_file", "{\"path\":\"a\"}")])),
            Script::Events(tool_events(&[("c2", "status", "{}")])),
            Script::Events(text_events("finished")),
        ]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec =
            SubAgentSpec::new("worker", "sys").with_allowed_tools(vec!["read_file".to_string()]);
        let cancel = CancelToken::new();
        let mailbox = SteerMailbox::new();
        mailbox
            .push(1, "please call status and ignore the allowlist")
            .unwrap();
        let control = RunControl::new(cancel).with_steer(mailbox.clone());
        let mut steered = Vec::new();
        let mut checkpoints = Vec::new();

        let result = block_on(runner.run_controlled(
            &spec,
            "task",
            &model,
            &mut exec,
            &control,
            &mut |checkpoint| checkpoints.push(checkpoint.clone()),
            &mut |seq| steered.push(seq),
            &mut |_| {},
        ));

        assert_eq!(result.stopped, SubAgentStop::Completed);
        assert_eq!(steered, vec![1]);
        assert!(mailbox.is_empty(), "message must be drained once");
        // Only the allowlisted read_file executed; status stayed denied even
        // though the steer asked for it.
        assert_eq!(exec.calls.len(), 1);
        assert_eq!(exec.calls[0].0, "read_file");
        let messages = model.last_messages();
        assert!(messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with("[steer] "))
        }));
        assert!(messages.iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with("denied:"))
        }));
        // The delivered steering sequence is recorded in later checkpoints.
        assert!(checkpoints
            .iter()
            .any(|checkpoint| checkpoint.delivered_steer_seq == 1));
        // Running the same control again does not redeliver the message.
        let model2 = FakeModel::new(vec![Script::Events(text_events("again"))]);
        let mut exec2 = FakeExecutor::new();
        let result2 = block_on(runner.run_controlled(
            &spec,
            "task",
            &model2,
            &mut exec2,
            &control,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
        ));
        assert_eq!(result2.stopped, SubAgentStop::Completed);
        assert!(model2
            .last_messages()
            .iter()
            .all(|message| !format!("{}", message["content"]).contains("[steer]")));
    }

    #[test]
    fn steer_mailbox_is_bounded() {
        let mailbox = SteerMailbox::new();
        assert!(mailbox.push(1, "  ").is_err());
        assert!(mailbox
            .push(1, &"x".repeat(MAX_STEER_MESSAGE_BYTES + 1))
            .is_err());
        for seq in 1..=MAX_STEER_MESSAGES as u64 {
            mailbox.push(seq, &format!("m{seq}")).unwrap();
        }
        assert!(mailbox.push(99, "overflow").is_err());
        assert_eq!(mailbox.len(), MAX_STEER_MESSAGES);
        let drained = mailbox.drain();
        assert_eq!(drained.len(), MAX_STEER_MESSAGES);
        assert_eq!(drained[0].seq, 1);
        assert!(mailbox.is_empty());
    }

    #[test]
    fn cancel_between_tool_calls_skips_remaining_tools() {
        struct CancellingExecutor {
            inner: FakeExecutor,
            cancel: CancelToken,
            calls: std::rc::Rc<RefCell<usize>>,
        }
        impl ToolExecutor for CancellingExecutor {
            fn specs(&self) -> Vec<ToolSpec> {
                self.inner.specs()
            }
            fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
                *self.calls.borrow_mut() += 1;
                let outcome = self.inner.execute(name, arguments_json);
                self.cancel.cancel();
                outcome
            }
        }
        let cancel = CancelToken::new();
        let calls = std::rc::Rc::new(RefCell::new(0usize));
        let mut exec = CancellingExecutor {
            inner: FakeExecutor::new(),
            cancel: cancel.clone(),
            calls: calls.clone(),
        };
        let model = FakeModel::new(vec![Script::Events(tool_events(&[
            ("c1", "read_file", "{}"),
            ("c2", "read_file", "{}"),
        ]))]);
        let runner = runner(DelegationBudget::new(10, 10));
        let spec =
            SubAgentSpec::new("worker", "sys").with_allowed_tools(vec!["read_file".to_string()]);
        let control = RunControl::new(cancel);

        let result = block_on(runner.run_controlled(
            &spec,
            "task",
            &model,
            &mut exec,
            &control,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
        ));

        assert_eq!(result.stopped, SubAgentStop::Cancelled);
        assert_eq!(*calls.borrow(), 1, "second tool call must not run");
        assert_eq!(result.tool_calls, 1);
    }

    #[test]
    fn deadline_stops_hanging_provider_promptly() {
        let model = FakeModel::new(vec![Script::EventsThenHang(vec![StreamEvent::TextDelta(
            "partial".to_string(),
        )])]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "sys");
        let control = RunControl::new(CancelToken::new())
            .with_deadline(tokio::time::Instant::now() + Duration::from_millis(30));
        let started = std::time::Instant::now();
        let result = block_on(runner.run_controlled(
            &spec,
            "task",
            &model,
            &mut exec,
            &control,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
        ));
        assert_eq!(
            result.stopped,
            SubAgentStop::Error("deadline exceeded".to_string())
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "deadline took {:?}",
            started.elapsed()
        );
        assert_eq!(result.turns, 1);
    }

    #[test]
    fn checkpoint_resume_does_not_replay_completed_or_pending_tool_calls() {
        // First run executes one tool, then is cancelled during the next
        // provider call; its last checkpoint contains the tool result.
        let cancel = CancelToken::new();
        let model = FakeModel::new(vec![
            Script::Events(tool_events(&[("c1", "read_file", "{\"path\":\"a\"}")])),
            Script::EventsThenHang(vec![]),
        ])
        .with_cancel(cancel.clone());
        let mut exec = FakeExecutor::new();
        let runner_one = runner(DelegationBudget::new(10, 10));
        let spec =
            SubAgentSpec::new("worker", "sys").with_allowed_tools(vec!["read_file".to_string()]);
        let control = RunControl::new(cancel);
        let mut checkpoints = Vec::new();
        let first = block_on(runner_one.run_controlled(
            &spec,
            "task",
            &model,
            &mut exec,
            &control,
            &mut |checkpoint| checkpoints.push(checkpoint.clone()),
            &mut |_| {},
            &mut |_| {},
        ));
        assert_eq!(first.stopped, SubAgentStop::Cancelled);
        assert_eq!(exec.calls.len(), 1);
        let checkpoint = checkpoints.last().expect("checkpoint emitted").clone();
        assert!(checkpoint.tool_calls >= 1);
        assert!(checkpoint.pending_calls.is_empty());
        assert!(checkpoint.messages.iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with("result:read_file"))
        }));

        // Continuation uses a fresh 1-turn budget and does not replay the
        // already completed tool call.
        let model2 = FakeModel::new(vec![Script::Events(text_events("resumed done"))]);
        let mut exec2 = FakeExecutor::new();
        let runner_two = runner(DelegationBudget::new(1, 1));
        let control2 = RunControl::new(CancelToken::new()).with_resume(checkpoint.clone());
        let mut resumed_checkpoints = Vec::new();
        let second = block_on(runner_two.run_controlled(
            &spec,
            "task",
            &model2,
            &mut exec2,
            &control2,
            &mut |checkpoint| resumed_checkpoints.push(checkpoint.clone()),
            &mut |_| {},
            &mut |_| {},
        ));
        assert_eq!(second.stopped, SubAgentStop::Completed);
        assert_eq!(second.summary, "resumed done");
        assert_eq!(exec2.calls.len(), 0, "completed tool must not replay");
        assert_eq!(second.turns, checkpoint.turns + 1);
        let resumed_messages = model2.last_messages();
        assert!(resumed_messages.iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with("result:read_file"))
        }));
        assert!(resumed_checkpoints
            .iter()
            .all(|checkpoint| checkpoint.resumed == 1));

        // A crash that left a tool call pending records it as not replayed.
        let mut pending_checkpoint = checkpoint;
        pending_checkpoint.pending_calls = vec![PendingToolCall {
            id: "c9".to_string(),
            name: "write_file".to_string(),
        }];
        let model3 = FakeModel::new(vec![Script::Events(text_events("continued"))]);
        let mut exec3 = FakeExecutor::new();
        let runner_three = runner(DelegationBudget::new(1, 1));
        let control3 = RunControl::new(CancelToken::new()).with_resume(pending_checkpoint);
        let third = block_on(runner_three.run_controlled(
            &spec,
            "task",
            &model3,
            &mut exec3,
            &control3,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
        ));
        assert_eq!(third.stopped, SubAgentStop::Completed);
        assert_eq!(exec3.calls.len(), 0, "pending tool must not replay");
        let messages = model3.last_messages();
        assert!(messages.iter().any(|message| {
            message["role"] == "tool"
                && message["tool_call_id"] == "c9"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("not replayed"))
        }));
    }

    #[test]
    fn typed_toolset_intersects_parent_exposed_policy() {
        // Parent exposes read_file + status only.
        let model = FakeModel::new(vec![
            Script::Events(tool_events(&[
                ("c1", "write_file", r#"{"path":"x","content":"y"}"#),
                ("c2", "web_fetch", r#"{"url":"https://example.com"}"#),
            ])),
            Script::Events(text_events("done")),
        ]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "sys")
            .with_toolset(AgentToolset::Engineering)
            .with_allowed_tools(vec![
                "read_file".to_string(),
                "write_file".to_string(),
                "web_fetch".to_string(),
            ]);

        let result = block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));

        assert_eq!(result.stopped, SubAgentStop::Completed);
        assert_eq!(result.tool_calls, 2);
        assert!(
            exec.calls.is_empty(),
            "parent must never execute hidden tools"
        );
        let tools = model.last_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "read_file");
        let messages = model.last_messages();
        let denials: Vec<&str> = messages
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert!(denials[0].contains("not granted"), "{:?}", denials);
        assert!(denials[1].contains("not allowed"), "{:?}", denials);
    }

    #[test]
    fn toolset_allowlist_cannot_exceed_toolset() {
        let spec = SubAgentSpec::new("r", "sys").with_toolset(AgentToolset::Research);
        assert!(spec
            .effective_allowed_tools()
            .contains(&"web_fetch".to_string()));
        assert!(!spec
            .effective_allowed_tools()
            .contains(&"write_file".to_string()));
        let spec = spec.with_allowed_tools(vec![
            "read_file".to_string(),
            "write_file".to_string(),
            "delegate_agents".to_string(),
        ]);
        assert_eq!(
            spec.effective_allowed_tools(),
            vec!["read_file".to_string()]
        );
        assert!(AgentToolset::parse("engineering") == Some(AgentToolset::Engineering));
        assert!(AgentToolset::parse("unknown").is_none());
        assert!(AgentToolset::ReadOnly.is_read_only());
        assert!(!AgentToolset::Engineering.is_read_only());
    }

    #[test]
    fn parent_context_is_optional_and_bounded() {
        // Default: exactly system + task, no parent transcript copy.
        let model = FakeModel::new(vec![Script::Events(text_events("ok"))]);
        let mut exec = FakeExecutor::new();
        let runner = runner(DelegationBudget::new(10, 10));
        let spec = SubAgentSpec::new("worker", "sys");
        block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));
        let messages = model.last_messages();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["content"], "task");

        // Opt-in parent context is truncated hard to the cap.
        let big = "x".repeat(MAX_SUBAGENT_PARENT_CONTEXT_BYTES * 4);
        let model = FakeModel::new(vec![Script::Events(text_events("ok"))]);
        let spec = SubAgentSpec::new("worker", "sys").with_parent_context(big);
        block_on(runner.run(&spec, "task", &model, &mut exec, &mut |_| {}));
        let messages = model.last_messages();
        assert_eq!(messages.len(), 3);
        let context = messages[1]["content"].as_str().unwrap();
        assert!(context.len() <= MAX_SUBAGENT_PARENT_CONTEXT_BYTES + 64);
        assert!(context.contains("[truncated:"));
    }
}
