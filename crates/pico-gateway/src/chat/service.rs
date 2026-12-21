//! Polling service for generic chat channels.

use super::chunk::chunk_text_bytes;
use super::{ChatApi, ChatBatch, ChatHandler, ChatMessage, ChatState, CHAT_MAX_BYTES};
use crate::runtime::parse_retry_after;
use crate::telegram::{parse_approval_command, parse_command, ApprovalCommand, ApprovalParse};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatPollReport {
    /// Messages returned by the provider in this batch.
    pub messages: usize,
    /// Authorized messages dispatched to the handler.
    pub executed: usize,
    /// Messages skipped because their id was already seen.
    pub duplicates: usize,
    /// Edited messages skipped without dispatch.
    pub ignored_edited: usize,
    /// Unauthorized sender or wrong chat; recorded by id only.
    pub rejected: usize,
    /// Reply chunks successfully sent.
    pub replies_sent: usize,
    /// Reply chunks whose send failed (loop and cursor continue).
    pub send_failures: usize,
    /// Cursor in effect after this batch.
    pub next_cursor: Option<String>,
}

pub struct ChatService {
    name: String,
    api: Box<dyn ChatApi>,
    state: Box<dyn ChatState>,
    handler: Box<dyn ChatHandler>,
    owner_id: String,
    chat_id: String,
    cursor: Option<String>,
    cursor_loaded: bool,
    max_reply_bytes: usize,
}

impl ChatService {
    /// Build the service. The persisted cursor is loaded from `state` at the
    /// start of the first [`poll_once`](Self::poll_once) call (the trait's
    /// `cursor()` is async, so it cannot be awaited in a sync constructor).
    pub fn new(
        name: String,
        api: Box<dyn ChatApi>,
        state: Box<dyn ChatState>,
        handler: Box<dyn ChatHandler>,
        owner_id: String,
        chat_id: String,
    ) -> Self {
        Self {
            name,
            api,
            state,
            handler,
            owner_id,
            chat_id,
            cursor: None,
            cursor_loaded: false,
            max_reply_bytes: CHAT_MAX_BYTES,
        }
    }

