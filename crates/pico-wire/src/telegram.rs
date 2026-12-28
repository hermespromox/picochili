//! Minimal Telegram Bot API client (`getUpdates` and `sendMessage`).

use serde_json::{json, Value};

use crate::client::{error_for_status, parse_json_body, HttpClient};
use crate::error::HttpError;

/// Default commands published to Telegram via `setMyCommands` (name,
/// description) when no registry list is supplied. The gateway's typed
/// registry is the source of truth; a sync test keeps this table aligned.
pub const BOT_COMMANDS: &[(&str, &str)] = &[
    ("status", "Daemon status and active session"),
    ("new", "Start a new session"),
    ("reset", "Reset the conversation (start a fresh session)"),
    ("resume", "Resume a session: /resume <id>"),
    ("cancel", "Cancel the active turn"),
    (
        "verbose",
        "Set progress verbosity: /verbose off|summary|tools",
    ),
    ("streaming", "Toggle live progress edits: /streaming on|off"),
    (
        "agents",
        "Child agents: /agents list|show|stop|steer|resume",
    ),
    (
        "background",
        "Run a task in the background: /background <prompt>",
    ),
    (
        "btw",
        "Ask a side question without interrupting active work",
    ),
    (
        "task",
        "Background task status/stop/resume: /task status|stop|resume [id]",
    ),
    (
        "goal",
        "Standing goal: /goal set <objective> | <criteria> | status|pause|resume|clear",
    ),
    (
        "cron",
        "User-managed schedules: /cron list|show|add|update|pause|resume|confirm|run|remove",
    ),
    ("tasks", "Workflow board: /tasks [board] [page]"),
    (
        "aidv",
        "AIDV missions (lecture seule): /aidv list|show|tickets|verify",
    ),
    ("feature", "ouvrir une mission AIDV en phase Ask"),
    ("mode", "afficher ou changer le mode AIDV"),
    (
        "memory",
        "Owner memory: /memory show|search|add|edit|forget|pending|confirm|reject",
    ),
    ("skills", "List or inspect skills: /skills"),
    (
        "tools",
        "List or inspect available tools: /tools show <name>",
    ),
    (
        "update",
        "Update PicoChili if a newer release exists (`/update check` only checks; verified apply with rollback)",
    ),
    ("voice", "Voice replies: /voice on|off|auto"),
    ("send", "Send a workspace file: /send <path>"),
    ("help", "Show available commands or help for one topic"),
    ("start", "Show the bot introduction and commands"),
    ("version", "Show the PicoChili version"),
    ("model", "Show or switch the model for this session"),
    ("think", "Show or set the reasoning level for this session"),
    (
        "usage",
        "Show provider-reported token usage and estimated cost",
    ),
    (
        "queue",
        "Manage queued prompts (clear never cancels the active turn)",
    ),
    (
        "steer",
        "Inject guidance at the next safe tool/model boundary",
    ),
    ("sessions", "List or search sessions (metadata only, paged)"),
    (
        "rename",
        "Set or show the display name for the current session",
    ),
    (
        "retry",
        "Retry the last prompt read-only (no duplicate side effects)",
    ),
    (
        "undo",
        "Undo the last turn in context (external actions are not reverted)",
    ),
];
/// Telegram Bot API client bound to one bot token.
#[derive(Debug, Clone)]
pub struct Bot {
    http: HttpClient,
    base_url: String,
    token: String,
}

impl Bot {
    pub fn new(http: HttpClient, token: String) -> Self {
        Self::with_base_url(http, "https://api.telegram.org".to_owned(), token)
    }

