//! Injected async surfaces for the Telegram service.

use crate::runtime::BoxFuture;
use crate::telegram::{Command, RejectionKind};
use serde_json::Value;

/// Inbound media kind accepted from the owner chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Document,
}

/// Downloaded inbound media handed to the handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaAttachment {
    pub kind: MediaKind,
    pub bytes: Vec<u8>,
    pub filename: String,
    pub mime: String,
    pub caption: Option<String>,
    pub reply_to_text: Option<String>,
}

/// Inline-keyboard callback query extracted from a Telegram update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackQuery {
    /// Telegram callback query id (used for `answerCallbackQuery`).
    pub id: String,
    /// Raw `callback_data` payload.
    pub data: String,
    /// Sender user id (validated against the owner before dispatch).
    pub user_id: i64,
    /// Chat id the keyboard message belongs to.
    pub chat_id: i64,
    /// Message id carrying the keyboard (for edits).
    pub message_id: i64,
}

/// Handler answer for one callback query. The service always acknowledges the
/// callback; edit/reply fields are applied best effort.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallbackResponse {
    pub ack_text: Option<String>,
    pub show_alert: bool,
    pub edit_message: Option<String>,
    pub reply: Option<String>,
}

impl CallbackResponse {
    pub fn ack(text: impl Into<String>) -> Self {
        Self {
            ack_text: Some(text.into()),
            ..Self::default()
        }
    }

    pub fn alert(text: impl Into<String>) -> Self {
        Self {
            ack_text: Some(text.into()),
            show_alert: true,
            ..Self::default()
        }
    }
}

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

    /// Publish the bot command menu from the typed registry (best effort;
    /// default is a no-op).
    fn set_my_commands(
        &self,
        _commands: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Edit a previously sent message (plain text). Default reports that the
    /// transport does not support message editing; callers fall back to
    /// final-only delivery without duplicating the final reply.
    fn edit_message_text(
        &self,
        _chat_id: i64,
        _message_id: i64,
        _text: &str,
    ) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async {
            Err("Telegram editMessageText is not supported by this transport".to_string())
        })
    }

    /// Send a transient chat action such as `typing` (best effort; default is
    /// a no-op so transports without activity support keep working).
    fn send_chat_action(&self, _chat_id: i64, _action: &str) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Resolve a Telegram `file_id` via `getFile`. Returns the `result` object
    /// (at least `file_path`).
    fn get_file(&self, _file_id: &str) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async { Err("Telegram getFile is not supported by this transport".to_string()) })
    }

    /// Download a Telegram file returned by `getFile` (`file_path`), capped at
    /// `max_bytes`.
    fn download_file(
        &self,
        _file_path: &str,
        _max_bytes: usize,
    ) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(async {
            Err("Telegram file download is not supported by this transport".to_string())
        })
    }

    /// Acknowledge an inline-keyboard callback query (`answerCallbackQuery`).
    /// Best effort; the default is a no-op for transports without callbacks.
    fn answer_callback_query(
        &self,
        _callback_query_id: &str,
        _text: Option<&str>,
        _show_alert: bool,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Send a text message with inline keyboard buttons (rows of
    /// `(button_text, callback_data)`). Default falls back to plain text.
    fn send_message_with_keyboard(
        &self,
        chat_id: i64,
        text: &str,
        _buttons: Vec<Vec<(String, String)>>,
        _reply_to_message_id: Option<i64>,
    ) -> BoxFuture<'_, Result<Value, String>> {
        self.send_message(chat_id, text)
    }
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

    /// Handle an inbound voice/audio note after its bytes were downloaded.
    /// The handler transcribes (when configured) and returns reply text, or an
    /// empty vector when it routes the reply asynchronously.
    fn on_voice(
        &mut self,
        _audio: Vec<u8>,
        _filename: &str,
        _mime: &str,
    ) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(async { Ok(vec!["voice messages are not supported".to_string()]) })
    }

    /// Called when a voice note cannot be fetched or exceeds the download cap.
    /// Carries a bounded reason without secrets.
    fn on_voice_error(&mut self, _reason: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async { Ok(Some("voice message could not be processed".to_string())) })
    }

    /// Handle an inline-keyboard callback after owner/chat validation. The
    /// default fails closed: the callback is acknowledged with an alert and no
    /// action is executed.
    fn on_callback(
        &mut self,
        _query: CallbackQuery,
    ) -> BoxFuture<'_, Result<CallbackResponse, String>> {
        Box::pin(async { Ok(CallbackResponse::alert("this action is not available")) })
    }

    /// Called when a callback payload is malformed or cannot be decoded. Must
    /// not echo the raw payload back to the user or logs.
    fn on_callback_error(
        &mut self,
        _reason: &str,
    ) -> BoxFuture<'_, Result<CallbackResponse, String>> {
        Box::pin(async { Ok(CallbackResponse::alert("invalid or expired action")) })
    }

    /// Handle an inbound photo or document after bounded download.
    fn on_media(&mut self, _media: MediaAttachment) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(async { Ok(vec!["media messages are not supported".to_string()]) })
    }

    /// Called when inbound media is refused before or during download. Carries
    /// a bounded reason without secrets.
    fn on_media_error(&mut self, _reason: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async { Ok(Some("media message could not be processed".to_string())) })
    }
}
