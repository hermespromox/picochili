//! Microsoft Teams Bot Framework activity parser and client with cached
//! client-credentials tokens.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::channel::{encode_component, ChannelMessage};
use crate::client::{error_for_status, parse_json_body, HttpClient};
use crate::error::HttpError;

const DEFAULT_BASE_URL: &str = "https://smba.trafficmanager.net/teams";
const DEFAULT_TOKEN_BASE_URL: &str = "https://login.microsoftonline.com";
const TOKEN_SCOPE: &str = "https://api.botframework.com/.default";
/// Maximum accepted/cached access token length.
const MAX_TOKEN_BYTES: usize = 8192;
/// Upper bound on cache lifetime regardless of server `expires_in`.
const MAX_TOKEN_TTL_SECS: u64 = 86_400;
/// Refresh tokens slightly before they actually expire.
const EXPIRY_SKEW_SECS: u64 = 60;

/// Parse a Bot Framework activity; only non-bot `message` activities count.
pub fn parse_activity(body: &[u8]) -> Vec<ChannelMessage> {
    let Ok(root) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    if root.get("type").and_then(Value::as_str) != Some("message") {
        return Vec::new();
    }
    let Some(id) = root
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Vec::new();
    };
    let Some(from) = root.get("from").and_then(Value::as_object) else {
        return Vec::new();
    };
    if from
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| role.eq_ignore_ascii_case("bot"))
    {
        return Vec::new();
    }
    let Some(sender) = from
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Vec::new();
    };
    let Some(conversation) = root
        .get("conversation")
        .and_then(|conversation| conversation.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Vec::new();
    };
    let text = root.get("text").and_then(Value::as_str).unwrap_or("");
    vec![ChannelMessage {
        id: id.to_owned(),
        sender_id: sender.to_owned(),
        chat_id: conversation.to_owned(),
        text: strip_at_tags(text),
        edited: false,
    }]
}

/// Remove `<at>...</at>` mention tags and trim surrounding whitespace.
pub(crate) fn strip_at_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<at>") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        match after.find("</at>") {
            Some(end) => rest = &after[end + 5..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

/// Parse a client-credentials token response into `(access_token, expires_in)`.
pub(crate) fn parse_token_response(body: &[u8]) -> Result<(String, u64), HttpError> {
    let value = parse_json_body(body)?;
    let token = value
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            HttpError::Protocol("Teams token response missing access_token".to_owned())
        })?;
    if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
        return Err(HttpError::Protocol(
            "Teams access_token is empty or exceeds size limit".to_owned(),
        ));
    }
    let expires_in = match value.get("expires_in") {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
    .ok_or_else(|| {
        HttpError::Protocol("Teams token response missing numeric expires_in".to_owned())
    })?;
    Ok((token.to_owned(), expires_in))
}

#[derive(Debug)]
struct TokenCache {
    token: Option<String>,
    expires_at: Option<Instant>,
}

impl TokenCache {
    fn new() -> Self {
        Self {
            token: None,
            expires_at: None,
        }
    }

    fn fresh(&self, now: Instant) -> Option<&str> {
        match (&self.token, self.expires_at) {
            (Some(token), Some(expires_at)) if now < expires_at => Some(token.as_str()),
            _ => None,
        }
    }

    fn store(&mut self, token: String, expires_in_secs: u64, now: Instant) {
        let lifetime = expires_in_secs
            .min(MAX_TOKEN_TTL_SECS)
            .saturating_sub(EXPIRY_SKEW_SECS);
        if lifetime == 0 || token.is_empty() {
            self.clear();
            return;
        }
        self.token = Some(token);
        self.expires_at = Some(now + Duration::from_secs(lifetime));
    }

    fn clear(&mut self) {
        self.token = None;
        self.expires_at = None;
    }
}

/// Microsoft Teams Bot Framework client with an in-memory bounded token cache.
#[derive(Debug)]
pub struct TeamsClient {
    http: HttpClient,
    base_url: String,
    token_base_url: String,
    tenant_id: String,
    client_id: String,
    client_secret_file: String,
    cache: Mutex<TokenCache>,
}

impl TeamsClient {
    pub fn new(
        http: HttpClient,
        tenant_id: String,
        client_id: String,
        client_secret_file: String,
    ) -> Self {
        Self::with_base_url(
            http,
            DEFAULT_BASE_URL.to_owned(),
            tenant_id,
            client_id,
            client_secret_file,
        )
    }

