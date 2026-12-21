//! ntfy JSON polling parser and publish client.

use serde_json::Value;

use crate::channel::{encode_component, ChannelMessage};
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpError;

const DEFAULT_BASE_URL: &str = "https://ntfy.sh";
const MAX_MESSAGE_CHARS: usize = 4096;

/// Parse an ntfy `/json` response (one JSON event per line), keeping
/// `event == "message"` entries. Malformed JSON lines are protocol errors.
pub(crate) fn parse_messages(
    body: &[u8],
    requested_topic: &str,
) -> Result<Vec<ChannelMessage>, HttpError> {
    let text = std::str::from_utf8(body)
        .map_err(|_| HttpError::Protocol("ntfy response is not UTF-8".to_owned()))?;
    let mut messages = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).map_err(|e| {
            HttpError::Protocol(format!(
                "malformed ntfy event JSON on line {}: {e}",
                index + 1
            ))
        })?;
        if value.get("event").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let message = value.get("message").and_then(Value::as_str);
        let (Some(id), Some(message)) = (id, message) else {
            continue;
        };
        let topic = value
            .get("topic")
            .and_then(Value::as_str)
            .filter(|topic| !topic.is_empty())
            .unwrap_or(requested_topic);
        messages.push(ChannelMessage {
            id: id.to_owned(),
            sender_id: "ntfy".to_owned(),
            chat_id: topic.to_owned(),
            text: message.to_owned(),
            edited: false,
        });
    }
    Ok(messages)
}

fn check_message_length(text: &str) -> Result<(), HttpError> {
    if text.chars().count() > MAX_MESSAGE_CHARS {
        return Err(HttpError::Protocol(format!(
            "ntfy message exceeds {MAX_MESSAGE_CHARS} characters"
        )));
    }
    Ok(())
}

/// ntfy polling and publish client; bearer token is optional.
#[derive(Debug, Clone)]
pub struct NtfyClient {
    http: HttpClient,
    base_url: String,
    token: Option<String>,
}

impl NtfyClient {
    pub fn new(http: HttpClient, token: Option<String>) -> Self {
        Self::with_base_url(http, DEFAULT_BASE_URL.to_owned(), token)
    }

    /// Build a client against an alternate server base URL (self-hosted or tests).
    pub fn with_base_url(http: HttpClient, base_url: String, token: Option<String>) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token,
        }
    }

    fn headers(&self, content_type: Option<&str>) -> Vec<(String, String)> {
        let mut headers = vec![("Accept".to_owned(), "application/json".to_owned())];
        if let Some(token) = &self.token {
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
        if let Some(content_type) = content_type {
            headers.push(("Content-Type".to_owned(), content_type.to_owned()));
        }
        headers
    }

    /// Poll `GET {base}/{topic}/json?poll=1[&since=...]` for message events.
    pub async fn fetch(
        &self,
        topic: &str,
        since: Option<&str>,
    ) -> Result<Vec<ChannelMessage>, HttpError> {
        let mut url = format!("{}/{}/json?poll=1", self.base_url, encode_component(topic));
        if let Some(since) = since {
            url.push_str("&since=");
            url.push_str(&encode_component(since));
        }
        let response = self
            .http
            .send("GET", &url, &self.headers(None), None)
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        parse_messages(&response.body, topic)
    }

    /// Publish a plain-text notification to `topic`.
    pub async fn send(&self, topic: &str, text: &str) -> Result<(), HttpError> {
        check_message_length(text)?;
        let url = format!("{}/{}", self.base_url, encode_component(topic));
        let headers = self.headers(Some("text/plain; charset=utf-8"));
        let response = self
            .http
            .send("POST", &url, &headers, Some(text.as_bytes().to_vec()))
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
    fn parses_ndjson_messages_and_skips_other_events() {
        let body = br#"{"id":"abc123","time":1700000000,"event":"open","topic":"alerts"}
{"id":"m1","time":1700000001,"event":"message","topic":"alerts","message":"first alert"}
{"id":"m2","time":1700000002,"event":"message","topic":"alerts","message":"second alert"}
{"id":"m3","time":1700000003,"event":"keepalive","topic":"alerts"}"#;
        let messages = parse_messages(body, "alerts").expect("parse");
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0],
            ChannelMessage {
                id: "m1".to_owned(),
                sender_id: "ntfy".to_owned(),
                chat_id: "alerts".to_owned(),
                text: "first alert".to_owned(),
                edited: false,
            }
        );
        assert_eq!(messages[1].id, "m2");
        assert_eq!(messages[1].text, "second alert");
    }

    #[test]
    fn accepts_empty_body_and_rejects_malformed_json_lines() {
        assert!(parse_messages(b"", "alerts").expect("empty").is_empty());
        assert!(parse_messages(b"\n  \n", "alerts")
            .expect("blank")
            .is_empty());
        for body in [
            &b"not json\n"[..],
            &b"{\"event\":\"message\"}\nnot json"[..],
        ] {
            let error = parse_messages(body, "alerts").expect_err("must reject");
            assert!(
                matches!(error, HttpError::Protocol(_)),
                "unexpected {error:?}"
            );
        }
        // Incomplete message events are skipped rather than fatal.
        assert!(
            parse_messages(b"{\"event\":\"message\",\"message\":\"x\"}", "alerts")
                .expect("skip")
                .is_empty()
        );
        assert!(
            parse_messages(b"{\"event\":\"message\",\"id\":\"m1\"}", "alerts")
                .expect("skip")
                .is_empty()
        );
        assert!(matches!(
            parse_messages(&[0xff, 0xfe], "alerts"),
            Err(HttpError::Protocol(_))
        ));
    }

    #[test]
    fn uses_requested_topic_when_event_omits_it() {
        let body = br#"{"id":"m1","event":"message","message":"hi"}"#;
        let messages = parse_messages(body, "fallback").expect("parse");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].chat_id, "fallback");
    }

    #[test]
    fn rejects_messages_over_4096_characters() {
        assert!(check_message_length(&"a".repeat(MAX_MESSAGE_CHARS)).is_ok());
        assert!(matches!(
            check_message_length(&"a".repeat(MAX_MESSAGE_CHARS + 1)),
            Err(HttpError::Protocol(_))
        ));
        assert!(matches!(
            check_message_length(&"é".repeat(MAX_MESSAGE_CHARS + 1)),
            Err(HttpError::Protocol(_))
        ));
    }

    #[test]
    fn maps_send_rejection_statuses() {
        assert!(matches!(
            error_for_status(401, &[], b"denied"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(403, &[], b"denied"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(429, &[], b"slow down"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(500, &[], b"error"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(400, &[], b"bad"),
            Some(HttpError::Protocol(_))
        ));
    }
}
