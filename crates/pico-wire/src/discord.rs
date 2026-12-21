//! Discord REST chat client (`GET/POST /api/v10/channels/{id}/messages`).

use serde_json::{json, Map, Value};

use crate::channel::{encode_component, ChannelMessage};
use crate::client::{error_for_status, parse_json_body, HttpClient};
use crate::error::HttpError;

const MAX_MESSAGE_CHARS: usize = 2000;

/// Discord REST client bound to one bot token.
#[derive(Debug, Clone)]
pub struct DiscordClient {
    http: HttpClient,
    base_url: String,
    token: String,
    chat_id: String,
}

impl DiscordClient {
    /// `base_url` defaults to `https://discord.com`.
    pub fn new(http: HttpClient, base_url: String, token: String) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token,
            chat_id: String::new(),
        }
    }

    /// Bind the channel used by [`Self::fetch`].
    pub fn with_chat_id(mut self, chat_id: String) -> Self {
        self.chat_id = chat_id;
        self
    }

    fn headers(&self, json_body: bool) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Authorization".to_owned(), format!("Bot {}", self.token)),
        ];
        if json_body {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        headers
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>, HttpError> {
        let response = self
            .http
            .send("GET", url, &self.headers(false), None)
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        Ok(response.body)
    }

    /// Fetch recent messages, returned oldest-first.
    pub async fn fetch(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<ChannelMessage>, Option<String>), HttpError> {
        let mut url = format!(
            "{}/api/v10/channels/{}/messages?",
            self.base_url,
            encode_component(&self.chat_id)
        );
        if let Some(cursor) = cursor {
            url.push_str("after=");
            url.push_str(&encode_component(cursor));
            url.push('&');
        }
        url.push_str(&format!("limit={limit}"));
        let body = self.get(&url).await?;
        let (messages, newest) = parse_messages(&body, &self.chat_id)?;
        let next = newest.or_else(|| cursor.map(str::to_owned));
        Ok((messages, next))
    }

    /// Post a plain-text message to `chat_id`.
    pub async fn send(&self, chat_id: &str, text: &str) -> Result<(), HttpError> {
        check_message_length(text)?;
        let url = format!(
            "{}/api/v10/channels/{}/messages",
            self.base_url,
            encode_component(chat_id)
        );
        let encoded = serde_json::to_vec(&json!({ "content": text }))
            .map_err(|e| HttpError::Protocol(format!("encode Discord request: {e}")))?;
        let response = self
            .http
            .send("POST", &url, &self.headers(true), Some(encoded))
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        Ok(())
    }
}

fn check_message_length(text: &str) -> Result<(), HttpError> {
    if text.chars().count() > MAX_MESSAGE_CHARS {
        return Err(HttpError::Protocol(format!(
            "Discord message exceeds {MAX_MESSAGE_CHARS} characters"
        )));
    }
    Ok(())
}

fn parse_messages(
    body: &[u8],
    chat_id: &str,
) -> Result<(Vec<ChannelMessage>, Option<String>), HttpError> {
    let value = parse_json_body(body)?;
    let raw_messages = value
        .as_array()
        .ok_or_else(|| HttpError::Protocol("Discord response is not an array".to_owned()))?;
    let mut messages = Vec::new();
    for item in raw_messages {
        let object = item
            .as_object()
            .ok_or_else(|| HttpError::Protocol("Discord message is not an object".to_owned()))?;
        let id = field_str(object, "id", "Discord message")?;
        let author = object
            .get("author")
            .and_then(Value::as_object)
            .ok_or_else(|| HttpError::Protocol("Discord message missing author".to_owned()))?;
        let sender_id = field_str(author, "id", "Discord author")?;
        let content = field_str(object, "content", "Discord message")?;
        let edited = object
            .get("edited_timestamp")
            .is_some_and(|value| !value.is_null());
        messages.push(ChannelMessage {
            id: id.to_owned(),
            sender_id: sender_id.to_owned(),
            chat_id: chat_id.to_owned(),
            text: content.to_owned(),
            edited,
        });
    }
    // Discord returns newest-first; callers process oldest-first.
    messages.reverse();
    let next = messages.last().map(|message| message.id.clone());
    Ok((messages, next))
}

fn field_str<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    context: &str,
) -> Result<&'a str, HttpError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| HttpError::Protocol(format!("{context} missing string field {key}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_messages_chronologically() {
        let body = br#"[
            {"id": "2", "author": {"id": "u2"}, "content": "second", "edited_timestamp": "2026-01-01T00:00:00Z"},
            {"id": "1", "author": {"id": "u1"}, "content": "first", "edited_timestamp": null}
        ]"#;
        let (messages, next) = parse_messages(body, "chan").expect("parse");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, "1");
        assert_eq!(messages[0].sender_id, "u1");
        assert_eq!(messages[0].chat_id, "chan");
        assert_eq!(messages[0].text, "first");
        assert!(!messages[0].edited);
        assert_eq!(messages[1].id, "2");
        assert!(messages[1].edited);
        assert_eq!(next.as_deref(), Some("2"));
    }

    #[test]
    fn accepts_empty_array_and_rejects_malformed_bodies() {
        let (messages, next) = parse_messages(b"[]", "chan").expect("empty array");
        assert!(messages.is_empty());
        assert_eq!(next, None);

        for body in [
            &b""[..],
            &b"{}"[..],
            &b"not json"[..],
            &b"[{\"id\":\"1\"}]"[..],
            &b"[{\"id\":\"1\",\"author\":{},\"content\":\"x\"}]"[..],
        ] {
            let error = parse_messages(body, "chan").expect_err("must reject");
            assert!(
                matches!(error, HttpError::Protocol(_)),
                "unexpected {error:?}"
            );
        }
    }

    #[test]
    fn rejects_messages_over_2000_characters() {
        let long = "a".repeat(2001);
        let error = check_message_length(&long).expect_err("too long");
        assert!(matches!(error, HttpError::Protocol(_)));
        assert!(check_message_length(&"a".repeat(2000)).is_ok());
        let multibyte = "é".repeat(2001);
        assert!(matches!(
            check_message_length(&multibyte),
            Err(HttpError::Protocol(_))
        ));
    }

    #[test]
    fn maps_http_statuses_and_retry_after() {
        let headers = vec![("Retry-After".to_owned(), "3".to_owned())];
        let transient = error_for_status(503, &headers, b"busy").expect("503");
        assert!(
            matches!(&transient, HttpError::Transient(message) if message.contains("Retry-After: 3")),
            "unexpected {transient:?}"
        );
        assert!(matches!(
            error_for_status(401, &[], b""),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(403, &[], b""),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(429, &[], b""),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(500, &[], b""),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(400, &[], b""),
            Some(HttpError::Protocol(_))
        ));
    }
}
