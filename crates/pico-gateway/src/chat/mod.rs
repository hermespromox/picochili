//! Generic chat channel service shared by Slack, Discord, Mattermost, Matrix.
//!
//! Mirrors the Telegram service semantics (owner-only, dedupe before
//! handling, edited messages skipped, rejection without text retention)
//! while remaining provider-agnostic via injected async traits.

pub mod chunk;
pub mod service;

pub use chunk::{chunk_text, chunk_text_bytes, CHAT_MAX_BYTES};
pub use service::{ChatPollReport, ChatService};

use crate::runtime::BoxFuture;
use crate::telegram::Command;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatBatch {
    pub messages: Vec<ChatMessage>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatMessage {
    pub id: String,
    pub sender_id: String,
    pub chat_id: String,
    pub text: String,
    pub edited: bool,
}

/// Transport used by [`ChatService`]. The integration layer adapts each
/// `pico-wire` channel client to this trait.
pub trait ChatApi {
    fn fetch(&self, cursor: Option<String>) -> BoxFuture<'_, Result<ChatBatch, String>>;
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>>;
}

/// Durable dedupe and cursor persistence, keyed per channel name by the
/// implementation. Rejected message text is never passed to this trait.
pub trait ChatState {
    fn has_seen(&self, id: &str) -> BoxFuture<'_, Result<bool, String>>;
    fn record_seen(&mut self, id: &str) -> BoxFuture<'_, Result<(), String>>;
    fn cursor(&self) -> BoxFuture<'_, Result<Option<String>, String>>;
    fn set_cursor(&mut self, cursor: String) -> BoxFuture<'_, Result<(), String>>;
}

/// Owner callbacks mirroring `TelegramHandler`. Plain text returns reply
/// strings; commands return an optional reply. Replies are byte-chunked and
/// sent to the originating message's `chat_id`.
pub trait ChatHandler {
    fn on_text(&mut self, text: &str) -> BoxFuture<'_, Result<Vec<String>, String>>;
    fn on_command(&mut self, command: Command) -> BoxFuture<'_, Result<Option<String>, String>>;
    /// Hook for `/approve <nonce>`; default reports approvals are not configured.
    fn on_approve(&mut self, _nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move { Ok(Some("approvals are not configured".to_string())) })
    }
    /// Hook for `/deny <nonce>`.
    fn on_deny(&mut self, _nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move { Ok(Some("approvals are not configured".to_string())) })
    }
    /// Called for malformed `/approve` or `/deny`; carries only the command name.
    fn on_invalid_approval(&mut self, name: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let name = name.to_string();
        Box::pin(async move { Ok(Some(format!("invalid /{name} command"))) })
    }
}
