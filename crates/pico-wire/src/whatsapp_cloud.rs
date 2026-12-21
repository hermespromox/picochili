//! WhatsApp Cloud API webhook parser and text-message client.

use serde_json::{json, Value};

use crate::channel::ChannelMessage;
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpError;

const DEFAULT_BASE_URL: &str = "https://graph.facebook.com/v20.0";

/// Parse a WhatsApp Cloud webhook body, ignoring delivery/read statuses.
///
/// Malformed JSON or malformed entries yield an empty result (webhooks are
/// best-effort dispatch paths and must not panic on hostile bodies).
pub fn parse_webhook(body: &[u8]) -> Vec<ChannelMessage> {
    let Ok(root) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let Some(entries) = root.get("entry").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for entry in entries {
        let Some(changes) = entry.get("changes").and_then(Value::as_array) else {
            continue;
        };
        for change in changes {
            let Some(value) = change.get("value").and_then(Value::as_object) else {
                continue;
            };
            let Some(raw_messages) = value.get("messages").and_then(Value::as_array) else {
                continue;
            };
            for raw in raw_messages {
                let Some(object) = raw.as_object() else {
                    continue;
                };
                let Some(id) = object.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(from) = object.get("from").and_then(Value::as_str) else {
                    continue;
                };
                if id.is_empty() || from.is_empty() {
                    continue;
                }
                let text = object
                    .get("text")
                    .and_then(|text| text.get("body"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                messages.push(ChannelMessage {
                    id: id.to_owned(),
                    sender_id: from.to_owned(),
                    chat_id: from.to_owned(),
                    text: text.to_owned(),
                    edited: false,
                });
            }
        }
    }
    messages
}

/// WhatsApp Cloud API client bound to one phone number and bearer token.
#[derive(Debug, Clone)]
pub struct WhatsAppCloudClient {
    http: HttpClient,
    base_url: String,
    phone_number_id: String,
    token: String,
}

impl WhatsAppCloudClient {
    /// Build a client for the default Graph API version (`v20.0`).
    pub fn new(http: HttpClient, phone_number_id: String, token: String) -> Self {
        Self::with_base_url(http, DEFAULT_BASE_URL.to_owned(), phone_number_id, token)
    }

    /// Build a client against an alternate API base URL (proxy or tests).
    pub fn with_base_url(
        http: HttpClient,
        base_url: String,
        phone_number_id: String,
        token: String,
    ) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            phone_number_id,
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

    /// Send a plain-text message to recipient `to` (wa_id / phone number).
    pub async fn send(&self, to: &str, text: &str) -> Result<(), HttpError> {
        let url = format!("{}/{}/messages", self.base_url, self.phone_number_id);
        let encoded = serde_json::to_vec(&json!({
            "messaging_product": "whatsapp",
            "to": to,
            "type": "text",
            "text": { "body": text },
        }))
        .map_err(|e| HttpError::Protocol(format!("encode WhatsApp request: {e}")))?;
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
    fn parses_text_messages_and_ignores_statuses() {
        let body = br#"{
            "object": "whatsapp_business_account",
            "entry": [{
                "id": "WABA1",
                "changes": [{
                    "field": "messages",
                    "value": {
                        "messaging_product": "whatsapp",
                        "metadata": {"phone_number_id": "123"},
                        "messages": [
                            {"id": "wamid.1", "from": "15551230001", "timestamp": "1", "type": "text",
                             "text": {"body": "hello"}},
                            {"id": "wamid.2", "from": "15551230002", "timestamp": "2", "type": "text",
                             "text": {"body": "second"}}
                        ],
                        "statuses": [
                            {"id": "wamid.0", "status": "delivered", "recipient_id": "15551230001"}
                        ]
                    }
                }]
            }]
        }"#;
        let messages = parse_webhook(body);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0],
            ChannelMessage {
                id: "wamid.1".to_owned(),
                sender_id: "15551230001".to_owned(),
                chat_id: "15551230001".to_owned(),
                text: "hello".to_owned(),
                edited: false,
            }
        );
        assert_eq!(messages[1].id, "wamid.2");
        assert_eq!(messages[1].text, "second");
    }

    #[test]
    fn skips_status_only_and_malformed_payloads() {
        let status_only = br#"{
            "entry": [{"changes": [{"value": {"statuses": [{"id": "wamid.0"}]}}]}]
        }"#;
        assert!(parse_webhook(status_only).is_empty());
        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{}"[..],
            &b"[]"[..],
            &b"{\"entry\":\"nope\"}"[..],
            &b"{\"entry\":[{\"changes\":[{\"value\":{\"messages\":[{\"from\":\"1\"}]}}]}]}"[..],
            &b"{\"entry\":[{\"changes\":[{\"value\":{\"messages\":[{\"id\":\"1\"}]}}]}]}"[..],
        ] {
            assert!(
                parse_webhook(body).is_empty(),
                "body {:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn maps_send_rejection_statuses() {
        let headers = vec![("Retry-After".to_owned(), "5".to_owned())];
        let transient = error_for_status(429, &headers, b"rate limited").expect("429");
        assert!(matches!(transient, HttpError::Transient(ref m) if m.contains("Retry-After: 5")));
        assert!(matches!(
            error_for_status(401, &[], b"bad token"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(500, &[], b"boom"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(400, &[], b"bad request"),
            Some(HttpError::Protocol(_))
        ));
    }
}
