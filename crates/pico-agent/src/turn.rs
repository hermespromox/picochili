//! Full async turn runner for the PicoChili turn protocol (spec section 3).
//!
//! The runner is provider-neutral and testable without any network: it talks
//! to an injected [`ModelClient`] and an injected [`ToolExecutor`]. It owns the
//! turn loop, tool-call assembly hand-off, tool/result pairing, retry policy,
//! cancellation, repeated-call detection and byte limits.
//!
//! ## Turn loop
//!
//! 1. Append the user message to the OpenAI-style conversation.
//! 2. Stream one model response (raced against cancellation and the turn
//!    deadline). Transient failures before any visible output or tool dispatch
//!    are retried at most twice with bounded backoff.
//! 3. Assemble tool calls from the stream. Partial or invalid JSON is never
//!    accepted (see [`crate::stream::ToolCallAssembler`]).
//! 4. Enforce the 8-round / 16-call budget and execute accepted calls in
//!    provider order, supplying exactly one result for every accepted call,
//!    including denials, errors and calls cancelled before dispatch.
//! 5. Stop after three consecutive identical call/result pairs.
//! 6. Repeat until the model returns text without tool calls or a terminal
//!    budget/limit/error condition is reached.
//!
//! Each turn ends exactly once with one of the contract terminal strings:
//! `completed`, `cancelled`, `failed`, `budget_exhausted` or `interrupted`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::repeat::{RepeatDecision, RepeatDetector};
use crate::stream::{
    AssemblyError, CompletedResponse, StreamEvent, ToolCallAssembler, MAX_ASSEMBLED_TOOL_CALL_BYTES,
};
use crate::tool_calls::{ToolLimits, ToolOutcome, ToolTurn, TurnError};

/// Exposed tool output byte cap per result (spec section 2).
pub const MAX_TOOL_OUTPUT_EXPOSED_BYTES: usize = 16 * 1024;
/// Maximum serialized tool arguments accepted before dispatch.
pub const MAX_TOOL_ARGUMENT_BYTES: usize = 16 * 1024;
/// Maximum user input accepted for a turn.
pub const MAX_USER_INPUT_BYTES: usize = 16 * 1024;
/// Whole-turn deadline (spec section 2).
pub const DEFAULT_TURN_DEADLINE: Duration = Duration::from_secs(180);
/// Maximum automatic retries for eligible transient failures.
pub const MAX_MODEL_RETRIES: u8 = 2;
/// Maximum steering messages injected into one turn.
pub const MAX_STEER_INJECTIONS_PER_TURN: usize = 4;
/// Maximum characters injected from one steering message.
pub const MAX_STEER_MESSAGE_CHARS: usize = 2048;
/// Base retry backoff.
pub const RETRY_BASE_DELAY: Duration = Duration::from_millis(25);

/// Terminal status strings used by [`TurnOutcome::terminal`].
pub mod terminal {
    pub const COMPLETED: &str = "completed";
    pub const CANCELLED: &str = "cancelled";
    pub const FAILED: &str = "failed";
    pub const BUDGET_EXHAUSTED: &str = "budget_exhausted";
    pub const INTERRUPTED: &str = "interrupted";
}

/// Neutral tool specification exposed to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// Synchronous tool executor injected into the runner.
///
/// `specs` returns the tools allowed for this turn in OpenAI-neutral form.
/// `execute` runs one already-validated call and must return a result for it;
/// denials are outcomes, not omissions.
pub trait ToolExecutor {
    fn specs(&self) -> Vec<ToolSpec>;
    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome;
}

/// Convert neutral tool specs to OpenAI Chat Completions tool objects.
pub fn openai_tool_schemas(specs: &[ToolSpec]) -> Vec<Value> {
    specs
        .iter()
        .map(|spec| {
            json!({
                "type": "function",
                "function": {
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": spec.parameters,
                }
            })
        })
        .collect()
}

/// Collector for model stream events (public contract marker + helper).
#[derive(Debug, Default, Clone)]
pub struct ModelEventSink {
    events: Vec<StreamEvent>,
}

