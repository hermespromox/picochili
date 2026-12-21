//! LINE Messaging API webhook parser and push client.

use serde_json::{json, Value};

use crate::channel::ChannelMessage;
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpError;

const DEFAULT_BASE_URL: &str = "https://api.line.me";

/// Parse LINE webhook `events[]`, keeping only text messages.
pub fn parse_events(body: &[u8]) -> Vec<ChannelMessage> {
    let Ok(root) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let Some(events) = root.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for event in events {
        if event.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = event.get("message").and_then(Value::as_object) else {
            continue;
        };
        if message.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let Some(id) = message
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(text) = message.get("text").and_then(Value::as_str) else {
            continue;
        };
        let source = event.get("source").and_then(Value::as_object);
        let field = |name: &str| {
            source
                .and_then(|source| source.get(name))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let user = field("userId");
        let group = field("groupId");
        let room = field("roomId");
        let Some(sender) = user.or(group).or(room) else {
            continue;
        };
        let kind = source
            .and_then(|source| source.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let chat = match kind {
            "group" => group.or(user).or(room),
            "room" => room.or(user).or(group),
            _ => user.or(group).or(room),
        };
        let Some(chat) = chat else {
            continue;
        };
        messages.push(ChannelMessage {
            id: id.to_owned(),
            sender_id: sender.to_owned(),
            chat_id: chat.to_owned(),
            text: text.to_owned(),
            edited: false,
        });
    }
    messages
}

/// LINE Messaging API client bound to one channel access token.
#[derive(Debug, Clone)]
pub struct LineClient {
    http: HttpClient,
    base_url: String,
    token: String,
}

impl LineClient {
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

    /// Push a plain-text message to a user, group or room id.
    pub async fn push(&self, to: &str, text: &str) -> Result<(), HttpError> {
        let url = format!("{}/v2/bot/message/push", self.base_url);
        let encoded = serde_json::to_vec(&json!({
            "to": to,
            "messages": [{ "type": "text", "text": text }],
        }))
        .map_err(|e| HttpError::Protocol(format!("encode LINE request: {e}")))?;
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
    fn parses_text_events_for_user_group_and_room_sources() {
        let body = br#"{
            "destination": "Ubot",
            "events": [
                {
                    "type": "message",
                    "replyToken": "r1",
                    "source": {"type": "user", "userId": "U1"},
                    "message": {"id": "m1", "type": "text", "text": "hello dm"}
                },
                {
                    "type": "message",
                    "source": {"type": "group", "groupId": "G1", "userId": "U2"},
                    "message": {"id": "m2", "type": "text", "text": "hello group"}
                },
                {
                    "type": "message",
                    "source": {"type": "room", "roomId": "R1", "userId": "U3"},
                    "message": {"id": "m3", "type": "text", "text": "hello room"}
                },
                {
                    "type": "follow",
                    "source": {"type": "user", "userId": "U4"}
                },
                {
                    "type": "message",
                    "source": {"type": "user", "userId": "U5"},
                    "message": {"id": "m4", "type": "sticker", "stickerId": "s1"}
                }
            ]
        }"#;
        let messages = parse_events(body);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].id, "m1");
        assert_eq!(messages[0].sender_id, "U1");
        assert_eq!(messages[0].chat_id, "U1");
        assert_eq!(messages[0].text, "hello dm");
        assert_eq!(messages[1].sender_id, "U2");
        assert_eq!(messages[1].chat_id, "G1");
        assert_eq!(messages[2].sender_id, "U3");
        assert_eq!(messages[2].chat_id, "R1");
    }

    #[test]
    fn falls_back_to_group_or_room_id_for_missing_user() {
        let body = br#"{
            "events": [{
                "type": "message",
                "source": {"groupId": "G2"},
                "message": {"id": "m5", "type": "text", "text": "anon"}
            }]
        }"#;
        let messages = parse_events(body);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].sender_id, "G2");
        assert_eq!(messages[0].chat_id, "G2");
    }

    #[test]
    fn rejects_empty_malformed_and_missing_fields() {
        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{}"[..],
            &b"{\"events\":{}}"[..],
            &b"{\"events\":[{\"type\":\"message\"}]}"[..],
            &b"{\"events\":[{\"type\":\"message\",\"source\":{\"userId\":\"U1\"},\"message\":{\"type\":\"text\",\"text\":\"x\"}}]}"[..],
        ] {
            assert!(
                parse_events(body).is_empty(),
                "body {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn maps_send_rejection_statuses() {
        assert!(matches!(
            error_for_status(401, &[], b"invalid token"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(500, &[], b"server"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(400, &[], b"bad request"),
            Some(HttpError::Protocol(_))
        ));
    }
}