    /// Override the reply chunk size (bytes). Floored at 4.
    pub fn with_max_reply_bytes(mut self, bytes: usize) -> Self {
        self.max_reply_bytes = bytes.max(4);
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    /// Explicitly load the persisted cursor. Called automatically on the
    /// first poll.
    pub async fn load_cursor(&mut self) -> Result<(), String> {
        if !self.cursor_loaded {
            self.cursor = self.state.cursor().await?;
            self.cursor_loaded = true;
        }
        Ok(())
    }

    fn is_authorized(&self, msg: &ChatMessage) -> bool {
        msg.sender_id == self.owner_id && msg.chat_id == self.chat_id
    }

    async fn dispatch(&mut self, msg: &ChatMessage) -> Result<Vec<String>, String> {
        let approval = parse_approval_command(&msg.text);
        let command = parse_command(&msg.text);
        match approval {
            ApprovalParse::Command(ApprovalCommand::Approve { nonce }) => {
                Ok(self.handler.on_approve(&nonce).await?.into_iter().collect())
            }
            ApprovalParse::Command(ApprovalCommand::Deny { nonce }) => {
                Ok(self.handler.on_deny(&nonce).await?.into_iter().collect())
            }
            ApprovalParse::Invalid { name } => Ok(self
                .handler
                .on_invalid_approval(&name)
                .await?
                .into_iter()
                .collect()),
            ApprovalParse::NotApproval => match command {
                Some(cmd) => Ok(self.handler.on_command(cmd).await?.into_iter().collect()),
                None => self.handler.on_text(&msg.text).await,
            },
        }
    }

    /// Fetch one batch, process messages in order, and persist the cursor.
    ///
    /// A send failure is counted and skipped so the cursor still advances and
    /// the loop is never wedged. Provider/state errors return `Err`.
    pub async fn poll_once(&mut self) -> Result<ChatPollReport, String> {
        self.load_cursor().await?;
        let batch: ChatBatch = self.api.fetch(self.cursor.clone()).await?;
        let mut report = ChatPollReport {
            messages: batch.messages.len(),
            next_cursor: self.cursor.clone(),
            ..ChatPollReport::default()
        };

        for msg in batch.messages {
            if self.state.has_seen(&msg.id).await? {
                report.duplicates += 1;
                continue;
            }
            if msg.edited {
                self.state.record_seen(&msg.id).await?;
                report.ignored_edited += 1;
                continue;
            }
            if !self.is_authorized(&msg) {
                // Id-only rejection: message text is never retained.
                self.state.record_seen(&msg.id).await?;
                report.rejected += 1;
                continue;
            }

            // Dedupe is durable before handling so a crash/retry replays safely.
            self.state.record_seen(&msg.id).await?;
            let replies = self.dispatch(&msg).await?;
            report.executed += 1;
            for reply in replies {
                for chunk in chunk_text_bytes(&reply, self.max_reply_bytes) {
                    match self.api.send(msg.chat_id.clone(), chunk).await {
                        Ok(()) => report.replies_sent += 1,
                        Err(_) => report.send_failures += 1,
                    }
                }
            }
        }

        if let Some(next) = batch.next_cursor {
            self.state.set_cursor(next.clone()).await?;
            self.cursor = Some(next.clone());
            report.next_cursor = Some(next);
        }
        Ok(report)
    }

    async fn sleep_or_stop(secs: u64, stop: &Arc<AtomicBool>) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let remaining = deadline.saturating_duration_since(now);
            tokio::time::sleep(remaining.min(Duration::from_millis(50))).await;
        }
    }

    /// Poll until `stop` is set. Empty batches idle for `idle_delay_secs`;
    /// errors back off for `error_backoff_secs` (or Retry-After when present).
    pub async fn run(
        &mut self,
        stop: Arc<AtomicBool>,
        idle_delay_secs: u64,
        error_backoff_secs: u64,
    ) -> Result<(), String> {
        while !stop.load(Ordering::Relaxed) {
            match self.poll_once().await {
                Ok(report) => {
                    if report.messages == 0 && !stop.load(Ordering::Relaxed) {
                        Self::sleep_or_stop(idle_delay_secs, &stop).await;
                    }
                }
                Err(err) => {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let delay = parse_retry_after(&err).unwrap_or(error_backoff_secs);
                    Self::sleep_or_stop(delay, &stop).await;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatApi, ChatHandler, ChatState, CHAT_MAX_BYTES};
    use crate::runtime::BoxFuture;
    use crate::telegram::Command;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    #[derive(Default)]
    struct StateData {
        seen: HashSet<String>,
        cursor: Option<String>,
        cursor_writes: Vec<String>,
    }

    #[derive(Clone)]
    struct StateHandle {
        data: Arc<Mutex<StateData>>,
    }

    impl StateHandle {
        fn new() -> Self {
            Self {
                data: Arc::new(Mutex::new(StateData::default())),
            }
        }
        fn set_initial_cursor(&self, cursor: &str) {
            self.data.lock().unwrap().cursor = Some(cursor.to_string());
        }
        fn has_seen(&self, id: &str) -> bool {
            self.data.lock().unwrap().seen.contains(id)
        }
        fn cursor_value(&self) -> Option<String> {
            self.data.lock().unwrap().cursor.clone()
        }
        fn cursor_writes(&self) -> Vec<String> {
            self.data.lock().unwrap().cursor_writes.clone()
        }
    }

    impl ChatState for StateHandle {
        fn has_seen(&self, id: &str) -> BoxFuture<'_, Result<bool, String>> {
            let result = Ok(self.data.lock().unwrap().seen.contains(id));
            Box::pin(async move { result })
        }

        fn record_seen(&mut self, id: &str) -> BoxFuture<'_, Result<(), String>> {
            self.data.lock().unwrap().seen.insert(id.to_string());
            Box::pin(async { Ok(()) })
        }

        fn cursor(&self) -> BoxFuture<'_, Result<Option<String>, String>> {
            let result = Ok(self.data.lock().unwrap().cursor.clone());
            Box::pin(async move { result })
        }

        fn set_cursor(&mut self, cursor: String) -> BoxFuture<'_, Result<(), String>> {
            let mut guard = self.data.lock().unwrap();
            guard.cursor = Some(cursor.clone());
            guard.cursor_writes.push(cursor);
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Default)]
    struct ApiData {
        batches: HashMap<Option<String>, ChatBatch>,
        cursors_seen: Vec<Option<String>>,
        sent: Vec<(String, String)>,
        fail_sends: bool,
        fail_fetches: bool,
    }

    #[derive(Clone)]
    struct FakeApi {
        data: Arc<Mutex<ApiData>>,
    }

    impl FakeApi {
        fn new() -> Self {
            Self {
                data: Arc::new(Mutex::new(ApiData::default())),
            }
        }
        fn with_batch(&self, cursor: Option<&str>, batch: ChatBatch) {
            self.data
                .lock()
                .unwrap()
                .batches
                .insert(cursor.map(str::to_string), batch);
        }
        fn set_fail_sends(&self, fail: bool) {
            self.data.lock().unwrap().fail_sends = fail;
        }
        fn set_fail_fetches(&self, fail: bool) {
            self.data.lock().unwrap().fail_fetches = fail;
        }
        fn cursor_calls(&self) -> Vec<Option<String>> {
            self.data.lock().unwrap().cursors_seen.clone()
        }
        fn sent(&self) -> Vec<(String, String)> {
            self.data.lock().unwrap().sent.clone()
        }
    }

    impl ChatApi for FakeApi {
        fn fetch(&self, cursor: Option<String>) -> BoxFuture<'_, Result<ChatBatch, String>> {
            let mut guard = self.data.lock().unwrap();
            guard.cursors_seen.push(cursor.clone());
            if guard.fail_fetches {
                return Box::pin(async { Err("transient fetch failure".to_string()) });
            }
            let batch = guard.batches.get(&cursor).cloned().unwrap_or_default();
            Box::pin(async move { Ok(batch) })
        }

        fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>> {
            let mut guard = self.data.lock().unwrap();
            if guard.fail_sends {
                return Box::pin(async { Err("send failed".to_string()) });
            }
            guard.sent.push((chat_id, text));
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Default)]
    struct HandlerLog {
        texts: Vec<String>,
        commands: Vec<Command>,
        approves: Vec<String>,
        denies: Vec<String>,
    }

    struct FakeHandler {
        log: Arc<Mutex<HandlerLog>>,
        text_reply: Option<String>,
    }

    impl FakeHandler {
        fn new() -> (Self, Arc<Mutex<HandlerLog>>) {
            let log = Arc::new(Mutex::new(HandlerLog::default()));
            (
                Self {
                    log: Arc::clone(&log),
                    text_reply: None,
                },
                log,
            )
        }
        fn with_text_reply(reply: String) -> (Self, Arc<Mutex<HandlerLog>>) {
            let log = Arc::new(Mutex::new(HandlerLog::default()));
            (
                Self {
                    log: Arc::clone(&log),
                    text_reply: Some(reply),
                },
                log,
            )
        }
    }

    impl ChatHandler for FakeHandler {
        fn on_text(&mut self, text: &str) -> BoxFuture<'_, Result<Vec<String>, String>> {
            self.log.lock().unwrap().texts.push(text.to_string());
            let reply = self
                .text_reply
                .clone()
                .unwrap_or_else(|| format!("echo:{text}"));
            Box::pin(async move { Ok(vec![reply]) })
        }

        fn on_command(
            &mut self,
            command: Command,
        ) -> BoxFuture<'_, Result<Option<String>, String>> {
            self.log.lock().unwrap().commands.push(command.clone());
            Box::pin(async move { Ok(Some(format!("cmd:{command:?}"))) })
        }

        fn on_approve(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
            self.log.lock().unwrap().approves.push(nonce.to_string());
            Box::pin(async move { Ok(Some("approved".to_string())) })
        }

        fn on_deny(&mut self, nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
            self.log.lock().unwrap().denies.push(nonce.to_string());
            Box::pin(async move { Ok(Some("denied".to_string())) })
        }
    }

    fn msg(id: &str, sender: &str, chat: &str, text: &str) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            sender_id: sender.to_string(),
            chat_id: chat.to_string(),
            text: text.to_string(),
            edited: false,
        }
    }

    fn owner_msg(id: &str, text: &str) -> ChatMessage {
        msg(id, "OWNER", "CHAT", text)
    }

    fn service(api: &FakeApi, state: &StateHandle, handler: FakeHandler) -> ChatService {
        ChatService::new(
            "channel".to_string(),
            Box::new(api.clone()),
            Box::new(state.clone()),
            Box::new(handler),
            "OWNER".to_string(),
            "CHAT".to_string(),
        )
    }

    #[tokio::test]
    async fn owner_message_reply_and_dedupe_across_polls() {
        let api = FakeApi::new();
        api.with_batch(
            None,
            ChatBatch {
                messages: vec![owner_msg("m1", "hello")],
                next_cursor: Some("c1".to_string()),
            },
        );
        let state = StateHandle::new();
        let (handler, log) = FakeHandler::new();
        let mut svc = service(&api, &state, handler);

        let report = svc.poll_once().await.unwrap();
        assert_eq!(report.executed, 1);
        assert_eq!(report.replies_sent, 1);
        assert_eq!(report.next_cursor.as_deref(), Some("c1"));
        assert_eq!(svc.cursor(), Some("c1"));
        assert_eq!(log.lock().unwrap().texts, vec!["hello"]);
        assert_eq!(
            api.sent(),
            vec![("CHAT".to_string(), "echo:hello".to_string())]
        );
        assert!(state.has_seen("m1"));
        assert_eq!(state.cursor_value().as_deref(), Some("c1"));

        // Re-instantiate against the same shared state with a provider that
        // replays the stale message; dedupe and cursor survive.
        let api2 = FakeApi::new();
        api2.with_batch(
            Some("c1"),
            ChatBatch {
                messages: vec![owner_msg("m1", "hello")],
                next_cursor: Some("c1".to_string()),
            },
        );
        let (handler2, log2) = FakeHandler::new();
        let mut svc2 = service(&api2, &state, handler2);
        let report2 = svc2.poll_once().await.unwrap();
        assert_eq!(report2.duplicates, 1);
        assert_eq!(report2.executed, 0);
        assert_eq!(report2.replies_sent, 0);
        assert!(log2.lock().unwrap().texts.is_empty());
        assert!(api2.sent().is_empty());
        assert_eq!(api2.cursor_calls(), vec![Some("c1".to_string())]);
    }

    #[tokio::test]
    async fn unauthorized_sender_and_wrong_chat_ignored_without_handler() {
        let api = FakeApi::new();
        api.with_batch(
            None,
            ChatBatch {
                messages: vec![
                    msg("bad-sender", "INTRUDER", "CHAT", "secret text"),
                    msg("bad-chat", "OWNER", "OTHER", "secret text"),
                ],
                next_cursor: Some("c1".to_string()),
            },
        );
        let state = StateHandle::new();
        let (handler, log) = FakeHandler::new();
        let mut svc = service(&api, &state, handler);

        let report = svc.poll_once().await.unwrap();
        assert_eq!(report.rejected, 2);
        assert_eq!(report.executed, 0);
        assert_eq!(report.replies_sent, 0);
        let log = log.lock().unwrap();
        assert!(log.texts.is_empty());
        assert!(log.commands.is_empty());
        assert!(api.sent().is_empty());
        // Recorded by id only; message text never reaches handler or transport.
        assert!(state.has_seen("bad-sender"));
        assert!(state.has_seen("bad-chat"));
        assert_eq!(state.cursor_value().as_deref(), Some("c1"));
    }

    #[tokio::test]
    async fn edited_message_skipped_and_marked_seen() {
        let api = FakeApi::new();
        let mut edited = owner_msg("m-edit", "changed");
        edited.edited = true;
        api.with_batch(
            None,
            ChatBatch {
                messages: vec![edited],
                next_cursor: Some("c1".to_string()),
            },
        );
        let state = StateHandle::new();
        let (handler, log) = FakeHandler::new();
        let mut svc = service(&api, &state, handler);

        let report = svc.poll_once().await.unwrap();
        assert_eq!(report.ignored_edited, 1);
        assert_eq!(report.executed, 0);
        assert!(log.lock().unwrap().texts.is_empty());
        assert!(state.has_seen("m-edit"));
        assert!(api.sent().is_empty());
        assert_eq!(state.cursor_value().as_deref(), Some("c1"));
    }

    #[tokio::test]
    async fn cursor_persistence_and_reload() {
        let state = StateHandle::new();
        state.set_initial_cursor("c0");

        let api = FakeApi::new();
        api.with_batch(
            Some("c0"),
            ChatBatch {
                messages: vec![owner_msg("m1", "one")],
                next_cursor: Some("c1".to_string()),
            },
        );
        api.with_batch(Some("c1"), ChatBatch::default());
        let (handler, _log) = FakeHandler::new();
        let mut svc = service(&api, &state, handler);

        let first = svc.poll_once().await.unwrap();
        assert_eq!(first.next_cursor.as_deref(), Some("c1"));
        assert_eq!(svc.cursor(), Some("c1"));
        assert_eq!(state.cursor_writes(), vec!["c1".to_string()]);

        let second = svc.poll_once().await.unwrap();
        assert_eq!(second.next_cursor.as_deref(), Some("c1"));
        assert_eq!(
            api.cursor_calls(),
            vec![Some("c0".to_string()), Some("c1".to_string())]
        );

        // New instance resumes from the persisted cursor c1.
        let api2 = FakeApi::new();
        api2.with_batch(
            Some("c1"),
            ChatBatch {
                messages: vec![],
                next_cursor: Some("c2".to_string()),
            },
        );
        let (handler2, _) = FakeHandler::new();
        let mut svc2 = service(&api2, &state, handler2);
        let report = svc2.poll_once().await.unwrap();
        assert_eq!(report.next_cursor.as_deref(), Some("c2"));
        assert_eq!(api2.cursor_calls(), vec![Some("c1".to_string())]);
        assert_eq!(
            state.cursor_writes(),
            vec!["c1".to_string(), "c2".to_string()]
        );
    }

    #[tokio::test]
    async fn command_dispatch_matches_telegram_semantics() {
        let api = FakeApi::new();
        api.with_batch(
            None,
            ChatBatch {
                messages: vec![
                    owner_msg("m1", "/status"),
                    owner_msg("m2", "/help"),
                    owner_msg("m3", "/new"),
                    owner_msg("m4", "/resume abc"),
                    owner_msg("m5", "/cancel"),
                    owner_msg("m6", "plain text"),
                    owner_msg("m7", "/approve nonce-1"),
                    owner_msg("m8", "/deny nonce-2"),
                ],
                next_cursor: Some("c1".to_string()),
            },
        );
        let state = StateHandle::new();
        let (handler, log) = FakeHandler::new();
        let mut svc = service(&api, &state, handler);

        let report = svc.poll_once().await.unwrap();
        assert_eq!(report.executed, 8);
        assert_eq!(report.replies_sent, 8);
        let log = log.lock().unwrap();
        assert_eq!(
            log.commands,
            vec![
                Command::Status,
                Command::Help,
                Command::New,
                Command::Resume {
                    session: Some("abc".to_string())
                },
                Command::Cancel,
            ]
        );
        assert_eq!(log.texts, vec!["plain text"]);
        assert_eq!(log.approves, vec!["nonce-1"]);
        assert_eq!(log.denies, vec!["nonce-2"]);
        assert!(api.sent().iter().all(|(chat_id, _)| chat_id == "CHAT"));
    }

    #[tokio::test]
    async fn replies_chunked_utf8_safe_at_limit() {
        // 'é' is 2 bytes; 5000 of them = 10000 bytes -> 3 chunks under 3900.
        let long = "é".repeat(5000);
        let api = FakeApi::new();
        api.with_batch(
            None,
            ChatBatch {
                messages: vec![owner_msg("m1", "long")],
                next_cursor: Some("c1".to_string()),
            },
        );
        let state = StateHandle::new();
        let (handler, _log) = FakeHandler::with_text_reply(long.clone());
        let mut svc = service(&api, &state, handler);

        let report = svc.poll_once().await.unwrap();
        assert_eq!(report.replies_sent, 3);
        assert_eq!(report.send_failures, 0);
        let sent = api.sent();
        assert_eq!(sent.len(), 3);
        assert!(sent
            .iter()
            .all(|(chat, chunk)| chat == "CHAT" && chunk.len() <= CHAT_MAX_BYTES));
        let joined: String = sent.into_iter().map(|(_, chunk)| chunk).collect();
        assert_eq!(joined, long);
    }

    #[tokio::test]
    async fn send_failure_does_not_wedge_cursor_or_loop() {
        let api = FakeApi::new();
        api.with_batch(
            None,
            ChatBatch {
                messages: vec![owner_msg("m1", "first")],
                next_cursor: Some("c1".to_string()),
            },
        );
        api.with_batch(
            Some("c1"),
            ChatBatch {
                messages: vec![owner_msg("m2", "second")],
                next_cursor: Some("c2".to_string()),
            },
        );
        api.set_fail_sends(true);
        let state = StateHandle::new();
        let (handler, log) = FakeHandler::new();
        let mut svc = service(&api, &state, handler);

        let report = svc.poll_once().await.unwrap();
        assert_eq!(report.executed, 1);
        assert_eq!(report.send_failures, 1);
        assert_eq!(report.replies_sent, 0);
        assert_eq!(svc.cursor(), Some("c1"));
        assert_eq!(state.cursor_value().as_deref(), Some("c1"));

        // Next poll still advances even if sends keep failing.
        let report2 = svc.poll_once().await.unwrap();
        assert_eq!(report2.executed, 1);
        assert_eq!(report2.next_cursor.as_deref(), Some("c2"));
        assert_eq!(state.cursor_value().as_deref(), Some("c2"));

        // Once sending recovers, a new message is delivered.
        api.set_fail_sends(false);
        api.with_batch(
            Some("c2"),
            ChatBatch {
                messages: vec![owner_msg("m3", "third")],
                next_cursor: Some("c3".to_string()),
            },
        );
        let report3 = svc.poll_once().await.unwrap();
        assert_eq!(report3.replies_sent, 1);
        assert_eq!(
            api.sent(),
            vec![("CHAT".to_string(), "echo:third".to_string())]
        );
        assert_eq!(log.lock().unwrap().texts, vec!["first", "second", "third"]);
    }

    #[tokio::test]
    async fn chunker_respects_byte_limit_and_utf8() {
        assert!(chunk_text_bytes("", CHAT_MAX_BYTES).is_empty());
        assert!(crate::chat::chunk_text("").is_empty());
        let text = format!("{}🎉{}", "a".repeat(3899), "b".repeat(10));
        let chunks = chunk_text_bytes(&text, CHAT_MAX_BYTES);
        assert!(chunks.iter().all(|c| c.len() <= CHAT_MAX_BYTES));
        assert_eq!(chunks.concat(), text);
        assert_eq!(chunk_text_bytes("🎉", 4), vec!["🎉".to_string()]);
        assert_eq!(chunk_text_bytes("🎉", 1), vec!["🎉".to_string()]);
        assert_eq!(
            chunk_text_bytes("abcé", 4),
            vec!["abc".to_string(), "é".to_string()]
        );
        assert_eq!(
            chunk_text_bytes("abé", 3),
            vec!["abé".to_string()],
            "limit is floored at 4 bytes"
        );
    }

    #[tokio::test]
    async fn fetch_error_propagates_and_run_stops() {
        let api = FakeApi::new();
        api.set_fail_fetches(true);
        let state = StateHandle::new();
        let (handler, _log) = FakeHandler::new();
        let mut svc = service(&api, &state, handler);
        assert!(svc.poll_once().await.is_err());

        let stop = Arc::new(AtomicBool::new(true));
        assert!(svc.run(stop, 0, 0).await.is_ok());
    }
}