impl ModelEventSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, event: StreamEvent) {
        self.events.push(event);
    }

    pub fn events(&self) -> &[StreamEvent] {
        &self.events
    }

    pub fn into_events(self) -> Vec<StreamEvent> {
        self.events
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// Model client errors. Only [`ModelError::Transient`] is retry-eligible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelError {
    Transient {
        message: String,
        retry_after: Option<Duration>,
    },
    Auth(String),
    Protocol(String),
}

impl ModelError {
    pub fn transient(message: impl Into<String>) -> Self {
        Self::Transient {
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn transient_with_retry_after(message: impl Into<String>, retry_after: Duration) -> Self {
        Self::Transient {
            message: message.into(),
            retry_after: Some(retry_after),
        }
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::Auth(message.into())
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol(message.into())
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Transient { .. } => "transient",
            Self::Auth(_) => "auth",
            Self::Protocol(_) => "protocol",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Transient { message, .. } => message,
            Self::Auth(message) | Self::Protocol(message) => message,
        }
    }

    pub fn is_retry_eligible(&self) -> bool {
        matches!(self, Self::Transient { .. })
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} error: {}", self.kind_str(), self.message())
    }
}

impl std::error::Error for ModelError {}

/// Boxed future type used to keep [`ModelClient`] object-safe.
pub type ModelFuture<'a> = Pin<Box<dyn Future<Output = Result<(), ModelError>> + 'a>>;

/// Provider-neutral streaming client. Implementations map provider chunks to
/// [`StreamEvent`]s and call `on_event` in order. Errors are classified into
/// [`ModelError`].
pub trait ModelClient {
    fn stream_chat<'a>(
        &'a self,
        messages: &'a [Value],
        tools: &'a [Value],
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> ModelFuture<'a>;
}

/// Async cancellation token with immediate wake-up for waiting futures.
#[derive(Clone)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation. Idempotent and wakes all waiters.
    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves once cancellation has been requested.
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }
}

/// Tunable limits for one turn. Defaults match spec section 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnConfig {
    pub max_tool_rounds: usize,
    pub max_calls: usize,
    pub max_text_bytes: usize,
}

impl Default for TurnConfig {
    fn default() -> Self {
        Self {
            max_tool_rounds: 8,
            max_calls: 16,
            max_text_bytes: 64 * 1024,
        }
    }
}

/// Input to [`run_turn`].
#[derive(Debug, Clone)]
pub struct TurnInput {
    /// Prior conversation messages (OpenAI chat format). The user message for
    /// this turn is appended by the runner.
    pub messages: Vec<Value>,
    pub user_input: String,
    pub config: TurnConfig,
    pub deadline: Duration,
    pub cancel: CancelToken,
    /// Shared mid-turn steering buffer. Drained at safe loop boundaries and
    /// appended as additional user messages (never replacing prior input).
    pub steering: Option<Arc<Mutex<Vec<String>>>>,
}

impl TurnInput {
    pub fn new(user_input: impl Into<String>) -> Self {
        Self {
            messages: Vec::new(),
            user_input: user_input.into(),
            config: TurnConfig::default(),
            deadline: DEFAULT_TURN_DEADLINE,
            cancel: CancelToken::new(),
            steering: None,
        }
    }

    pub fn with_messages(mut self, messages: Vec<Value>) -> Self {
        self.messages = messages;
        self
    }

    pub fn with_config(mut self, config: TurnConfig) -> Self {
        self.config = config;
        self
    }

    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn with_steering(mut self, steering: Arc<Mutex<Vec<String>>>) -> Self {
        self.steering = Some(steering);
        self
    }
}

/// Result of driving a complete turn. Ends exactly once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    /// `completed | cancelled | failed | budget_exhausted | interrupted`
    pub terminal: String,
    pub final_text: String,
    /// Full OpenAI-style conversation to persist/replay.
    pub messages: Vec<Value>,
    /// `(name, args_json)` executed, in provider order.
    pub tool_calls: Vec<(String, String)>,
    /// Visible explanation when a budget/limit or loop guard stopped the turn.
    pub limit_explanation: Option<String>,
}

