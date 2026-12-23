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

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ApprovalRoute {
    /// No privileged approvals: mutating tools are denied (read-only default).
    #[default]
    Denied,
    /// Forward approvals to the owner broker with exact action binding.
    Owner,
}

/// Static description of a delegated sub-agent.
#[derive(Debug, Clone, PartialEq, Eq)]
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
        let result = self.run_inner(spec, task, client, executor, on_event).await;
        self.record_summary(&result.summary);
        result
    }

    async fn run_inner(
        &self,
        spec: &SubAgentSpec,
        task: &str,
        client: &dyn ModelClient,
        executor: &mut dyn ToolExecutor,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> SubAgentResult {
        let max_turns = spec.max_turns.min(MAX_SUBAGENT_TURNS);
        let mut turns = 0u32;
        let mut tool_calls = 0u32;
        let mut last_text = String::new();
        let mut messages = vec![json!({"role": "system", "content": spec.system_prompt})];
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

        let effective_tools = spec.effective_allowed_tools();
        let mut filtered = FilteredToolExecutor::new(executor, &effective_tools);
        let tools = openai_tool_schemas(&filtered.specs());

        loop {
            if self.cancel.is_cancelled() {
                return finish(spec, &last_text, turns, tool_calls, SubAgentStop::Cancelled);
            }
            if turns >= max_turns {
                return finish(spec, &last_text, turns, tool_calls, SubAgentStop::MaxTurns);
            }
            match self.consume_turn() {
                Ok(true) => {}
                Ok(false) => {
                    return finish(
                        spec,
                        &last_text,
                        turns,
                        tool_calls,
                        SubAgentStop::BudgetExhausted,
                    )
                }
                Err(message) => {
                    return finish(
                        spec,
                        &last_text,
                        turns,
                        tool_calls,
                        SubAgentStop::Error(message),
                    )
                }
            }
            turns += 1;

            let response = match call_model(client, &messages, &tools, &self.cancel, on_event).await
            {
                Ok(response) => response,
                Err(CallFailure::Cancelled) => {
                    return finish(spec, &last_text, turns, tool_calls, SubAgentStop::Cancelled)
                }
                Err(CallFailure::Error(message)) => {
                    return finish(
                        spec,
                        &last_text,
                        turns,
                        tool_calls,
                        SubAgentStop::Error(message),
                    )
                }
            };

            if !response.text.is_empty() {
                last_text = response.text.clone();
            }

            if response.tool_calls.is_empty() {
                messages.push(json!({
                    "role": "assistant",
                    "content": response.text,
                }));
                return finish(spec, &last_text, turns, tool_calls, SubAgentStop::Completed);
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

            for call in &response.tool_calls {
                if self.cancel.is_cancelled() {
                    return finish(spec, &last_text, turns, tool_calls, SubAgentStop::Cancelled);
                }
                match self.consume_tool_call() {
                    Ok(true) => {}
                    Ok(false) => {
                        return finish(
                            spec,
                            &last_text,
                            turns,
                            tool_calls,
                            SubAgentStop::BudgetExhausted,
                        )
                    }
                    Err(message) => {
                        return finish(
                            spec,
                            &last_text,
                            turns,
                            tool_calls,
                            SubAgentStop::Error(message),
                        )
                    }
                }
                tool_calls += 1;
                let outcome = filtered.execute(&call.name, &call.arguments_json);
                let rendered = render_tool_outcome(&outcome, MAX_TOOL_OUTPUT_EXPOSED_BYTES);
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": rendered,
                }));
            }
        }
    }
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