    /// Build a client against an alternate Bot Framework base URL (proxy or tests).
    pub fn with_base_url(
        http: HttpClient,
        base_url: String,
        tenant_id: String,
        client_id: String,
        client_secret_file: String,
    ) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token_base_url: DEFAULT_TOKEN_BASE_URL.to_owned(),
            tenant_id,
            client_id,
            client_secret_file,
            cache: Mutex::new(TokenCache::new()),
        }
    }

    async fn access_token(&self) -> Result<String, HttpError> {
        let mut cache = self.cache.lock().await;
        if let Some(token) = cache.fresh(Instant::now()) {
            return Ok(token.to_owned());
        }
        let secret = std::fs::read_to_string(&self.client_secret_file)
            .map_err(|e| HttpError::Auth(format!("read Teams client secret file: {e}")))?;
        let secret = secret.trim();
        if secret.is_empty() {
            return Err(HttpError::Auth(
                "Teams client secret file is empty".to_owned(),
            ));
        }
        let url = format!(
            "{}/{}/oauth2/v2.0/token",
            self.token_base_url,
            encode_component(&self.tenant_id)
        );
        let body = format!(
            "grant_type=client_credentials&client_id={}&client_secret={}&scope={}",
            encode_component(&self.client_id),
            encode_component(secret),
            encode_component(TOKEN_SCOPE)
        )
        .into_bytes();
        let headers = vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            (
                "Content-Type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            ),
        ];
        let response = self.http.send("POST", &url, &headers, Some(body)).await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        let (token, expires_in) = parse_token_response(&response.body)?;
        cache.store(token.clone(), expires_in, Instant::now());
        Ok(token)
    }

    /// Send a plain-text message to a Bot Framework conversation.
    pub async fn send(&self, conversation_id: &str, text: &str) -> Result<(), HttpError> {
        let token = self.access_token().await?;
        let url = format!(
            "{}/v3/conversations/{}/activities",
            self.base_url,
            encode_component(conversation_id)
        );
        let encoded = serde_json::to_vec(&json!({ "type": "message", "text": text }))
            .map_err(|e| HttpError::Protocol(format!("encode Teams request: {e}")))?;
        let headers = vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Authorization".to_owned(), format!("Bearer {token}")),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ];
        let response = self
            .http
            .send("POST", &url, &headers, Some(encoded))
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            if matches!(&error, HttpError::Auth(_)) {
                self.cache.lock().await.clear();
            }
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_message_activity_and_strips_mentions() {
        let body = br#"{
            "type": "message",
            "id": "act-1",
            "from": {"id": "user-1", "name": "Alice", "role": "user"},
            "conversation": {"id": "19:abc@thread.tacv2", "conversationType": "channel"},
            "text": "<at>Pico</at> hello there"
        }"#;
        let messages = parse_activity(body);
        assert_eq!(
            messages,
            vec![ChannelMessage {
                id: "act-1".to_owned(),
                sender_id: "user-1".to_owned(),
                chat_id: "19:abc@thread.tacv2".to_owned(),
                text: "hello there".to_owned(),
                edited: false,
            }]
        );
    }

    #[test]
    fn skips_bot_roles_and_non_message_activities() {
        let bot = br#"{
            "type": "message",
            "id": "act-2",
            "from": {"id": "28:bot", "role": "bot"},
            "conversation": {"id": "c1"},
            "text": "bot reply"
        }"#;
        assert!(parse_activity(bot).is_empty());
        let typing = br#"{"type":"typing","id":"act-3","conversation":{"id":"c1"}}"#;
        assert!(parse_activity(typing).is_empty());
        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{}"[..],
            &b"{\"type\":\"message\",\"from\":{\"id\":\"u\"},\"conversation\":{\"id\":\"c\"}}"[..],
            &b"{\"type\":\"message\",\"id\":\"a\",\"conversation\":{\"id\":\"c\"}}"[..],
            &b"{\"type\":\"message\",\"id\":\"a\",\"from\":{\"id\":\"u\"}}"[..],
        ] {
            assert!(
                parse_activity(body).is_empty(),
                "body {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn strip_at_tags_handles_multiple_and_unclosed_tags() {
        assert_eq!(strip_at_tags("hello"), "hello");
        assert_eq!(strip_at_tags("<at>Bot</at> hi"), "hi");
        assert_eq!(strip_at_tags("hi <at>A</at> <at>B</at>"), "hi");
        assert_eq!(strip_at_tags("  <at>Bot</at>  "), "");
        assert_eq!(strip_at_tags("left <at>unclosed"), "left");
    }

    #[test]
    fn parses_token_response_and_rejects_bad_ones() {
        let (token, expires) = parse_token_response(
            br#"{"token_type":"Bearer","expires_in":3599,"access_token":"abc"}"#,
        )
        .expect("valid token");
        assert_eq!(token, "abc");
        assert_eq!(expires, 3599);
        let (_, expires) =
            parse_token_response(br#"{"access_token":"def","expires_in":"120"}"#).expect("string");
        assert_eq!(expires, 120);

        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{}"[..],
            &b"{\"expires_in\":3599}"[..],
            &b"{\"access_token\":\"\"}"[..],
            &b"{\"access_token\":\"x\",\"expires_in\":-1}"[..],
            &b"{\"access_token\":\"x\"}"[..],
        ] {
            let error = parse_token_response(body).expect_err("must reject");
            assert!(
                matches!(error, HttpError::Protocol(_)),
                "unexpected {error:?}"
            );
        }
        let oversized = format!(
            "{{\"access_token\":\"{}\",\"expires_in\":1}}",
            "a".repeat(MAX_TOKEN_BYTES + 1)
        );
        assert!(matches!(
            parse_token_response(oversized.as_bytes()),
            Err(HttpError::Protocol(_))
        ));
    }

    #[test]
    fn token_cache_is_bounded_and_expires() {
        let now = Instant::now();
        let mut cache = TokenCache::new();
        assert_eq!(cache.fresh(now), None);
        cache.store("tok".to_owned(), 3600, now);
        assert_eq!(cache.fresh(now), Some("tok"));
        assert_eq!(
            cache.fresh(now + Duration::from_secs(3600 - EXPIRY_SKEW_SECS)),
            None
        );
        // Short-lived tokens are not cached at all.
        cache.store("short".to_owned(), EXPIRY_SKEW_SECS, now);
        assert_eq!(cache.fresh(now), None);
        // Absurd TTLs are clamped to the maximum bound.
        cache.store("long".to_owned(), u64::MAX, now);
        assert_eq!(cache.fresh(now), Some("long"));
        assert_eq!(
            cache.fresh(now + Duration::from_secs(MAX_TOKEN_TTL_SECS)),
            None
        );
        cache.clear();
        assert_eq!(cache.fresh(now), None);
    }

    #[test]
    fn maps_send_rejection_statuses() {
        assert!(matches!(
            error_for_status(401, &[], b"invalid bearer"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(429, &[], b"throttled"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(503, &[], b"unavailable"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(404, &[], b"conversation gone"),
            Some(HttpError::Protocol(_))
        ));
    }
}
