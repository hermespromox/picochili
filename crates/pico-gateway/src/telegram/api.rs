//! Injected async surfaces for the Telegram service.

use crate::runtime::BoxFuture;
use crate::telegram::{Command, RejectionKind};
use serde_json::Value;

/// Transport used by [`super::service::TelegramService`]. The integration
/// layer adapts `pico-wire`'s Telegram client to this trait.
pub trait TelegramApi {
    fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<Value>, String>>;

    fn send_message(&self, chat_id: i64, text: &str) -> BoxFuture<'_, Result<Value, String>>;
}

/// Durable dedupe and offset persistence. Keys are update IDs only; rejected
/// update text is never passed to this trait.
pub trait DedupeStore {
    fn has_seen(&self, update_id: i64) -> BoxFuture<'_, Result<bool, String>>;
    fn record_seen(&mut self, update_id: i64) -> BoxFuture<'_, Result<(), String>>;
    fn record_rejection(
        &mut self,
        update_id: i64,
        kind: RejectionKind,
    ) -> BoxFuture<'_, Result<(), String>>;
    fn offset(&self) -> BoxFuture<'_, Result<Option<i64>, String>>;
    fn set_offset(&mut self, next_offset: i64) -> BoxFuture<'_, Result<(), String>>;
}

/// Owner callbacks. Plain text returns reply chunks; commands return an
/// optional reply. Replies are chunked again and enqueued into the outbox.
pub trait TelegramHandler {
    fn on_text(&mut self, text: &str) -> BoxFuture<'_, Result<Vec<String>, String>>;
    fn on_command(&mut self, command: Command) -> BoxFuture<'_, Result<Option<String>, String>>;
    /// Hook for `/approve <nonce>`; default reports that approvals are not
    /// configured on this handler.
    fn on_approve(&mut self, _nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move { Ok(Some("approvals are not configured".to_string())) })
    }
    /// Hook for `/deny <nonce>`.
    fn on_deny(&mut self, _nonce: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async move { Ok(Some("approvals are not configured".to_string())) })
    }
    /// Called for a malformed `/approve` or `/deny`; carries only the command
    /// name, never the rejected argument text.
    fn on_invalid_approval(&mut self, name: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let name = name.to_string();
        Box::pin(async move { Ok(Some(format!("invalid /{name} command"))) })
    }
}
