//! Mattermost REST API chat client (`GET /posts` and `POST /posts`).

use serde_json::{json, Map, Value};

use crate::channel::{encode_component, ChannelMessage};
use crate::client::{error_for_status, parse_json_body, HttpClient};
use crate::error::HttpError;

/// Mattermost API client bound to one access token.
#[derive(Debug, Clone)]
pub struct MattermostClient {
    http: HttpClient,
    base_url: String,
    token: String,
    chat_id: String,
}

impl MattermostClient {
    /// `base_url` is the server root, for example `https://chat.example.com`.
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

    /// Fetch posts for the bound channel, returned oldest-first.
    pub async fn fetch(
        &self,
        cursor: Option<&str>,
        _limit: usize,
    ) -> Result<(Vec<ChannelMessage>, Option<String>), HttpError> {
        let mut url = format!(
            "{}/api/v4/channels/{}/posts",
            self.base_url,
            encode_component(&self.chat_id)
        );
        if let Some(cursor) = cursor {
            url.push_str("?since=");
            url.push_str(&encode_component(cursor));
        }
        let body = self.get(&url).await?;
        let (messages, newest) = parse_posts(&body, &self.chat_id)?;
        let next = newest.or_else(|| cursor.map(str::to_owned));
        Ok((messages, next))
    }

    /// Post a plain-text message to `chat_id`.
    pub async fn send(&self, chat_id: &str, text: &str) -> Result<(), HttpError> {
        let url = format!("{}/api/v4/posts", self.base_url);
        let encoded = serde_json::to_vec(&json!({
            "channel_id": chat_id,
            "message": text,
        }))
        .map_err(|e| HttpError::Protocol(format!("encode Mattermost request: {e}")))?;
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

fn parse_posts(
    body: &[u8],
    chat_id: &str,
) -> Result<(Vec<ChannelMessage>, Option<String>), HttpError> {
    let value = parse_json_body(body)?;
    let order = value
        .get("order")
        .and_then(Value::as_array)
        .ok_or_else(|| HttpError::Protocol("Mattermost response missing order array".to_owned()))?;
    let posts = value
        .get("posts")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            HttpError::Protocol("Mattermost response missing posts object".to_owned())
        })?;
    let mut messages = Vec::new();
    // Mattermost order is newest-first; callers process oldest-first.
    for id_value in order.iter().rev() {
        let id = id_value.as_str().ok_or_else(|| {
            HttpError::Protocol("Mattermost order entry is not a string".to_owned())
        })?;
        let post = posts
            .get(id)
            .and_then(Value::as_object)
            .ok_or_else(|| HttpError::Protocol(format!("Mattermost post {id} missing")))?;
        let post_id = field_str(post, "id", "Mattermost post")?;
        let user_id = field_str(post, "user_id", "Mattermost post")?;
        let message = field_str(post, "message", "Mattermost post")?;
        let edited = post.get("edit_at").is_some_and(edit_at_is_nonzero);
        messages.push(ChannelMessage {
            id: post_id.to_owned(),
            sender_id: user_id.to_owned(),
            chat_id: chat_id.to_owned(),
            text: message.to_owned(),
            edited,
        });
    }
    let next = messages.last().map(|message| message.id.clone());
    Ok((messages, next))
}

fn edit_at_is_nonzero(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_u64().is_some_and(|n| n != 0),
        Value::String(value) => !value.is_empty() && value != "0",
        _ => true,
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
    fn parses_posts_oldest_first() {
        let body = br#"{
            "order": ["p2", "p1"],
            "posts": {
                "p1": {"id": "p1", "user_id": "u1", "message": "first", "edit_at": 0},
                "p2": {"id": "p2", "user_id": "u2", "message": "second", "edit_at": 1700000000000}
            }
        }"#;
        let (messages, next) = parse_posts(body, "chan").expect("parse");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, "p1");
        assert_eq!(messages[0].sender_id, "u1");
        assert_eq!(messages[0].chat_id, "chan");
        assert_eq!(messages[0].text, "first");
        assert!(!messages[0].edited);
        assert_eq!(messages[1].id, "p2");
        assert!(messages[1].edited);
        assert_eq!(next.as_deref(), Some("p2"));
    }

    #[test]
    fn accepts_empty_posts_and_rejects_malformed_bodies() {
        let (messages, next) = parse_posts(br#"{"order":[],"posts":{}}"#, "chan").expect("empty");
        assert!(messages.is_empty());
        assert_eq!(next, None);

        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{}"[..],
            &b"{\"order\":[],\"posts\":[]}"[..],
            &b"{\"order\":[\"missing\"],\"posts\":{}}"[..],
            &b"{\"order\":[\"p1\"],\"posts\":{\"p1\":{\"id\":\"p1\"}}}"[..],
        ] {
            let error = parse_posts(body, "chan").expect_err("must reject");
            assert!(
                matches!(error, HttpError::Protocol(_)),
                "unexpected {error:?}"
            );
        }
    }

    #[test]
    fn maps_http_statuses_and_retry_after() {
        let headers = vec![("Retry-After".to_owned(), "11".to_owned())];
        let transient = error_for_status(429, &headers, b"rate limited").expect("429");
        assert!(
            matches!(&transient, HttpError::Transient(message) if message.contains("Retry-After: 11")),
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
            error_for_status(502, &[], b""),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(400, &[], b""),
            Some(HttpError::Protocol(_))
        ));
    }
}
