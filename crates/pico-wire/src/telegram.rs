//! Minimal Telegram Bot API client (`getUpdates` and `sendMessage`).

use serde_json::{json, Value};

use crate::client::{error_for_status, parse_json_body, HttpClient};
use crate::error::HttpError;

/// Commands published to Telegram via `setMyCommands` (name, description).
/// Must stay in sync with the gateway's `/command` parser.
pub const BOT_COMMANDS: &[(&str, &str)] = &[
    ("status", "Daemon status and active session"),
    ("new", "Start a new session"),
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
        "tools",
        "List or inspect available tools: /tools show <name>",
    ),
    (
        "update",
        "Check for a safe update (never applies automatically)",
    ),
    ("help", "Show available commands"),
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

    /// Edit the text of a previously sent message (plain text, no parse mode).
    /// Returns the Telegram `result` object.
    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
    ) -> Result<Value, HttpError> {
        self.post(
            "editMessageText",
            json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "text": text,
            }),
        )
        .await
    }

    /// Publish the bot command menu shown in Telegram clients.
    pub async fn set_my_commands(&self) -> Result<Value, HttpError> {
        self.post(
            "setMyCommands",
            json!({
                "commands": BOT_COMMANDS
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
}
