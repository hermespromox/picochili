//! Bounded Telegram streaming progress rendering.
//!
//! Visible answer text and compact tool lifecycle summaries are collected in a
//! small in-memory buffer (never a token queue and never persisted to disk).
//! A single editable status message is created with `sendMessage` and updated
//! with throttled, coalesced `editMessageText` calls. The durable outbox remains
//! the only delivery path for the complete final reply: the progress message is
//! finalized into a compact terminal status, so the final content is never
//! duplicated by the streaming path. Any transport failure degrades to
//! final-only delivery.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use crate::runtime::parse_retry_after;
use crate::telegram::api::TelegramApi;
use crate::telegram::chunk::{utf16_len, TELEGRAM_MAX_UTF16};

/// Maximum visible answer preview retained in UTF-16 code units. Keeps the
/// whole progress message safely below Telegram's 4096-unit limit.
pub const MAX_PROGRESS_BODY_UTF16: usize = 3000;
/// Maximum compact tool summary lines retained.
pub const MAX_TOOL_SUMMARY_LINES: usize = 8;
/// Maximum characters kept from a tool name.
pub const MAX_TOOL_NAME_CHARS: usize = 48;
/// Minimum delay between progress edits (coalesces token bursts).
pub const DEFAULT_EDIT_INTERVAL: Duration = Duration::from_millis(700);
/// Maximum time a finished turn waits for the final status edit.
pub const DEFAULT_FINALIZE_TIMEOUT: Duration = Duration::from_secs(2);
/// Consecutive non-429 transport failures before falling back to final-only.
pub const MAX_PROGRESS_FAILURES: u32 = 2;

/// Streaming verbosity selected with `/verbose`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressVerbosity {
    /// No progress messages at all (final reply only).
    Off,
    /// Incremental visible answer text only.
    #[default]
    Summary,
    /// Visible answer text plus compact tool lifecycle summaries.
    Tools,
}

impl ProgressVerbosity {
    /// Parse a `/verbose` argument.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "summary" => Some(Self::Summary),
            "tools" => Some(Self::Tools),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Summary => "summary",
            Self::Tools => "tools",
        }
    }

    fn shows_text(self) -> bool {
        !matches!(self, Self::Off)
    }

    fn shows_tools(self) -> bool {
        matches!(self, Self::Tools)
    }
}

/// Runtime progress settings (seeded from config, toggled by commands).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressSettings {
    pub verbosity: ProgressVerbosity,
    pub streaming: bool,
}

impl Default for ProgressSettings {
    fn default() -> Self {
        Self {
            verbosity: ProgressVerbosity::Summary,
            streaming: true,
        }
    }
}

impl ProgressSettings {
    /// True when live progress messages should be produced at all.
    pub fn enabled(self) -> bool {
        self.streaming && self.verbosity.shows_text()
    }
}

/// Compact events forwarded from a running turn. Tool events carry only the
/// tool name; raw arguments and results are never forwarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressEvent {
    TextDelta(String),
    ToolStarted(String),
    ToolSucceeded(String),
    ToolFailed(String),
}

/// Honest terminal state of a finished turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressOutcome {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolStatus {
    Started,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolLine {
    name: String,
    status: ToolStatus,
}

/// Bounded in-memory progress model. Holds only the tail of the visible text
/// and a fixed number of sanitized tool summary lines.
#[derive(Debug, Clone)]
pub struct ProgressState {
    settings: ProgressSettings,
    body: String,
    /// True once leading visible text was dropped to stay within the bound.
    trimmed: bool,
    tools: VecDeque<ToolLine>,
    outcome: Option<ProgressOutcome>,
}

impl ProgressState {
    pub fn new(settings: ProgressSettings) -> Self {
        Self {
            settings,
            body: String::new(),
            trimmed: false,
            tools: VecDeque::new(),
            outcome: None,
        }
    }

    pub fn settings(&self) -> ProgressSettings {
        self.settings
    }

