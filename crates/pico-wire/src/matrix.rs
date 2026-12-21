//! Matrix client-server API chat client (`sync` and room message sends).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::channel::{encode_component, ChannelMessage};
use crate::client::{error_for_status, parse_json_body, HttpClient};
use crate::error::HttpError;

static TXN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Matrix client-server API client bound to one access token.
#[derive(Debug, Clone)]
pub struct MatrixClient {
    http: HttpClient,
    base_url: String,
    token: String,
}

impl MatrixClient {
    /// `base_url` is the homeserver root, for example
    /// `https://matrix.example.org`.
    pub fn new(http: HttpClient, base_url: String, token: String) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            token,
        }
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

    /// Fetch timeline text messages from joined rooms since `cursor`.
    pub async fn fetch(
        &self,
        cursor: Option<&str>,
        _limit: usize,
    ) -> Result<(Vec<ChannelMessage>, Option<String>), HttpError> {
        let mut url = format!("{}/_matrix/client/v3/sync?", self.base_url);
        if let Some(cursor) = cursor {
            url.push_str("since=");
            url.push_str(&encode_component(cursor));
            url.push('&');
        }
        url.push_str("timeout=0");
        let body = self.get(&url).await?;
        parse_sync(&body)
    }

    /// Send a plain-text message to room `chat_id`.
    pub async fn send(&self, chat_id: &str, text: &str) -> Result<(), HttpError> {
        let txn = next_txn_id();
        let url = format!(
            "{}/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
            self.base_url,
            encode_component(chat_id),
            encode_component(&txn)
        );
        let encoded = serde_json::to_vec(&json!({
            "msgtype": "m.text",
            "body": text,
        }))
        .map_err(|e| HttpError::Protocol(format!("encode Matrix request: {e}")))?;
        let response = self
            .http
            .send("PUT", &url, &self.headers(true), Some(encoded))
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        Ok(())
    }
}

fn next_txn_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let sequence = TXN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("picohermes-{nanos}-{sequence}")
}

