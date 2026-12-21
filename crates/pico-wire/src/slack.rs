//! Slack Web API chat client (`conversations.history` and `chat.postMessage`).

use serde_json::{json, Map, Value};

use crate::channel::{encode_component, ChannelMessage};
use crate::client::{error_for_status, parse_json_body, HttpClient};
use crate::error::HttpError;

/// Slack Web API client bound to one bot token.
#[derive(Debug, Clone)]
pub struct SlackClient {
    http: HttpClient,
    base_url: String,
    token: String,
    chat_id: String,
}

impl SlackClient {
    /// `base_url` is the API root, for example `https://slack.com/api`.
    pub fn new(http: HttpClient, base_url: String, token: String) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token,
            chat_id: String::new(),
        }
    }

    /// Bind the channel used by [`Self::fetch`] (Slack history is per-channel).
    pub fn with_chat_id(mut self, chat_id: String) -> Self {
        self.chat_id = chat_id;
        self
    }

    fn headers(&self, json_body: bool) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Authorization".to_owned(), format!("Bearer {}", self.token)),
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
            "{}/conversations.history?channel={}",
            self.base_url,
            encode_component(&self.chat_id)
        );
        if let Some(cursor) = cursor {
            url.push_str("&oldest=");
            url.push_str(&encode_component(cursor));
        }
        url.push_str(&format!("&limit={limit}"));
        let body = self.get(&url).await?;
        let (messages, newest) = parse_history(&body, &self.chat_id)?;
        let next = newest.or_else(|| cursor.map(str::to_owned));
        Ok((messages, next))
    }

    /// Post a plain-text message to `chat_id`.
    pub async fn send(&self, chat_id: &str, text: &str) -> Result<(), HttpError> {
        let url = format!("{}/chat.postMessage", self.base_url);
        let encoded = serde_json::to_vec(&json!({
            "channel": chat_id,
            "text": text,
        }))
        .map_err(|e| HttpError::Protocol(format!("encode Slack request: {e}")))?;
        let response = self
            .http
            .send("POST", &url, &self.headers(true), Some(encoded))
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        let value = parse_json_body(&response.body)?;
        check_api_ok(&value)
    }
}

fn parse_history(
    body: &[u8],
    chat_id: &str,
) -> Result<(Vec<ChannelMessage>, Option<String>), HttpError> {
    let value = parse_json_body(body)?;
    check_api_ok(&value)?;
    let raw_messages = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| HttpError::Protocol("Slack response missing messages array".to_owned()))?;
    let mut messages = Vec::new();
    for item in raw_messages {
        let object = item
            .as_object()
            .ok_or_else(|| HttpError::Protocol("Slack message is not an object".to_owned()))?;
        if object.get("bot_id").is_some_and(|value| !value.is_null()) {
            continue;
        }
        if object
            .get("subtype")
            .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
        {
            continue;
        }
        let ts = field_str(object, "ts", "Slack message")?;
        let user = field_str(object, "user", "Slack message")?;
        let text = field_str(object, "text", "Slack message")?;
        let edited = object.get("edited").is_some_and(|value| !value.is_null());
        messages.push(ChannelMessage {
            id: ts.to_owned(),
            sender_id: user.to_owned(),
            chat_id: chat_id.to_owned(),
            text: text.to_owned(),
            edited,
        });
    }
    // Slack returns newest-first; callers process oldest-first.
    messages.reverse();
    let next = messages.last().map(|message| message.id.clone());
    Ok((messages, next))
}

fn check_api_ok(value: &Value) -> Result<(), HttpError> {
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    let code = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("unknown_error");
    let message = format!("Slack API error: {code}");
    match code {
        "invalid_auth" | "not_authed" => Err(HttpError::Auth(message)),
        _ => Err(HttpError::Protocol(message)),
    }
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
    fn parses_history_oldest_first_and_skips_bot_and_subtype_messages() {
        let body = br#"{
            "ok": true,
            "messages": [
                {"ts": "30.0", "user": "UBOT", "text": "bot", "bot_id": "B1"},
                {"ts": "20.0", "user": "U2", "text": "edited", "edited": {"ts": "21.0"}},
                {"ts": "15.0", "user": "U3", "text": "joined", "subtype": "channel_join"},
                {"ts": "10.0", "user": "U1", "text": "hello"}
            ]
        }"#;
        let (messages, next) = parse_history(body, "C123").expect("parse");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, "10.0");
        assert_eq!(messages[0].sender_id, "U1");
        assert_eq!(messages[0].chat_id, "C123");
        assert_eq!(messages[0].text, "hello");
        assert!(!messages[0].edited);
        assert_eq!(messages[1].id, "20.0");
        assert!(messages[1].edited);
        assert_eq!(next.as_deref(), Some("20.0"));
    }

    #[test]
    fn rejects_empty_malformed_and_api_error_bodies() {
        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{\"ok\":true}"[..],
            &b"{\"ok\":true,\"messages\":{}}"[..],
            &b"{\"ok\":true,\"messages\":[{\"ts\":\"1\",\"user\":\"U\"}]}"[..],
        ] {
            let error = parse_history(body, "C123").expect_err("must reject");
            assert!(
                matches!(error, HttpError::Protocol(_)),
                "unexpected {error:?}"
            );
        }
        let auth = parse_history(br#"{"ok":false,"error":"invalid_auth"}"#, "C").unwrap_err();
        assert!(matches!(auth, HttpError::Auth(_)));
        let other = parse_history(br#"{"ok":false,"error":"unknown_method"}"#, "C").unwrap_err();
        assert!(matches!(other, HttpError::Protocol(_)));
    }

    #[test]
    fn maps_http_statuses_and_retry_after() {
        let headers = vec![("Retry-After".to_owned(), "7".to_owned())];
        let transient = error_for_status(429, &headers, b"slow down").expect("429");
        assert!(
            matches!(&transient, HttpError::Transient(message) if message.contains("Retry-After: 7")),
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
            error_for_status(500, &[], b""),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(404, &[], b""),
            Some(HttpError::Protocol(_))
        ));
    }
}