impl TurnOutcome {
    pub fn is_completed(&self) -> bool {
        self.terminal == terminal::COMPLETED
    }
}

/// Bound tool output exposed to the model, appending an explicit truncation
/// marker inside the limit. The result never exceeds `max_bytes`.
pub fn bound_tool_output(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let marker = |omitted: usize| format!("\n[truncated: {omitted} bytes omitted]");
    // Reserve the final marker (its digit count depends on the cut, so iterate).
    let mut cut = max_bytes;
    loop {
        // Start from the minimum of the text and the byte budget.
        if cut > text.len() {
            cut = text.len();
        }
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let omitted = text.len() - cut;
        let suffix = marker(omitted);
        if cut + suffix.len() <= max_bytes {
            let mut out = String::with_capacity(cut + suffix.len());
            out.push_str(&text[..cut]);
            out.push_str(&suffix);
            return out;
        }
        let excess = cut + suffix.len() - max_bytes;
        if cut <= excess {
            // Pathological tiny budget: emit a bounded generic marker.
            let fallback = "[truncated]";
            let mut cut_f = max_bytes.min(fallback.len());
            while cut_f > 0 && !fallback.is_char_boundary(cut_f) {
                cut_f -= 1;
            }
            return fallback[..cut_f].to_string();
        }
        cut -= excess;
    }
}

fn render_tool_result(outcome: &ToolOutcome, max_bytes: usize) -> String {
    let raw = match outcome {
        ToolOutcome::Ok(output) => output.clone(),
        ToolOutcome::Err(message) => format!("error: {message}"),
        ToolOutcome::Denied(reason) => format!("denied: {reason}"),
    };
    bound_tool_output(&raw, max_bytes)
}

fn retry_delay(error: &ModelError, retry_number: u8) -> Duration {
    let base = match error {
        ModelError::Transient {
            retry_after: Some(delay),
            ..
        } => *delay,
        _ => {
            let multiplier = 1u64 << retry_number.saturating_sub(1).min(6) as u32;
            RETRY_BASE_DELAY.saturating_mul(multiplier as u32)
        }
    };
    // Small deterministic-ish jitter (0..10%) to avoid synchronized retries.
    let jitter_seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0);
    let jitter = Duration::from_millis(base.as_millis() as u64 * (jitter_seed % 10) / 100);
    (base + jitter).min(Duration::from_secs(30))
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