fn parse_sync(body: &[u8]) -> Result<(Vec<ChannelMessage>, Option<String>), HttpError> {
    let value = parse_json_body(body)?;
    let object = value
        .as_object()
        .ok_or_else(|| HttpError::Protocol("Matrix sync response is not an object".to_owned()))?;
    let next_batch = field_str(object, "next_batch", "Matrix sync response")?;
    let mut messages = Vec::new();
    if let Some(rooms) = object.get("rooms").filter(|value| !value.is_null()) {
        let rooms = rooms
            .as_object()
            .ok_or_else(|| HttpError::Protocol("Matrix rooms is not an object".to_owned()))?;
        if let Some(join) = rooms.get("join").filter(|value| !value.is_null()) {
            let join = join.as_object().ok_or_else(|| {
                HttpError::Protocol("Matrix rooms.join is not an object".to_owned())
            })?;
            for (room_id, room) in join {
                let room = room.as_object().ok_or_else(|| {
                    HttpError::Protocol(format!("Matrix room {room_id} is not an object"))
                })?;
                let Some(timeline) = room.get("timeline").filter(|value| !value.is_null()) else {
                    continue;
                };
                let timeline = timeline.as_object().ok_or_else(|| {
                    HttpError::Protocol(format!("Matrix room {room_id} timeline is not an object"))
                })?;
                let Some(events) = timeline.get("events").filter(|value| !value.is_null()) else {
                    continue;
                };
                let events = events.as_array().ok_or_else(|| {
                    HttpError::Protocol(format!(
                        "Matrix room {room_id} timeline.events is not an array"
                    ))
                })?;
                for event in events {
                    let event = event.as_object().ok_or_else(|| {
                        HttpError::Protocol("Matrix timeline event is not an object".to_owned())
                    })?;
                    if event.get("type").and_then(Value::as_str) != Some("m.room.message") {
                        continue;
                    }
                    let content =
                        event
                            .get("content")
                            .and_then(Value::as_object)
                            .ok_or_else(|| {
                                HttpError::Protocol(
                                    "Matrix message event missing content object".to_owned(),
                                )
                            })?;
                    if content.get("msgtype").and_then(Value::as_str) != Some("m.text") {
                        continue;
                    }
                    let event_id = field_str(event, "event_id", "Matrix message event")?;
                    let sender = field_str(event, "sender", "Matrix message event")?;
                    let body = field_str(content, "body", "Matrix message content")?;
                    let edited = content
                        .get("m.relates_to")
                        .and_then(Value::as_object)
                        .and_then(|relates| relates.get("rel_type"))
                        .and_then(Value::as_str)
                        == Some("m.replace");
                    messages.push(ChannelMessage {
                        id: event_id.to_owned(),
                        sender_id: sender.to_owned(),
                        chat_id: room_id.clone(),
                        text: body.to_owned(),
                        edited,
                    });
                }
            }
        }
    }
    Ok((messages, Some(next_batch.to_owned())))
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
    fn parses_joined_room_text_messages_and_edit_flag() {
        let body = br#"{
            "next_batch": "s123",
            "rooms": {
                "join": {
                    "!room:example.org": {
                        "timeline": {
                            "events": [
                                {"type": "m.room.member", "event_id": "$m", "sender": "@a:ex"},
                                {"type": "m.room.message", "event_id": "$1", "sender": "@u1:ex",
                                 "content": {"msgtype": "m.text", "body": "hello"}},
                                {"type": "m.room.message", "event_id": "$2", "sender": "@u2:ex",
                                 "content": {"msgtype": "m.notice", "body": "notice"}},
                                {"type": "m.room.message", "event_id": "$3", "sender": "@u1:ex",
                                 "content": {"msgtype": "m.text", "body": "fixed",
                                             "m.relates_to": {"rel_type": "m.replace"}}}
                            ]
                        }
                    }
                }
            }
        }"#;
        let (messages, next) = parse_sync(body).expect("parse");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, "$1");
        assert_eq!(messages[0].sender_id, "@u1:ex");
        assert_eq!(messages[0].chat_id, "!room:example.org");
        assert_eq!(messages[0].text, "hello");
        assert!(!messages[0].edited);
        assert_eq!(messages[1].id, "$3");
        assert!(messages[1].edited);
        assert_eq!(next.as_deref(), Some("s123"));
    }

    #[test]
    fn accepts_sync_without_rooms_and_rejects_malformed_bodies() {
        let (messages, next) = parse_sync(br#"{"next_batch":"s1"}"#).expect("no rooms");
        assert!(messages.is_empty());
        assert_eq!(next.as_deref(), Some("s1"));

        let (messages, next) =
            parse_sync(br#"{"next_batch":"s2","rooms":{"join":{}}}"#).expect("empty join");
        assert!(messages.is_empty());
        assert_eq!(next.as_deref(), Some("s2"));

        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{}"[..],
            &b"[]"[..],
            &b"{\"next_batch\":\"s\" ,\"rooms\":[]}"[..],
            &b"{\"next_batch\":\"s\",\"rooms\":{\"join\":{\"!r:ex\":{\"timeline\":{\"events\":[\"bad\"]}}}}}"[..],
            &b"{\"next_batch\":\"s\",\"rooms\":{\"join\":{\"!r:ex\":{\"timeline\":{\"events\":[{\"type\":\"m.room.message\",\"content\":{\"msgtype\":\"m.text\",\"body\":\"x\"}}]}}}}}"[..],
        ] {
            let error = parse_sync(body).expect_err("must reject");
            assert!(
                matches!(error, HttpError::Protocol(_)),
                "unexpected {error:?}"
            );
        }
    }

    #[test]
    fn transaction_ids_are_unique() {
        let first = next_txn_id();
        let second = next_txn_id();
        assert_ne!(first, second);
    }

    #[test]
    fn maps_http_statuses_and_retry_after() {
        let headers = vec![("Retry-After".to_owned(), "4".to_owned())];
        let transient = error_for_status(429, &headers, b"slow").expect("429");
        assert!(
            matches!(&transient, HttpError::Transient(message) if message.contains("Retry-After: 4")),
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
