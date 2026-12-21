//! Webhook-driven chat channel processing.
//!
//! Mirrors [`ChatService`](crate::chat::ChatService) filtering and dispatch
//! semantics (owner-only, dedupe recorded before handling, edited messages
//! skipped, rejection by id only, chunked replies) for inbound messages pushed
//! by a webhook server.

use crate::chat::{chunk_text_bytes, ChatHandler, ChatMessage, ChatState, CHAT_MAX_BYTES};
use crate::runtime::BoxFuture;
use crate::telegram::{parse_approval_command, parse_command, ApprovalCommand, ApprovalParse};
use std::sync::Arc;

/// Outbound transport for webhook channel replies.
pub trait ChatSender: Send + Sync {
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>>;
}

/// Counters describing one [`WebhookChannel::process`] batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookReport {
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
    /// Reply chunks whose send failed (not fatal).
    pub send_failures: usize,
}

pub struct WebhookChannel {
    name: String,
    owner_id: String,
    chat_id: String,
    state: Box<dyn ChatState>,
    handler: Box<dyn ChatHandler>,
    sender: Arc<dyn ChatSender>,
    max_reply_bytes: usize,
}

impl WebhookChannel {
    pub fn new(
        name: String,
        owner_id: String,
        chat_id: String,
        state: Box<dyn ChatState>,
        handler: Box<dyn ChatHandler>,
        sender: Arc<dyn ChatSender>,
    ) -> Self {
        Self {
            name,
            owner_id,
            chat_id,
            state,
            handler,
            sender,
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

    /// Process one batch of inbound webhook messages in order.
    pub async fn process(&mut self, messages: Vec<ChatMessage>) -> Result<WebhookReport, String> {
        let mut report = WebhookReport::default();
        for msg in messages {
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

            // Dedupe is durable before handling so a retry replays safely.
            self.state.record_seen(&msg.id).await?;
            let replies = self.dispatch(&msg).await?;
            report.executed += 1;
            for reply in replies {
                for chunk in chunk_text_bytes(&reply, self.max_reply_bytes) {
                    match self.sender.send(msg.chat_id.clone(), chunk).await {
                        Ok(()) => report.replies_sent += 1,
                        Err(_) => report.send_failures += 1,
                    }
                }
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ChatState;
    use crate::runtime::BoxFuture;
    use crate::telegram::Command;
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[derive(Default)]
    struct StateData {
        seen: HashSet<String>,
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
        fn has_seen(&self, id: &str) -> bool {
            self.data.lock().unwrap().seen.contains(id)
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
            Box::pin(async { Ok(None) })
        }

        fn set_cursor(&mut self, _cursor: String) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Default)]
    struct SenderData {
        sent: Vec<(String, String)>,
        fail_sends: bool,
    }

    #[derive(Clone)]
    struct FakeSender {
        data: Arc<Mutex<SenderData>>,
    }

    impl FakeSender {
        fn new() -> Self {
            Self {
                data: Arc::new(Mutex::new(SenderData::default())),
            }
        }
        fn set_fail_sends(&self, fail: bool) {
            self.data.lock().unwrap().fail_sends = fail;
        }
        fn sent(&self) -> Vec<(String, String)> {
            self.data.lock().unwrap().sent.clone()
        }
    }

    impl ChatSender for FakeSender {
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

    fn channel(state: &StateHandle, sender: &FakeSender, handler: FakeHandler) -> WebhookChannel {
        WebhookChannel::new(
            "webhook".to_string(),
            "OWNER".to_string(),
            "CHAT".to_string(),
            Box::new(state.clone()),
            Box::new(handler),
            Arc::new(sender.clone()),
        )
    }

    #[tokio::test]
    async fn owner_message_reply_and_duplicate_replay_ignored() {
        let state = StateHandle::new();
        let sender = FakeSender::new();
        let (handler, log) = FakeHandler::new();
        let mut ch = channel(&state, &sender, handler);

        let report = ch.process(vec![owner_msg("m1", "hello")]).await.unwrap();
        assert_eq!(report.executed, 1);
        assert_eq!(report.replies_sent, 1);
        assert_eq!(report.duplicates, 0);
        assert_eq!(log.lock().unwrap().texts, vec!["hello"]);
        assert_eq!(
            sender.sent(),
            vec![("CHAT".to_string(), "echo:hello".to_string())]
        );
        assert!(state.has_seen("m1"));

        // Replay of the same id in a second process() call is ignored.
        let report2 = ch.process(vec![owner_msg("m1", "hello")]).await.unwrap();
        assert_eq!(report2.duplicates, 1);
        assert_eq!(report2.executed, 0);
        assert_eq!(report2.replies_sent, 0);
        assert_eq!(log.lock().unwrap().texts, vec!["hello"]);
        assert_eq!(sender.sent().len(), 1);
    }

    #[tokio::test]
    async fn wrong_sender_and_wrong_chat_rejected_without_handler() {
        let state = StateHandle::new();
        let sender = FakeSender::new();
        let (handler, log) = FakeHandler::new();
        let mut ch = channel(&state, &sender, handler);

        let report = ch
            .process(vec![
                msg("bad-sender", "INTRUDER", "CHAT", "secret text"),
                msg("bad-chat", "OWNER", "OTHER", "secret text"),
            ])
            .await
            .unwrap();
        assert_eq!(report.rejected, 2);
        assert_eq!(report.executed, 0);
        assert_eq!(report.replies_sent, 0);
        let log = log.lock().unwrap();
        assert!(log.texts.is_empty());
        assert!(log.commands.is_empty());
        assert!(log.approves.is_empty());
        assert!(sender.sent().is_empty());
        assert!(state.has_seen("bad-sender"));
        assert!(state.has_seen("bad-chat"));
    }

    #[tokio::test]
    async fn edited_message_skipped_and_marked_seen() {
        let state = StateHandle::new();
        let sender = FakeSender::new();
        let (handler, log) = FakeHandler::new();
        let mut ch = channel(&state, &sender, handler);

        let mut edited = owner_msg("m-edit", "changed");
        edited.edited = true;
        let report = ch.process(vec![edited]).await.unwrap();
        assert_eq!(report.ignored_edited, 1);
        assert_eq!(report.executed, 0);
        assert!(log.lock().unwrap().texts.is_empty());
        assert!(state.has_seen("m-edit"));
        assert!(sender.sent().is_empty());
    }

    #[tokio::test]
    async fn command_dispatch_matches_chat_service_semantics() {
        let state = StateHandle::new();
        let sender = FakeSender::new();
        let (handler, log) = FakeHandler::new();
        let mut ch = channel(&state, &sender, handler);

        let report = ch
            .process(vec![
                owner_msg("m1", "/status"),
                owner_msg("m2", "/help"),
                owner_msg("m3", "/new"),
                owner_msg("m4", "/cancel"),
                owner_msg("m5", "/approve nonce-1"),
                owner_msg("m6", "plain text"),
            ])
            .await
            .unwrap();
        assert_eq!(report.executed, 6);
        assert_eq!(report.replies_sent, 6);
        let log = log.lock().unwrap();
        assert_eq!(
            log.commands,
            vec![
                Command::Status,
                Command::Help,
                Command::New,
                Command::Cancel,
            ]
        );
        assert_eq!(log.approves, vec!["nonce-1"]);
        assert_eq!(log.texts, vec!["plain text"]);
        assert!(sender.sent().iter().all(|(chat, _)| chat == "CHAT"));
    }

    #[tokio::test]
    async fn long_reply_is_chunked_utf8_safe() {
        let state = StateHandle::new();
        let sender = FakeSender::new();
        let long = "é".repeat(5000);
        let (handler, _log) = FakeHandler::with_text_reply(long.clone());
        let mut ch = channel(&state, &sender, handler);

        let report = ch.process(vec![owner_msg("m1", "long")]).await.unwrap();
        assert_eq!(report.replies_sent, 3);
        assert_eq!(report.send_failures, 0);
        let sent = sender.sent();
        assert_eq!(sent.len(), 3);
        assert!(sent
            .iter()
            .all(|(chat, chunk)| chat == "CHAT" && chunk.len() <= CHAT_MAX_BYTES));
        let joined: String = sent.into_iter().map(|(_, chunk)| chunk).collect();
        assert_eq!(joined, long);
    }

    #[tokio::test]
    async fn sender_error_counted_not_fatal() {
        let state = StateHandle::new();
        let sender = FakeSender::new();
        sender.set_fail_sends(true);
        let (handler, log) = FakeHandler::new();
        let mut ch = channel(&state, &sender, handler);

        let report = ch
            .process(vec![owner_msg("m1", "first"), owner_msg("m2", "second")])
            .await
            .unwrap();
        assert_eq!(report.executed, 2);
        assert_eq!(report.replies_sent, 0);
        assert_eq!(report.send_failures, 2);
        assert!(state.has_seen("m1"));
        assert!(state.has_seen("m2"));
        assert_eq!(log.lock().unwrap().texts, vec!["first", "second"]);
        assert!(sender.sent().is_empty());
    }
}