    /// Build a bot against an alternate API base URL (private proxy or tests).
    pub fn with_base_url(http: HttpClient, base_url: String, token: String) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token,
        }
    }

    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base_url, self.token)
    }

    async fn post(&self, method: &str, body: Value) -> Result<Value, HttpError> {
        let encoded = serde_json::to_vec(&body)
            .map_err(|e| HttpError::Protocol(format!("encode Telegram request: {e}")))?;
        let headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
        let response = self
            .http
            .send("POST", &self.url(method), &headers, Some(encoded))
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        let value = parse_json_body(&response.body)?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            let description = value
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("Telegram API error");
            return Err(HttpError::Protocol(format!(
                "Telegram API error: {description}"
            )));
        }
        value
            .get("result")
            .cloned()
            .ok_or_else(|| HttpError::Protocol("Telegram response missing result".to_owned()))
    }

    /// Long-poll `getUpdates`; returns the raw update objects.
    pub async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
        limit: usize,
    ) -> Result<Vec<Value>, HttpError> {
        let mut body = json!({
            "timeout": timeout_secs,
            "limit": limit,
        });
        if let Some(offset) = offset {
            body["offset"] = json!(offset);
        }
        match self.post("getUpdates", body).await? {
            Value::Array(updates) => Ok(updates),
            _ => Err(HttpError::Protocol(
                "Telegram getUpdates result is not an array".to_owned(),
            )),
        }
    }

    /// Send a transient chat action (`typing`, `upload_document`, ...).
    /// Returns the Telegram `result` object (`true` on success).
    pub async fn send_chat_action(&self, chat_id: i64, action: &str) -> Result<Value, HttpError> {
        self.post(
            "sendChatAction",
            json!({
                "chat_id": chat_id,
                "action": action,
            }),
        )
        .await
    }

    /// Send a plain text message; returns the Telegram `result` object.
    pub async fn send_message(&self, chat_id: i64, text: &str) -> Result<Value, HttpError> {
        self.post(
            "sendMessage",
            json!({
                "chat_id": chat_id,
                "text": text,
            }),
        )
        .await
    }

    /// Publish an explicit command menu (name, description) via
    /// `setMyCommands`.
    pub async fn set_my_commands_list(
        &self,
        commands: &[(String, String)],
    ) -> Result<Value, HttpError> {
        self.post(
            "setMyCommands",
            json!({
                "commands": commands
                    .iter()
                    .map(|(command, description)| json!({
                        "command": command,
                        "description": description,
                    }))
                    .collect::<Vec<_>>()
            }),
        )
        .await
    }

    /// Publish the default bot command menu shown in Telegram clients.
    pub async fn set_my_commands(&self) -> Result<Value, HttpError> {
        let commands: Vec<(String, String)> = BOT_COMMANDS
            .iter()
            .map(|(command, description)| (command.to_string(), description.to_string()))
            .collect();
        self.set_my_commands_list(&commands).await
    }

    /// Send a plain text message with an inline keyboard. Each inner vector is
    /// one row of `(button_text, callback_data)` pairs.
    pub async fn send_message_with_keyboard(
        &self,
        chat_id: i64,
        text: &str,
        buttons: &[Vec<(String, String)>],
        reply_to_message_id: Option<i64>,
    ) -> Result<Value, HttpError> {
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "reply_markup": inline_keyboard_markup(buttons),
        });
        if let Some(reply_to) = reply_to_message_id {
            body["reply_to_message_id"] = json!(reply_to);
        }
        self.post("sendMessage", body).await
    }

    /// Acknowledge an inline-keyboard callback (`answerCallbackQuery`).
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
        show_alert: bool,
    ) -> Result<Value, HttpError> {
        let mut body = json!({
            "callback_query_id": callback_query_id,
        });
        if let Some(text) = text {
            body["text"] = json!(text);
        }
        if show_alert {
            body["show_alert"] = json!(true);
        }
        self.post("answerCallbackQuery", body).await
    }

    /// Replace the text of a message (optionally clearing its inline keyboard).
    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        clear_keyboard: bool,
    ) -> Result<Value, HttpError> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
        });
        if clear_keyboard {
            body["reply_markup"] = inline_keyboard_markup(&[]);
        }
        self.post("editMessageText", body).await
    }
}

/// Build Telegram `InlineKeyboardMarkup` JSON from rows of
/// `(button_text, callback_data)`. Callback data longer than the Bot API limit
/// (64 bytes) is truncated by callers; this helper keeps the shape valid.
pub fn inline_keyboard_markup(buttons: &[Vec<(String, String)>]) -> Value {
    json!({
        "inline_keyboard": buttons
            .iter()
            .map(|row| {
                row.iter()
                    .map(|(text, data)| {
                        json!({
                            "text": text,
                            "callback_data": data,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_keyboard_markup_shape_is_stable() {
        let markup = inline_keyboard_markup(&[vec![
            ("Approve".to_string(), "ap:0123456789abcdef".to_string()),
            ("Deny".to_string(), "dn:0123456789abcdef".to_string()),
        ]]);
        assert_eq!(
            markup,
            json!({
                "inline_keyboard": [[
                    {"text": "Approve", "callback_data": "ap:0123456789abcdef"},
                    {"text": "Deny", "callback_data": "dn:0123456789abcdef"}
                ]]
            })
        );
        assert_eq!(inline_keyboard_markup(&[]), json!({"inline_keyboard": []}));
    }
}
