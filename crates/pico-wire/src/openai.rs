//! OpenAI-compatible Chat Completions streaming adapter.

mod parse;

use serde_json::{Map, Value};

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
        body.insert("messages".to_owned(), Value::Array(req.messages));
        body.insert("stream".to_owned(), Value::Bool(true));
        if !req.tools.is_empty() {
            body.insert("tools".to_owned(), Value::Array(req.tools));
        }
        if let Some(max_tokens) = req.max_tokens {
            body.insert("max_tokens".to_owned(), Value::from(max_tokens));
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
