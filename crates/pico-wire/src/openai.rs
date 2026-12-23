//! OpenAI-compatible Chat Completions streaming adapter.

mod parse;

use serde_json::{Map, Value};

use crate::attach::{openai_user_content, UserContent};
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpError;
use crate::sse::SseDecoder;
use crate::stream::HttpStream;

/// Provider-neutral event emitted while streaming one completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    TextDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_fragment: String,
    },
    Usage {
        input_tokens: u32,
        output_tokens: u32,
    },
    Completion {
        finish_reason: Option<String>,
    },
}

/// One Chat Completions request.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<serde_json::Value>,
    pub tools: Vec<serde_json::Value>,
    pub max_tokens: Option<u32>,
    /// Optional multimodal override for the last user message's content.
    /// `None` (or `Some(UserContent::Text)`) keeps legacy serialization.
    pub user_content: Option<UserContent>,
    /// Optional OpenAI-style reasoning effort control (`low|medium|high`).
    pub reasoning_effort: Option<String>,
}

/// Streaming OpenAI-compatible client.
#[derive(Debug, Clone)]
pub struct OpenAiClient {
    http: HttpClient,
    base_url: String,
    api_key: String,
    event_max: usize,
}

impl OpenAiClient {
    pub fn new(http: HttpClient, base_url: String, api_key: String) -> Self {
        let event_max = http.limits().event_max;
        Self {
            http,
            base_url,
            api_key,
            event_max,
        }
    }

    /// POST `{base_url}/chat/completions` with `stream=true` and invoke
    /// `on_event` in stream order.
    pub async fn stream_chat(
        &self,
        req: ChatRequest,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), HttpError> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut body = Map::new();
        body.insert("model".to_owned(), Value::String(req.model));
        body.insert(
            "messages".to_owned(),
            Value::Array(apply_user_content(req.messages, req.user_content.as_ref())),
        );
        body.insert("stream".to_owned(), Value::Bool(true));
        if !req.tools.is_empty() {
            body.insert("tools".to_owned(), Value::Array(req.tools));
        }
        if let Some(max_tokens) = req.max_tokens {
            body.insert("max_tokens".to_owned(), Value::from(max_tokens));
        }
        if let Some(effort) = req.reasoning_effort {
            body.insert("reasoning_effort".to_owned(), Value::String(effort));
        }
        let encoded = serde_json::to_vec(&Value::Object(body))
            .map_err(|e| HttpError::Protocol(format!("encode chat request: {e}")))?;
        let headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "text/event-stream".to_owned()),
            (
                "Authorization".to_owned(),
                format!("Bearer {}", self.api_key),
            ),
        ];
        let mut stream = self
            .http
            .send_stream("POST", &url, &headers, Some(encoded))
            .await?;
        let status = stream.status();
        if !(200..300).contains(&status) {
            let snippet = read_snippet(&mut stream, 512).await;
            return Err(error_for_status(status, stream.headers(), &snippet)
                .unwrap_or_else(|| HttpError::Protocol(format!("HTTP {status}"))));
        }

        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        let mut done = false;
        while let Some(chunk) = stream.next_chunk().await? {
            events.clear();
            decoder
                .feed_into(&chunk, &mut events)
                .map_err(|e| HttpError::Protocol(format!("SSE decode failed: {e}")))?;
            for event in events.drain(..) {
                if event.data.len() > self.event_max {
                    return Err(HttpError::Protocol(format!(
                        "SSE event exceeds {} bytes",
                        self.event_max
                    )));
                }
                if parse::handle_event(&event.data, on_event)? {
                    done = true;
                    break;
                }
            }
            if done {
                break;
            }
        }
        if !done {
            decoder
                .finish()
                .map_err(|e| HttpError::Protocol(format!("SSE stream ended early: {e}")))?;
        }
        Ok(())
    }
}

/// Replace the last user message's content with the OpenAI serialization of
/// `content`, or append a user message when none exists.
fn apply_user_content(mut messages: Vec<Value>, content: Option<&UserContent>) -> Vec<Value> {
    let Some(content) = content else {
        return messages;
    };
    let serialized = openai_user_content(content);
    let last_user = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    match last_user {
        Some(idx) => {
            if let Some(object) = messages[idx].as_object_mut() {
                object.insert("content".to_owned(), serialized);
            }
        }
        None => messages.push(serde_json::json!({"role": "user", "content": serialized})),
    }
    messages
}

async fn read_snippet(stream: &mut HttpStream, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < max {
        match stream.next_chunk().await {
            Ok(Some(chunk)) => {
                let take = (max - out.len()).min(chunk.len());
                out.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            _ => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attach::{Attachment, ContentPart};
    use serde_json::json;

    #[test]
    fn apply_user_content_none_and_text_keep_messages_identical() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "old"}),
            json!({"role": "assistant", "content": "ok"}),
            json!({"role": "user", "content": "hi"}),
        ];
        assert_eq!(apply_user_content(messages.clone(), None), messages);
        assert_eq!(
            apply_user_content(messages.clone(), Some(&UserContent::Text("hi".to_owned()))),
            messages
        );
    }

    #[test]
    fn apply_user_content_serializes_image_parts() {
        let messages = vec![json!({"role": "user", "content": "hi"})];
        let content = UserContent::Parts(vec![
            ContentPart::Text {
                text: "look".to_owned(),
            },
            ContentPart::Image {
                attachment: Attachment {
                    id: "abc".to_owned(),
                    media_type: "image/png".to_owned(),
                    data_base64: "iVBORw0KGgo=".to_owned(),
                    name: None,
                    size_bytes: 8,
                },
            },
        ]);
        let out = apply_user_content(messages, Some(&content));
        assert_eq!(
            out,
            vec![json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "look"},
                    {
                        "type": "image_url",
                        "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}
                    }
                ]
            })]
        );
    }

    #[test]
    fn apply_user_content_appends_when_no_user_message() {
        let messages = vec![json!({"role": "system", "content": "sys"})];
        let out = apply_user_content(messages, Some(&UserContent::Text("hi".to_owned())));
        assert_eq!(out.len(), 2);
        assert_eq!(out[1], json!({"role": "user", "content": "hi"}));
    }
}