impl<'a, A, B> Future for Race2<'a, A, B> {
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

enum CallOutcome {
    Completed {
        response: CompletedResponse,
        streamed_text: String,
    },
    ModelError {
        error: ModelError,
        saw_visible_text: bool,
        streamed_text: String,
    },
    Cancelled {
        streamed_text: String,
    },
    Deadline,
}

async fn stream_once(
    client: &dyn ModelClient,
    messages: &[Value],
    tools: &[Value],
    cancel: &CancelToken,
    deadline_at: Instant,
    max_text_bytes: usize,
    on_event: &mut dyn FnMut(StreamEvent),
) -> CallOutcome {
    let mut assembler =
        ToolCallAssembler::with_limits(MAX_ASSEMBLED_TOOL_CALL_BYTES, max_text_bytes);
    let mut assembly_error: Option<AssemblyError> = None;
    let mut streamed_text = String::new();
    let mut saw_text = false;

    let raced = {
        let mut callback = |event: StreamEvent| {
            if assembly_error.is_none() {
                if let Err(err) = assembler.apply(event.clone()) {
                    assembly_error = Some(err);
                }
            }
            if let StreamEvent::TextDelta(delta) = &event {
                if !delta.is_empty() {
                    saw_text = true;
                    if streamed_text.len() + delta.len() <= max_text_bytes {
                        streamed_text.push_str(delta);
                    }
                }
            }
            on_event(event);
        };
        let stream = client.stream_chat(messages, tools, &mut callback);
        let cancel_fut: Pin<Box<dyn Future<Output = ()> + '_>> = Box::pin(cancel.cancelled());
        let raced = Race2::new(stream, cancel_fut);
        let timed = Race2::new(
            Box::pin(raced),
            Box::pin(tokio::time::sleep_until(deadline_at)),
        );
        timed.await
    };

    match raced {
        Either::Left(Either::Left(Ok(()))) => {
            if let Some(err) = assembly_error {
                return CallOutcome::ModelError {
                    error: ModelError::Protocol(err.to_string()),
                    saw_visible_text: saw_text,
                    streamed_text,
                };
            }
            match assembler.finish() {
                Ok(response) => CallOutcome::Completed {
                    response,
                    streamed_text,
                },
                Err(err) => CallOutcome::ModelError {
                    error: ModelError::Protocol(err.to_string()),
                    saw_visible_text: saw_text,
                    streamed_text,
                },
            }
        }
        Either::Left(Either::Left(Err(error))) => CallOutcome::ModelError {
            error,
            saw_visible_text: saw_text,
            streamed_text,
        },
        Either::Left(Either::Right(())) => CallOutcome::Cancelled { streamed_text },
        Either::Right(()) => CallOutcome::Deadline,
    }
}

enum WaitOutcome {
    Waited,
    Cancelled,
    Deadline,
}

async fn wait_backoff(delay: Duration, cancel: &CancelToken, deadline_at: Instant) -> WaitOutcome {
    let now = Instant::now();
    let remaining = deadline_at.saturating_duration_since(now);
    if remaining.is_zero() {
        return WaitOutcome::Deadline;
    }
    let target = if delay >= remaining {
        deadline_at
    } else {
        now + delay
    };
    let raced = Race2::new(
        Box::pin(cancel.cancelled()),
        Box::pin(tokio::time::sleep_until(target)),
    );
    match raced.await {
        Either::Left(()) => WaitOutcome::Cancelled,
        Either::Right(()) => {
            if Instant::now() >= deadline_at {
                WaitOutcome::Deadline
            } else {
                WaitOutcome::Waited
            }
        }
    }
}

fn outcome(
    terminal: &str,
    final_text: String,
    messages: Vec<Value>,
    tool_calls: Vec<(String, String)>,
    limit_explanation: Option<String>,
) -> TurnOutcome {
    TurnOutcome {
        terminal: terminal.to_string(),
        final_text,
        messages,
        tool_calls,
        limit_explanation,
    }
}

/// Drive the complete turn protocol (spec section 3) against injected pieces.
pub async fn run_turn(
    client: &dyn ModelClient,
    executor: &mut dyn ToolExecutor,
    input: TurnInput,
    on_event: &mut dyn FnMut(StreamEvent),
) -> TurnOutcome {
    let TurnInput {
        mut messages,
        user_input,
        config,
        deadline,
        cancel,
        steering,
    } = input;

    if user_input.len() > MAX_USER_INPUT_BYTES {
        let explanation = format!(
            "user input is {} bytes, exceeds limit of {} bytes; rejecting before dispatch",
            user_input.len(),
            MAX_USER_INPUT_BYTES
        );
        return outcome(
            terminal::FAILED,
            explanation.clone(),
            messages,
            Vec::new(),
            Some(explanation),
        );
    }

    messages.push(json!({"role": "user", "content": user_input}));

    let deadline_at = Instant::now() + deadline;
    let specs = executor.specs();
    let tools = openai_tool_schemas(&specs);
    let mut tool_turn = ToolTurn::new(ToolLimits {
        max_rounds: config.max_tool_rounds,
        max_calls: config.max_calls,
    });
    let mut executed_calls: Vec<(String, String)> = Vec::new();
    let mut repeat_detector = RepeatDetector::new();
    let mut final_text = String::new();
    let mut any_visible_output = false;
    let mut any_tool_dispatched = false;
    let mut retries_used: u8 = 0;
    let mut steering_injected = 0usize;

    loop {
        if cancel.is_cancelled() {
            return outcome(
                terminal::CANCELLED,
                final_text,
                messages,
                executed_calls,
                None,
            );
        }
        if Instant::now() >= deadline_at {
            let explanation = format!(
                "turn deadline of {} ms exceeded before model call",
                deadline.as_millis()
            );
            return outcome(
                terminal::FAILED,
                explanation.clone(),
                messages,
                executed_calls,
                Some(explanation),
            );
        }

        // Inject queued mid-turn steering at the safe boundary before the next
        // model call. Steering is appended as an extra user message (the
        // original prompt and history are preserved) and capped per turn.
        if let Some(buffer) = &steering {
            let remaining = MAX_STEER_INJECTIONS_PER_TURN.saturating_sub(steering_injected);
            if remaining > 0 {
                let drained: Vec<String> = match buffer.lock() {
                    Ok(mut guard) => {
                        let take = remaining.min(guard.len());
                        guard.drain(..take).collect()
                    }
                    Err(_) => Vec::new(),
                };
                for text in drained {
                    let text: String = text.chars().take(MAX_STEER_MESSAGE_CHARS).collect();
                    if text.trim().is_empty() {
                        continue;
                    }
                    messages.push(json!({"role": "user", "content": format!("[steering] {text}")}));
                    steering_injected += 1;
                }
            }
        }

        // --- Stream model response with retry policy ---------------------
        let response: CompletedResponse = loop {
            match stream_once(
                client,
                &messages,
                &tools,
                &cancel,
                deadline_at,
                config.max_text_bytes,
                on_event,
            )
            .await
            {
                CallOutcome::Completed {
                    response,
                    streamed_text,
                } => {
                    if !streamed_text.is_empty() {
                        any_visible_output = true;
                    }
                    break response;
                }
                CallOutcome::Cancelled { streamed_text } => {
                    if !streamed_text.is_empty() {
                        final_text = streamed_text;
                    }
                    return outcome(
                        terminal::CANCELLED,
                        final_text,
                        messages,
                        executed_calls,
                        None,
                    );
                }
                CallOutcome::Deadline => {
                    let explanation = format!(
                        "turn deadline of {} ms exceeded while streaming model response",
                        deadline.as_millis()
                    );
                    return outcome(
                        terminal::FAILED,
                        explanation.clone(),
                        messages,
                        executed_calls,
                        Some(explanation),
                    );
                }
                CallOutcome::ModelError {
                    error,
                    saw_visible_text,
                    streamed_text,
                } => {
                    if saw_visible_text {
                        any_visible_output = true;
                        if !streamed_text.is_empty() {
                            final_text = streamed_text;
                        }
                    }
                    let eligible = error.is_retry_eligible()
                        && !any_visible_output
                        && !any_tool_dispatched
                        && retries_used < MAX_MODEL_RETRIES;
                    if eligible {
                        retries_used += 1;
                        let delay = retry_delay(&error, retries_used);
                        match wait_backoff(delay, &cancel, deadline_at).await {
                            WaitOutcome::Waited => continue,
                            WaitOutcome::Cancelled => {
                                return outcome(
                                    terminal::CANCELLED,
                                    final_text,
                                    messages,
                                    executed_calls,
                                    None,
                                );
                            }
                            WaitOutcome::Deadline => {
                                let explanation = format!(
                                    "turn deadline of {} ms exceeded while waiting to retry a transient model error",
                                    deadline.as_millis()
                                );
                                return outcome(
                                    terminal::FAILED,
                                    explanation.clone(),
                                    messages,
                                    executed_calls,
                                    Some(explanation),
                                );
                            }
                        }
                    }
                    let explanation = format!(
                        "model {} error after {} attempt(s) ({} retries): {}",
                        error.kind_str(),
                        retries_used + 1,
                        retries_used,
                        error.message()
                    );
                    let visible_text = if final_text.is_empty() {
                        explanation.clone()
                    } else {
                        final_text.clone()
                    };
                    return outcome(
                        terminal::FAILED,
                        visible_text,
                        messages,
                        executed_calls,
                        Some(explanation),
                    );
                }
            }
        };

        final_text = response.text.clone();

        if response.tool_calls.is_empty() {
            messages.push(json!({"role": "assistant", "content": response.text}));
            return outcome(
                terminal::COMPLETED,
                final_text,
                messages,
                executed_calls,
                None,
            );
        }

        // --- Accept a tool round within budget ---------------------------
        if let Err(err) = tool_turn.accept_calls(response.tool_calls.clone()) {
            match err {
                TurnError::Limit(limit) => {
                    let explanation = limit.message.clone();
                    let text = if response.text.is_empty() {
                        explanation.clone()
                    } else {
                        format!("{}\n\n{}", response.text, explanation)
                    };
                    messages.push(json!({"role": "assistant", "content": text}));
                    return outcome(
                        terminal::BUDGET_EXHAUSTED,
                        text,
                        messages,
                        executed_calls,
                        Some(explanation),
                    );
                }
                other => {
                    let explanation = format!("tool round rejected: {other}");
                    return outcome(
                        terminal::FAILED,
                        explanation.clone(),
                        messages,
                        executed_calls,
                        Some(explanation),
                    );
                }
            }
        }

        // Persist the assistant tool-call message, then pair every accepted
        // call with exactly one tool result message.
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

        let pending: Vec<_> = tool_turn.pending_calls().into_iter().cloned().collect();
        let mut cancelled = cancel.is_cancelled();
        let mut repeated: Option<usize> = None;

        for call in &pending {
            let mut dispatched = false;
            let result = if cancelled || repeated.is_some() {
                let reason = if cancelled {
                    "cancelled before dispatch"
                } else {
                    "stopped: repeated identical tool call"
                };
                ToolOutcome::Err(reason.to_string())
            } else if call.arguments_json.len() > MAX_TOOL_ARGUMENT_BYTES {
                ToolOutcome::Err(format!(
                    "arguments are {} bytes, limit is {} bytes; rejected before dispatch",
                    call.arguments_json.len(),
                    MAX_TOOL_ARGUMENT_BYTES
                ))
            } else {
                dispatched = true;
                any_tool_dispatched = true;
                let result = executor.execute(&call.name, &call.arguments_json);
                if dispatched {
                    executed_calls.push((call.name.clone(), call.arguments_json.clone()));
                }
                if cancel.is_cancelled() {
                    cancelled = true;
                }
                result
            };

            let _ = tool_turn.record_result(&call.id, result.clone());
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call.id,
                "content": render_tool_result(&result, MAX_TOOL_OUTPUT_EXPOSED_BYTES),
            }));

