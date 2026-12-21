//! Google Chat event parser and message client.

use serde_json::{json, Value};

use crate::channel::ChannelMessage;
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpError;

const DEFAULT_BASE_URL: &str = "https://chat.googleapis.com";

/// Parse a Google Chat `MESSAGE` event.
///
/// Only native Chat envelope shape (`type`, `message`, optional `space`) is
/// handled; bot-authored messages and non-message events yield no entries.
pub fn parse_event(body: &[u8]) -> Vec<ChannelMessage> {
    let Ok(root) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    if root.get("type").and_then(Value::as_str) != Some("MESSAGE") {
        return Vec::new();
    }
    let Some(message) = root.get("message").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(id) = message
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return Vec::new();
    };
    let Some(sender) = message.get("sender").and_then(Value::as_object) else {
        return Vec::new();
    };
    if sender
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("BOT"))
    {
        return Vec::new();
    }
    let Some(sender_name) = sender
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return Vec::new();
    };
    let space_name = message
        .get("space")
        .and_then(|space| space.get("name"))
        .and_then(Value::as_str)
        .or_else(|| {
            root.get("space")
                .and_then(|space| space.get("name"))
                .and_then(Value::as_str)
        })
        .filter(|name| !name.is_empty());
    let Some(space) = space_name else {
        return Vec::new();
    };
    let text = message.get("text").and_then(Value::as_str).unwrap_or("");
    let edited = match (
        message.get("createTime").and_then(Value::as_str),
        message.get("lastUpdateTime").and_then(Value::as_str),
    ) {
        (Some(created), Some(updated)) => created != updated,
        _ => false,
    };
    vec![ChannelMessage {
        id: id.to_owned(),
        sender_id: sender_name.to_owned(),
        chat_id: space.to_owned(),
        text: text.to_owned(),
        edited,
    }]
}

/// Google Chat API client bound to one bearer token.
#[derive(Debug, Clone)]
pub struct GoogleChatClient {
    http: HttpClient,
    base_url: String,
    token: String,
}

impl GoogleChatClient {
    pub fn new(http: HttpClient, token: String) -> Self {
        Self::with_base_url(http, DEFAULT_BASE_URL.to_owned(), token)
    }

    /// Build a client against an alternate API base URL (proxy or tests).
    pub fn with_base_url(http: HttpClient, base_url: String, token: String) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token,
        }
    }

    fn headers(&self) -> Vec<(String, String)> {
        vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Authorization".to_owned(), format!("Bearer {}", self.token)),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ]
    }

    /// Send a plain-text message to `space` (for example `spaces/AAA`).
    pub async fn send(&self, space: &str, text: &str) -> Result<(), HttpError> {
        let space = space.trim_start_matches('/');
        let url = format!("{}/v1/{space}/messages", self.base_url);
        let encoded = serde_json::to_vec(&json!({ "text": text }))
            .map_err(|e| HttpError::Protocol(format!("encode Google Chat request: {e}")))?;
        let response = self
            .http
            .send("POST", &url, &self.headers(), Some(encoded))
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_native_message_event_and_detects_edits() {
        let body = br#"{
            "type": "MESSAGE",
            "message": {
                "name": "spaces/AAA/messages/BBB",
                "sender": {"name": "users/123", "type": "HUMAN"},
                "space": {"name": "spaces/AAA"},
                "text": "hello chat",
                "createTime": "2026-01-01T00:00:00Z",
                "lastUpdateTime": "2026-01-01T00:01:00Z"
            },
            "space": {"name": "spaces/AAA"}
        }"#;
        let messages = parse_event(body);
        assert_eq!(
            messages,
            vec![ChannelMessage {
                id: "spaces/AAA/messages/BBB".to_owned(),
                sender_id: "users/123".to_owned(),
                chat_id: "spaces/AAA".to_owned(),
                text: "hello chat".to_owned(),
                edited: true,
            }]
        );

        let unedited = br#"{
            "type": "MESSAGE",
            "message": {
                "name": "spaces/AAA/messages/CCC",
                "sender": {"name": "users/456"},
                "space": {"name": "spaces/AAA"},
                "text": "same",
                "createTime": "2026-01-01T00:00:00Z",
                "lastUpdateTime": "2026-01-01T00:00:00Z"
            }
        }"#;
        let messages = parse_event(unedited);
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].edited);
    }

    #[test]
    fn skips_bots_non_message_events_and_malformed_bodies() {
        let bot = br#"{
            "type": "MESSAGE",
            "message": {
                "name": "spaces/AAA/messages/BOT",
                "sender": {"name": "users/bot", "type": "BOT"},
                "space": {"name": "spaces/AAA"},
                "text": "bot text"
            }
        }"#;
        assert!(parse_event(bot).is_empty());
        let added = br#"{"type":"ADDED_TO_SPACE","space":{"name":"spaces/AAA"}}"#;
        assert!(parse_event(added).is_empty());
        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{}"[..],
            &b"{\"type\":\"MESSAGE\"}"[..],
            &b"{\"type\":\"MESSAGE\",\"message\":{\"name\":\"m\",\"sender\":{\"name\":\"u\"}}}"[..],
        ] {
            assert!(
                parse_event(body).is_empty(),
                "body {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn maps_send_rejection_statuses() {
        assert!(matches!(
            error_for_status(401, &[], b"unauthorized"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(403, &[], b"forbidden"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(429, &[], b"quota"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(500, &[], b"server"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(404, &[], b"missing"),
            Some(HttpError::Protocol(_))
        ));
    }
}