    /// Apply one compact event. Returns true when the rendered message changed.
    pub fn apply(&mut self, event: ProgressEvent) -> bool {
        if !self.settings.enabled() || self.outcome.is_some() {
            return false;
        }
        match event {
            ProgressEvent::TextDelta(delta) => {
                if !self.settings.verbosity.shows_text() {
                    return false;
                }
                let clean = sanitize_visible_text(&delta);
                if clean.trim().is_empty() {
                    return false;
                }
                self.body.push_str(&clean);
                if trim_front_utf16(&mut self.body, MAX_PROGRESS_BODY_UTF16) {
                    self.trimmed = true;
                }
                true
            }
            ProgressEvent::ToolStarted(name) => {
                if !self.settings.verbosity.shows_tools() {
                    return false;
                }
                self.record_tool(&name, ToolStatus::Started);
                true
            }
            ProgressEvent::ToolSucceeded(name) => {
                if !self.settings.verbosity.shows_tools() {
                    return false;
                }
                self.record_tool(&name, ToolStatus::Succeeded);
                true
            }
            ProgressEvent::ToolFailed(name) => {
                if !self.settings.verbosity.shows_tools() {
                    return false;
                }
                self.record_tool(&name, ToolStatus::Failed);
                true
            }
        }
    }

    /// Record the terminal outcome. Returns true when it changed the model.
    pub fn set_outcome(&mut self, outcome: ProgressOutcome) -> bool {
        if self.outcome.is_some() {
            return false;
        }
        self.outcome = Some(outcome);
        self.settings.enabled()
    }

    fn record_tool(&mut self, raw_name: &str, status: ToolStatus) {
        let name = sanitize_tool_name(raw_name);
        if status == ToolStatus::Started {
            self.tools.push_back(ToolLine { name, status });
            while self.tools.len() > MAX_TOOL_SUMMARY_LINES {
                self.tools.pop_front();
            }
            return;
        }
        if let Some(line) = self
            .tools
            .iter_mut()
            .rev()
            .find(|line| line.name == name && line.status == ToolStatus::Started)
        {
            line.status = status;
            return;
        }
        self.tools.push_back(ToolLine { name, status });
        while self.tools.len() > MAX_TOOL_SUMMARY_LINES {
            self.tools.pop_front();
        }
    }

    /// Render the single progress/status message (plain text, no parse mode).
    /// Once finalized it contains only an honest terminal marker so the final
    /// durable reply is never duplicated.
    pub fn render(&self) -> String {
        if !self.settings.enabled() {
            return String::new();
        }
        if let Some(outcome) = self.outcome {
            return match outcome {
                ProgressOutcome::Completed => "PicoChili: complete".to_string(),
                ProgressOutcome::Cancelled => "PicoChili: cancelled".to_string(),
                ProgressOutcome::Failed => "PicoChili: failed".to_string(),
            };
        }
        let mut out = String::new();
        if self.trimmed && !self.body.is_empty() {
            out.push_str("…\n");
        }
        out.push_str(&self.body);
        if self.settings.verbosity.shows_tools() && !self.tools.is_empty() {
            out.push_str("\n\n[tools]\n");
            for (index, line) in self.tools.iter().enumerate() {
                if index > 0 {
                    out.push('\n');
                }
                out.push_str(match line.status {
                    ToolStatus::Started => "… ",
                    ToolStatus::Succeeded => "✓ ",
                    ToolStatus::Failed => "✗ ",
                });
                out.push_str(&line.name);
            }
        }
        truncate_end_utf16(&mut out, TELEGRAM_MAX_UTF16);
        out
    }
}

/// Shared handle used by the synchronous turn callback and the async progress
/// loop. Only the latest bounded state is kept; events are never queued.
#[derive(Clone)]
pub struct ProgressHandle {
    state: Arc<Mutex<ProgressState>>,
    wake: Arc<Notify>,
    final_wake: Arc<Notify>,
    done: Arc<Notify>,
    done_flag: Arc<AtomicBool>,
}