            if repeated.is_none() && !cancelled {
                if let RepeatDecision::Stop { consecutive } = repeat_detector.observe(call, &result)
                {
                    repeated = Some(consecutive);
                }
            } else if repeated.is_none() && dispatched {
                // Observe even when cancellation arrived during the tool so a
                // threefold repeated result is still detected, but keep the
                // cancellation terminal status.
                if let RepeatDecision::Stop { consecutive } = repeat_detector.observe(call, &result)
                {
                    repeated = Some(consecutive);
                }
            }
        }

        if cancelled {
            return outcome(
                terminal::CANCELLED,
                final_text,
                messages,
                executed_calls,
                None,
            );
        }
        if let Some(consecutive) = repeated {
            let explanation = format!(
                "stopped after {consecutive} consecutive identical tool calls with identical results"
            );
            return outcome(
                terminal::FAILED,
                explanation.clone(),
                messages,
                executed_calls,
                Some(explanation),
            );
        }
    }
}

/// Serializable summary helper used by diagnostics and tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnOutcomeSummary {
    pub terminal: String,
    pub final_text_bytes: usize,
    pub message_count: usize,
    pub tool_call_count: usize,
    pub has_limit_explanation: bool,
}

impl From<&TurnOutcome> for TurnOutcomeSummary {
    fn from(outcome: &TurnOutcome) -> Self {
        Self {
            terminal: outcome.terminal.clone(),
            final_text_bytes: outcome.final_text.len(),
            message_count: outcome.messages.len(),
            tool_call_count: outcome.tool_calls.len(),
            has_limit_explanation: outcome.limit_explanation.is_some(),
        }
    }
}