impl ProgressHandle {
    pub fn new(settings: ProgressSettings) -> Self {
        Self {
            state: Arc::new(Mutex::new(ProgressState::new(settings))),
            wake: Arc::new(Notify::new()),
            final_wake: Arc::new(Notify::new()),
            done: Arc::new(Notify::new()),
            done_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn push(&self, event: ProgressEvent) {
        let changed = self
            .state
            .lock()
            .map(|mut state| state.apply(event))
            .unwrap_or(false);
        if changed {
            self.wake.notify_one();
        }
    }

    pub fn set_outcome(&self, outcome: ProgressOutcome) {
        let changed = self
            .state
            .lock()
            .map(|mut state| state.set_outcome(outcome))
            .unwrap_or(false);
        if changed {
            self.wake.notify_one();
            self.final_wake.notify_one();
        }
    }

    pub fn render(&self) -> String {
        self.state
            .lock()
            .map(|state| state.render())
            .unwrap_or_default()
    }

    /// Wait (bounded) for the progress task to finish its final status edit.
    pub async fn wait_done(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.done_flag.load(Ordering::SeqCst) {
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return;
            }
            let notified = self.done.notified();
            if tokio::time::timeout(deadline - now, notified)
                .await
                .is_err()
            {
                return;
            }
        }
    }

    fn mark_done(&self) {
        self.done_flag.store(true, Ordering::SeqCst);
        self.done.notify_one();
    }
}

fn sanitize_visible_text(input: &str) -> String {
    let mut out = String::new();
    let mut pending_cr = false;
    for ch in input.chars() {
        if ch == '\r' {
            pending_cr = true;
            continue;
        }
        if pending_cr {
            if ch != '\n' {
                out.push('\n');
            }
            pending_cr = false;
        }
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    if pending_cr {
        out.push('\n');
    }
    out
}

fn sanitize_tool_name(raw: &str) -> String {
    let name: String = raw
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .take(MAX_TOOL_NAME_CHARS)
        .collect();
    if name.is_empty() {
        "tool".to_string()
    } else {
        name
    }
}

/// Remove leading characters until the string fits `max_units` UTF-16 units.
/// Never splits a surrogate pair. Returns true when anything was removed.
fn trim_front_utf16(text: &mut String, max_units: usize) -> bool {
    let total = utf16_len(text);
    if total <= max_units {
        return false;
    }
    let mut to_remove = total - max_units;
    let mut cut = 0usize;
    for (index, ch) in text.char_indices() {
        if to_remove == 0 {
            break;
        }
        cut = index + ch.len_utf8();
        to_remove = to_remove.saturating_sub(ch.len_utf16());
    }
    if cut > 0 {
        text.drain(..cut);
    }
    true
}

/// Remove trailing characters until the string fits `max_units` UTF-16 units.
fn truncate_end_utf16(text: &mut String, max_units: usize) {
    let mut total = utf16_len(text);
    while total > max_units {
        if let Some(ch) = text.pop() {
            total = total.saturating_sub(ch.len_utf16());
        } else {
            break;
        }
    }
}

fn extract_message_id(result: &Value) -> Option<i64> {
    result
        .get("message_id")
        .and_then(Value::as_i64)
        .or_else(|| {
            result
                .get("result")
                .and_then(|value| value.get("message_id"))
                .and_then(Value::as_i64)
        })
}

/// Drive the single editable progress message until finalized or degraded.
///
/// At most one message is created. Edits are throttled to `interval` and
/// coalesce all events since the previous edit. 429 responses honor
/// `Retry-After`; repeated non-429 failures or a successful send without a
/// `message_id` switch to final-only mode (the durable outbox still delivers
/// the complete final reply exactly once). Every error is reported through
/// `on_error` and is never fatal.
pub async fn progress_loop<A: TelegramApi + ?Sized + Sync>(
    api: &A,
    chat_id: i64,
    handle: ProgressHandle,
    interval: Duration,
    on_error: &mut (dyn FnMut(&str) + Send),
) {
    let mut message_id: Option<i64> = None;
    let mut last_sent: Option<String> = None;
    let mut degraded = false;
    let mut failures: u32 = 0;
    let mut next_allowed = tokio::time::Instant::now();
    let mut backoff_until: Option<tokio::time::Instant> = None;

    loop {
        let (rendered, outcome) = {
            let state = match handle.state.lock() {
                Ok(state) => state,
                Err(_) => break,
            };
            (state.render(), state.outcome)
        };
        let finalizing = outcome.is_some();
        let is_empty = rendered.is_empty();
        if degraded || is_empty {
            if finalizing {
                break;
            }
            handle.final_wake.notified().await;
            continue;
        }
        if last_sent.as_deref() == Some(rendered.as_str()) {
            if finalizing {
                break;
            }
            handle.wake.notified().await;
            continue;
        }
        let now = tokio::time::Instant::now();
        if let Some(until) = backoff_until {
            if now < until {
                if finalizing {
                    // Do not delay the durable final reply on a 429; leave the
                    // last preview as-is.
                    break;
                }
                tokio::time::sleep(until - now).await;
                continue;
            }
        }
        if now < next_allowed {
            tokio::time::sleep(next_allowed - now).await;
            continue;
        }
        if finalizing && message_id.is_none() && last_sent.is_none() {
            // Nothing was ever streamed; the durable final reply is enough.
            break;
        }

        let result = if let Some(id) = message_id {
            api.edit_message_text(chat_id, id, &rendered).await
        } else {
            api.send_message(chat_id, &rendered).await
        };
        match result {
            Ok(value) => {
                if message_id.is_none() {
                    match extract_message_id(&value) {
                        Some(id) => message_id = Some(id),
                        None => degraded = true,
                    }
                }
                last_sent = Some(rendered);
                failures = 0;
                next_allowed = tokio::time::Instant::now() + interval;
                if finalizing || degraded {
                    break;
                }
            }
            Err(err) => {
                on_error(&err);
                if let Some(secs) = parse_retry_after(&err) {
                    if finalizing {
                        break;
                    }
                    backoff_until =
                        Some(tokio::time::Instant::now() + Duration::from_secs(secs.max(1)));
                } else {
                    failures = failures.saturating_add(1);
                    next_allowed = tokio::time::Instant::now() + interval;
                    if finalizing || failures >= MAX_PROGRESS_FAILURES {
                        degraded = true;
                        if finalizing {
                            break;
                        }
                    }
                }
            }
        }
    }
    handle.mark_done();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::BoxFuture;
    use serde_json::json;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct FakeProgressApi {
        sends: Mutex<Vec<(i64, String)>>,
        edits: Mutex<Vec<(i64, i64, String)>>,
        send_results: Mutex<VecDeque<Result<Value, String>>>,
        edit_results: Mutex<VecDeque<Result<Value, String>>>,
    }

    impl FakeProgressApi {
        fn queue_send(&self, result: Result<Value, String>) {
            self.send_results.lock().unwrap().push_back(result);
        }
        fn queue_edit(&self, result: Result<Value, String>) {
            self.edit_results.lock().unwrap().push_back(result);
        }
        fn sends(&self) -> Vec<(i64, String)> {
            self.sends.lock().unwrap().clone()
        }
        fn edits(&self) -> Vec<(i64, i64, String)> {
            self.edits.lock().unwrap().clone()
        }
    }

    impl TelegramApi for FakeProgressApi {
        fn get_updates(
            &self,
            _offset: Option<i64>,
            _timeout_secs: u64,
            _limit: usize,
        ) -> BoxFuture<'_, Result<Vec<Value>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn send_message(&self, chat_id: i64, text: &str) -> BoxFuture<'_, Result<Value, String>> {
            let text = text.to_string();
            Box::pin(async move {
                self.sends.lock().unwrap().push((chat_id, text));
                self.send_results
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Ok(json!({"message_id": 11})))
            })
        }

        fn edit_message_text(
            &self,
            chat_id: i64,
            message_id: i64,
            text: &str,
        ) -> BoxFuture<'_, Result<Value, String>> {
            let text = text.to_string();
            Box::pin(async move {
                self.edits.lock().unwrap().push((chat_id, message_id, text));
                self.edit_results
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Ok(json!({"message_id": message_id})))
            })
        }
    }

    fn tools_state() -> ProgressState {
        ProgressState::new(ProgressSettings {
            verbosity: ProgressVerbosity::Tools,
            streaming: true,
        })
    }

    #[test]
    fn verbosity_and_settings_defaults_are_sane() {
        assert_eq!(
            ProgressVerbosity::parse("off"),
            Some(ProgressVerbosity::Off)
        );
        assert_eq!(
            ProgressVerbosity::parse(" SUMMARY "),
            Some(ProgressVerbosity::Summary)
        );
        assert_eq!(
            ProgressVerbosity::parse("tools"),
            Some(ProgressVerbosity::Tools)
        );
        assert_eq!(ProgressVerbosity::parse("loud"), None);
        let default = ProgressSettings::default();
        assert_eq!(default.verbosity, ProgressVerbosity::Summary);
        assert!(default.streaming);
        assert!(default.enabled());
        assert!(!ProgressSettings {
            verbosity: ProgressVerbosity::Off,
            streaming: true,
        }
        .enabled());
        assert!(!ProgressSettings {
            verbosity: ProgressVerbosity::Summary,
            streaming: false,
        }
        .enabled());
    }

    #[test]
    fn off_and_summary_verbosity_gate_text_and_tools() {
        let mut off = ProgressState::new(ProgressSettings {
            verbosity: ProgressVerbosity::Off,
            streaming: true,
        });
        assert!(!off.apply(ProgressEvent::TextDelta("hidden".into())));
        assert!(!off.apply(ProgressEvent::ToolStarted("web_search".into())));
        assert!(off.render().is_empty());

        let mut summary = ProgressState::new(ProgressSettings::default());
        assert!(summary.apply(ProgressEvent::TextDelta("hello".into())));
        assert!(!summary.apply(ProgressEvent::ToolStarted("web_search".into())));
        assert_eq!(summary.render(), "hello");
    }

    #[test]
    fn bounded_body_keeps_tail_on_char_boundaries_with_markup() {
        let mut state = ProgressState::new(ProgressSettings::default());
        let big = format!("<b>start</b>{}", "🙂".repeat(2000));
        assert!(state.apply(ProgressEvent::TextDelta(big)));
        let rendered = state.render();
        assert!(rendered.starts_with("…\n"), "trim indicator present");
        assert!(utf16_len(&rendered) <= MAX_PROGRESS_BODY_UTF16 + 2);
        assert!(utf16_len(&rendered) <= TELEGRAM_MAX_UTF16);
        assert!(rendered.contains("<b>") || rendered.contains("🙂"));
        // String is valid UTF-8 and ends on a complete emoji.
        assert!(rendered.ends_with('🙂'));
        assert_eq!(rendered.chars().filter(|c| *c == '🙂').count(), 1500);
    }

    #[test]
    fn tool_summaries_are_verbose_sanitized_and_bounded() {
        let mut state = tools_state();
        state.apply(ProgressEvent::ToolStarted("web_search".into()));
        assert!(state.render().contains("… web_search"));
        state.apply(ProgressEvent::ToolSucceeded("web_search".into()));
        assert!(state.render().contains("✓ web_search"));
        state.apply(ProgressEvent::ToolStarted("terminal".into()));
        state.apply(ProgressEvent::ToolFailed("terminal".into()));
        assert!(state.render().contains("✗ terminal"));
        // Raw sensitive arguments or control injection never enter events.
        state.apply(ProgressEvent::ToolStarted(
            "evil\nsecret=token-123456".into(),
        ));
        let rendered = state.render();
        assert!(!rendered.contains("secret="));
        assert!(!rendered.contains("bad\ntool"));
        assert!(rendered.contains("evilsecrettoken-123456"));
        for i in 0..50 {
            state.apply(ProgressEvent::ToolStarted(format!("tool_{i}")));
        }
        assert!(state.tools.len() <= MAX_TOOL_SUMMARY_LINES);
        assert!(utf16_len(&state.render()) <= TELEGRAM_MAX_UTF16);
    }

    #[test]
    fn terminal_markers_are_honest_and_do_not_duplicate_final_text() {
        for (outcome, marker) in [
            (ProgressOutcome::Completed, "complete"),
            (ProgressOutcome::Cancelled, "cancelled"),
            (ProgressOutcome::Failed, "failed"),
        ] {
            let mut state = tools_state();
            state.apply(ProgressEvent::TextDelta("the full answer body".into()));
            assert!(state.set_outcome(outcome));
            let rendered = state.render();
            assert_eq!(rendered, format!("PicoChili: {marker}"));
            assert!(!rendered.contains("the full answer body"));
        }
    }

    #[tokio::test(start_paused = true, flavor = "current_thread")]
    async fn incremental_edits_are_throttled_coalesced_and_finalized() {
        let api = Arc::new(FakeProgressApi::default());
        let handle = ProgressHandle::new(ProgressSettings::default());
        let task_handle = handle.clone();
        let api_for_task = api.clone();
        let task = tokio::spawn(async move {
            progress_loop(
                api_for_task.as_ref(),
                77,
                task_handle,
                Duration::from_secs(1),
                &mut |_| {},
            )
            .await;
        });

        handle.push(ProgressEvent::TextDelta("Hel".into()));
        tokio::task::yield_now().await;
        assert_eq!(api.sends(), vec![(77, "Hel".to_string())]);
        assert!(api.edits().is_empty());

        // Burst of deltas inside one interval coalesces into a single edit.
        handle.push(ProgressEvent::TextDelta("lo ".into()));
        handle.push(ProgressEvent::TextDelta("wor".into()));
        handle.push(ProgressEvent::TextDelta("ld".into()));
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.edits(), vec![(77, 11, "Hello world".to_string())]);

        // Empty chunks do not cause edits.
        handle.push(ProgressEvent::TextDelta(String::new()));
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.edits().len(), 1);

        handle.set_outcome(ProgressOutcome::Cancelled);
        handle.wait_done(Duration::from_secs(3)).await;
        task.await.unwrap();
        assert_eq!(api.sends().len(), 1, "single editable message only");
        let edits = api.edits();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[1].2, "PicoChili: cancelled");
    }

    #[tokio::test(start_paused = true, flavor = "current_thread")]
    async fn rate_limit_429_honors_retry_after_then_recovers() {
        let api = Arc::new(FakeProgressApi::default());
        api.queue_edit(Err(
            "HTTP 429 (Retry-After: 5): Too Many Requests".to_string()
        ));
        let handle = ProgressHandle::new(ProgressSettings::default());
        let task_handle = handle.clone();
        let api_for_task = api.clone();
        let task = tokio::spawn(async move {
            progress_loop(
                api_for_task.as_ref(),
                77,
                task_handle,
                Duration::from_secs(1),
                &mut |_| {},
            )
            .await;
        });

        handle.push(ProgressEvent::TextDelta("one".into()));
        tokio::task::yield_now().await;
        assert_eq!(api.sends().len(), 1);

        handle.push(ProgressEvent::TextDelta(" two".into()));
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.edits().len(), 1, "first edit attempted and 429ed");

        handle.push(ProgressEvent::TextDelta(" three".into()));
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.edits().len(), 1, "must wait out Retry-After");

        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.edits().len(), 2);
        assert_eq!(api.edits()[1].2, "one two three");

        handle.set_outcome(ProgressOutcome::Completed);
        handle.wait_done(Duration::from_secs(3)).await;
        task.await.unwrap();
        assert_eq!(api.sends().len(), 1, "no duplicate final message");
    }

    #[tokio::test(start_paused = true, flavor = "current_thread")]
    async fn edit_failure_falls_back_to_final_only_without_duplicates() {
        let api = Arc::new(FakeProgressApi::default());
        api.queue_edit(Err("message to edit not found".to_string()));
        api.queue_edit(Err("message to edit not found".to_string()));
        let handle = ProgressHandle::new(ProgressSettings::default());
        let task_handle = handle.clone();
        let api_for_task = api.clone();
        let task = tokio::spawn(async move {
            progress_loop(
                api_for_task.as_ref(),
                77,
                task_handle,
                Duration::from_secs(1),
                &mut |_| {},
            )
            .await;
        });

        handle.push(ProgressEvent::TextDelta("partial".into()));
        tokio::task::yield_now().await;
        assert_eq!(api.sends().len(), 1);

        handle.push(ProgressEvent::TextDelta(" text".into()));
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.edits().len(), 1);

        handle.push(ProgressEvent::TextDelta(" more".into()));
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.edits().len(), 2, "second failure degrades");

        handle.push(ProgressEvent::TextDelta(" ignored".into()));
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.edits().len(), 2, "no edits after degradation");

        handle.set_outcome(ProgressOutcome::Failed);
        handle.wait_done(Duration::from_secs(3)).await;
        task.await.unwrap();
        assert_eq!(api.sends().len(), 1, "no duplicate progress/final send");
        assert_eq!(api.edits().len(), 2, "final edit skipped in fallback");
    }

    #[tokio::test(start_paused = true, flavor = "current_thread")]
    async fn send_without_message_id_degrades_without_second_preview() {
        let api = Arc::new(FakeProgressApi::default());
        api.queue_send(Ok(json!({"ok": true})));
        let handle = ProgressHandle::new(ProgressSettings::default());
        let task_handle = handle.clone();
        let api_for_task = api.clone();
        let task = tokio::spawn(async move {
            progress_loop(
                api_for_task.as_ref(),
                77,
                task_handle,
                Duration::from_secs(1),
                &mut |_| {},
            )
            .await;
        });

        handle.push(ProgressEvent::TextDelta("first".into()));
        tokio::task::yield_now().await;
        assert_eq!(api.sends().len(), 1);
        handle.push(ProgressEvent::TextDelta(" second".into()));
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::task::yield_now().await;
        assert_eq!(api.sends().len(), 1);
        assert!(api.edits().is_empty());
        handle.set_outcome(ProgressOutcome::Completed);
        handle.wait_done(Duration::from_secs(2)).await;
        task.await.unwrap();
        assert_eq!(api.sends().len(), 1);
    }

    #[tokio::test(start_paused = true, flavor = "current_thread")]
    async fn empty_events_never_create_a_progress_message() {
        let api = Arc::new(FakeProgressApi::default());
        let handle = ProgressHandle::new(ProgressSettings::default());
        let task_handle = handle.clone();
        let api_for_task = api.clone();
        let task = tokio::spawn(async move {
            progress_loop(
                api_for_task.as_ref(),
                77,
                task_handle,
                Duration::from_secs(1),
                &mut |_| {},
            )
            .await;
        });
        handle.push(ProgressEvent::TextDelta(String::new()));
        handle.push(ProgressEvent::TextDelta("\u{0007}\r".into()));
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::task::yield_now().await;
        assert!(api.sends().is_empty());
        assert!(api.edits().is_empty());
        handle.set_outcome(ProgressOutcome::Failed);
        handle.wait_done(Duration::from_secs(2)).await;
        task.await.unwrap();
        // Nothing was previewed, so no progress message is created at all;
        // final-only delivery through the durable outbox avoids duplicates.
        assert!(api.sends().is_empty());
        assert!(api.edits().is_empty());
    }
}
