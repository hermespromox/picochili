//! Anthropic Messages API streaming adapter.
//!
//! Translates the common OpenAI-shaped [`ChatRequest`] into an Anthropic
//! `/v1/messages` request and maps the SSE stream back to [`ProviderEvent`].

use serde_json::{json, Map, Value};

use crate::attach::{anthropic_user_content, UserContent};
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpError;
use crate::openai::{ChatRequest, ProviderEvent};
use crate::sse::SseDecoder;
use crate::stream::HttpStream;

const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Streaming Anthropic Messages client.
#[derive(Debug, Clone)]
pub struct AnthropicClient {
    http: HttpClient,
    base_url: String,
    api_key: String,
    event_max: usize,
}

impl AnthropicClient {
    pub fn new(http: HttpClient, base_url: String, api_key: String) -> Self {
        let event_max = http.limits().event_max;
        Self {
            http,
            base_url,
            api_key,
            event_max,
        }
    }

    /// POST `{base_url}/v1/messages` with `stream=true` and invoke `on_event`
    /// in stream order.
    pub async fn stream_chat(
        &self,
        req: ChatRequest,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), HttpError> {
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let body = build_body(&req)?;
        let encoded = serde_json::to_vec(&body)
            .map_err(|e| HttpError::Protocol(format!("encode anthropic request: {e}")))?;
        let headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "text/event-stream".to_owned()),
            ("x-api-key".to_owned(), self.api_key.clone()),
            ("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned()),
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
        let mut parser = AnthropicParser::new();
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
                if parser.handle_event(&event.data, on_event)? {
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

/// Translate a common [`ChatRequest`] into an Anthropic Messages request body.
pub(crate) fn build_body(req: &ChatRequest) -> Result<Value, HttpError> {
    let user_override = req.user_content.as_ref().map(|content| match content {
        UserContent::Text(text) => Value::String(text.clone()),
        UserContent::Parts(_) => Value::Array(anthropic_user_content(content)),
    });
    let messages_owned: Option<Vec<Value>> = match &user_override {
        Some(serialized) => {
            let mut messages = req.messages.clone();
            if !messages
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            {
                messages.push(json!({"role": "user", "content": serialized}));
            }
            Some(messages)
        }
        None => None,
    };
    let source_messages = messages_owned.as_deref().unwrap_or(&req.messages);
    let (messages, system) = translate_messages(source_messages, user_override.as_ref())?;
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(req.model.clone()));
    body.insert(
        "max_tokens".to_owned(),
        Value::from(req.max_tokens.unwrap_or(1024)),
    );
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("messages".to_owned(), Value::Array(messages));
    if let Some(system) = system {
        if !system.is_empty() {
            body.insert("system".to_owned(), Value::String(system));
        }
    }
    if !req.tools.is_empty() {
        let tools = translate_tools(&req.tools)?;
        if !tools.is_empty() {
            body.insert("tools".to_owned(), Value::Array(tools));
        }
    }
    Ok(Value::Object(body))
}

fn translate_messages(
    messages: &[Value],
    user_override: Option<&Value>,
) -> Result<(Vec<Value>, Option<String>), HttpError> {
    let mut out = Vec::new();
    let mut system_parts: Vec<String> = Vec::new();
    let last_user = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    for (index, message) in messages.iter().enumerate() {
        let object = message
            .as_object()
            .ok_or_else(|| HttpError::Protocol("message is not an object".to_owned()))?;
        let role = object
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| HttpError::Protocol("message role missing".to_owned()))?;
        match role {
            "system" | "developer" => {
                let text = extract_text(object.get("content"))?;
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            "user" => {
                let content = if Some(index) == last_user {
                    // Pre-serialized override (anthropic blocks or legacy string).
                    match user_override {
                        Some(value) => value.clone(),
                        None => match object.get("content") {
                            Some(Value::Array(parts)) => translate_text_parts(parts)?,
                            Some(Value::String(text)) => Value::String(text.clone()),
                            None | Some(Value::Null) => Value::String(String::new()),
                            Some(_) => {
                                return Err(HttpError::Protocol(
                                    "user message content is not a string or array".to_owned(),
                                ))
                            }
                        },
                    }
                } else {
                    match object.get("content") {
                        Some(Value::Array(parts)) => translate_text_parts(parts)?,
                        Some(Value::String(text)) => Value::String(text.clone()),
                        None | Some(Value::Null) => Value::String(String::new()),
                        Some(_) => {
                            return Err(HttpError::Protocol(
                                "user message content is not a string or array".to_owned(),
                            ))
                        }
                    }
                };
                out.push(json!({"role": "user", "content": content}));
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                match object.get("content") {
                    Some(Value::String(text)) => {
                        if !text.is_empty() {
                            blocks.push(json!({"type": "text", "text": text}));
                        }
                    }
                    Some(Value::Array(parts)) => {
                        let content = translate_text_parts(parts)?;
                        if let Value::Array(text_blocks) = content {
                            blocks.extend(text_blocks);
                        }
                    }
                    None | Some(Value::Null) => {}
                    Some(_) => {
                        return Err(HttpError::Protocol(
                            "assistant message content is not a string or array".to_owned(),
                        ))
                    }
                }
                if let Some(tool_calls) = object.get("tool_calls") {
                    if !tool_calls.is_null() {
                        let calls = tool_calls.as_array().ok_or_else(|| {
                            HttpError::Protocol("assistant tool_calls is not an array".to_owned())
                        })?;
                        for call in calls {
                            blocks.push(translate_tool_call(call)?);
                        }
                    }
                }
                if !blocks.is_empty() {
                    out.push(json!({"role": "assistant", "content": blocks}));
                }
            }
            "tool" => {
                let tool_use_id = object
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let content = match object.get("content") {
                    Some(Value::String(text)) => text.clone(),
                    None | Some(Value::Null) => String::new(),
                    Some(other) => other.to_string(),
                };
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": content,
                });
                out.push(json!({"role": "user", "content": [block]}));
            }
            other => {
                return Err(HttpError::Protocol(format!(
                    "unsupported message role for anthropic: {other}"
                )))
            }
        }
    }
    let system = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };
    Ok((out, system))
}

fn extract_text(content: Option<&Value>) -> Result<String, HttpError> {
    match content {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(parts)) => {
            let mut texts = Vec::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    texts.push(text.to_owned());
                }
            }
            Ok(texts.join("\n"))
        }
        None | Some(Value::Null) => Ok(String::new()),
        Some(_) => Ok(String::new()),
    }
}

fn translate_text_parts(parts: &[Value]) -> Result<Value, HttpError> {
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            Value::String(text) => blocks.push(json!({"type": "text", "text": text})),
            Value::Object(object) => {
                if object.get("type").and_then(Value::as_str) == Some("text")
                    || object.contains_key("text")
                {
                    let text = object
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    blocks.push(json!({"type": "text", "text": text}));
                } else {
                    return Err(HttpError::Protocol(format!(
                        "unsupported content part for anthropic: {}",
                        Value::Object(object.clone())
                    )));
                }
            }
            _ => {
                return Err(HttpError::Protocol(
                    "content part is not an object".to_owned(),
                ))
            }
        }
    }
    Ok(Value::Array(blocks))
}

fn translate_tool_call(call: &Value) -> Result<Value, HttpError> {
    let object = call
        .as_object()
        .ok_or_else(|| HttpError::Protocol("tool_call is not an object".to_owned()))?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| HttpError::Protocol("tool_call id missing".to_owned()))?;
    let function = object
        .get("function")
        .and_then(Value::as_object)
        .ok_or_else(|| HttpError::Protocol("tool_call function missing".to_owned()))?;
    let name = function
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| HttpError::Protocol("tool_call function name missing".to_owned()))?;
    let arguments = match function.get("arguments") {
        Some(Value::String(raw)) if !raw.trim().is_empty() => serde_json::from_str::<Value>(raw)
            .map_err(|e| HttpError::Protocol(format!("tool_call arguments are not JSON: {e}")))?,
        Some(Value::String(_)) | None | Some(Value::Null) => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => {
            return Err(HttpError::Protocol(
                "tool_call arguments is not a string or object".to_owned(),
            ))
        }
    };
    Ok(json!({
        "type": "tool_use",
        "id": id,
        "name": name,
        "input": arguments,
    }))
}

fn translate_tools(tools: &[Value]) -> Result<Vec<Value>, HttpError> {
    let mut out = Vec::new();
    for tool in tools {
        let Some(function) = tool.get("function") else {
            if tool.get("name").is_some() {
                // Already in Anthropic shape or a bare function declaration.
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| HttpError::Protocol("tool name missing".to_owned()))?;
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let schema = tool
                    .get("parameters")
                    .or_else(|| tool.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                out.push(json!({
                    "name": name,
                    "description": description,
                    "input_schema": schema,
                }));
            }
            continue;
        };
        if tool
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t != "function")
        {
            continue;
        }
        let function = function
            .as_object()
            .ok_or_else(|| HttpError::Protocol("tool function is not an object".to_owned()))?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| HttpError::Protocol("tool function name missing".to_owned()))?;
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let schema = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        out.push(json!({
            "name": name,
            "description": description,
            "input_schema": schema,
        }));
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct ToolBlock {
    call_index: usize,
    id: Option<String>,
    name: Option<String>,
    first_fragment: bool,
}

/// Incremental Anthropic SSE event parser.
#[derive(Debug, Default)]
pub(crate) struct AnthropicParser {
    input_tokens: u32,
    usage_seen: bool,
    next_tool_index: usize,
    blocks: Vec<Option<ToolBlock>>,
}

impl AnthropicParser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Handle one SSE `data:` payload. Returns `true` on `message_stop`.
    pub(crate) fn handle_event(
        &mut self,
        data: &str,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<bool, HttpError> {
        let text = data.trim();
        if text.is_empty() {
            return Ok(false);
        }
        let value: Value = serde_json::from_str(text)
            .map_err(|e| HttpError::Protocol(format!("malformed anthropic JSON: {e}")))?;
        let object = value
            .as_object()
            .ok_or_else(|| HttpError::Protocol("anthropic event is not an object".to_owned()))?;
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| HttpError::Protocol("anthropic event type missing".to_owned()))?;
        match kind {
            "message_start" => {
                if let Some(usage) = object
                    .get("message")
                    .and_then(|m| m.get("usage"))
                    .and_then(Value::as_object)
                {
                    self.note_input_tokens(usage)?;
                }
                Ok(false)
            }
            "content_block_start" => {
                self.on_block_start(object, on_event)?;
                Ok(false)
            }
            "content_block_delta" => {
                self.on_block_delta(object, on_event)?;
                Ok(false)
            }
            "content_block_stop" => Ok(false),
            "message_delta" => {
                self.on_message_delta(object, on_event)?;
                Ok(false)
            }
            "message_stop" => Ok(true),
            "ping" => Ok(false),
            "error" => Err(map_error(object.get("error"))),
            other => Err(HttpError::Protocol(format!(
                "unknown anthropic event type: {other}"
            ))),
        }
    }

    fn note_input_tokens(&mut self, usage: &Map<String, Value>) -> Result<(), HttpError> {
        if let Some(tokens) = usage.get("input_tokens") {
            if !tokens.is_null() {
                let input = u32::try_from(tokens.as_u64().ok_or_else(|| {
                    HttpError::Protocol("usage input_tokens is not an integer".to_owned())
                })?)
                .map_err(|_| HttpError::Protocol("usage input_tokens out of range".to_owned()))?;
                self.input_tokens = input;
                self.usage_seen = true;
            }
        }
        Ok(())
    }

    fn block_index(object: &Map<String, Value>) -> Result<usize, HttpError> {
        let index = object.get("index").and_then(Value::as_u64).ok_or_else(|| {
            HttpError::Protocol("content block index missing or not an integer".to_owned())
        })?;
        usize::try_from(index)
            .map_err(|_| HttpError::Protocol("content block index overflow".to_owned()))
    }

    fn ensure_len(&mut self, index: usize) {
        if self.blocks.len() <= index {
            self.blocks.resize(index + 1, None);
        }
    }

    fn on_block_start(
        &mut self,
        object: &Map<String, Value>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), HttpError> {
        let index = Self::block_index(object)?;
        let block = object
            .get("content_block")
            .and_then(Value::as_object)
            .ok_or_else(|| HttpError::Protocol("content_block is not an object".to_owned()))?;
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| HttpError::Protocol("content_block type missing".to_owned()))?;
        match block_type {
            "text" => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        on_event(ProviderEvent::TextDelta(text.to_owned()));
                    }
                }
            }
            "tool_use" => {
                let id = block.get("id").and_then(Value::as_str).map(str::to_owned);
                let name = block.get("name").and_then(Value::as_str).map(str::to_owned);
                self.ensure_len(index);
                let call_index = self.next_tool_index;
                self.next_tool_index += 1;
                self.blocks[index] = Some(ToolBlock {
                    call_index,
                    id,
                    name,
                    first_fragment: true,
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn on_block_delta(
        &mut self,
        object: &Map<String, Value>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), HttpError> {
        let index = Self::block_index(object)?;
        let delta = object
            .get("delta")
            .and_then(Value::as_object)
            .ok_or_else(|| HttpError::Protocol("delta is not an object".to_owned()))?;
        let delta_type = delta
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| HttpError::Protocol("delta type missing".to_owned()))?;
        match delta_type {
            "text_delta" => {
                let text = delta
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| HttpError::Protocol("text_delta text missing".to_owned()))?;
                if !text.is_empty() {
                    on_event(ProviderEvent::TextDelta(text.to_owned()));
                }
            }
            "input_json_delta" => {
                let partial = delta
                    .get("partial_json")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                self.ensure_len(index);
                if self.blocks[index].is_none() {
                    let call_index = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.blocks[index] = Some(ToolBlock {
                        call_index,
                        id: None,
                        name: None,
                        first_fragment: true,
                    });
                }
                let block = self.blocks[index].as_mut().expect("block initialized");
                let (id, name) = if block.first_fragment {
                    block.first_fragment = false;
                    (block.id.clone(), block.name.clone())
                } else {
                    (None, None)
                };
                on_event(ProviderEvent::ToolCallDelta {
                    index: block.call_index,
                    id,
                    name,
                    arguments_fragment: partial,
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn on_message_delta(
        &mut self,
        object: &Map<String, Value>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), HttpError> {
        let mut output_tokens = 0u32;
        if let Some(usage) = object.get("usage").and_then(Value::as_object) {
            if usage.get("input_tokens").is_some_and(|v| !v.is_null()) {
                self.note_input_tokens(usage)?;
            }
            if let Some(tokens) = usage.get("output_tokens") {
                if !tokens.is_null() {
                    output_tokens = u32::try_from(tokens.as_u64().ok_or_else(|| {
                        HttpError::Protocol("usage output_tokens is not an integer".to_owned())
                    })?)
                    .map_err(|_| {
                        HttpError::Protocol("usage output_tokens out of range".to_owned())
                    })?;
                    self.usage_seen = true;
                }
            }
        }
        if self.usage_seen {
            on_event(ProviderEvent::Usage {
                input_tokens: self.input_tokens,
                output_tokens,
            });
        }
        if let Some(delta) = object.get("delta").and_then(Value::as_object) {
            if let Some(stop_reason) = delta.get("stop_reason") {
                match stop_reason {
                    Value::String(reason) => {
                        let mapped = match reason.as_str() {
                            "end_turn" => "stop",
                            "tool_use" => "tool_calls",
                            "max_tokens" => "length",
                            other => other,
                        };
                        on_event(ProviderEvent::Completion {
                            finish_reason: Some(mapped.to_owned()),
                        });
                    }
                    Value::Null => {}
                    _ => {
                        return Err(HttpError::Protocol(
                            "stop_reason is not a string".to_owned(),
                        ))
                    }
                }
            }
        }
        Ok(())
    }
}

fn map_error(error: Option<&Value>) -> HttpError {
    let error = match error {
        Some(Value::Object(object)) => object,
        _ => return HttpError::Protocol("provider error: unknown anthropic error".to_owned()),
    };
    let kind = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("provider error");
    match kind {
        "overloaded_error" | "rate_limit_error" => {
            HttpError::Transient(format!("anthropic {kind}: {message}"))
        }
        other => HttpError::Protocol(format!("anthropic error {other}: {message}")),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attach::ContentPart;

    fn req(messages: Vec<Value>, tools: Vec<Value>, max_tokens: Option<u32>) -> ChatRequest {
        ChatRequest {
            model: "claude-test".to_owned(),
            messages,
            tools,
            max_tokens,
            user_content: None,
            reasoning_effort: None,
        }
    }

    /// Drive the SSE decoder + parser with arbitrary fragments (no network).
    fn drive(chunks: &[&[u8]], event_max: usize) -> Result<Vec<ProviderEvent>, HttpError> {
        let mut decoder = SseDecoder::new();
        let mut parser = AnthropicParser::new();
        let mut out = Vec::new();
        let mut sse_events = Vec::new();
        let mut done = false;
        for chunk in chunks {
            sse_events.clear();
            decoder
                .feed_into(chunk, &mut sse_events)
                .map_err(|e| HttpError::Protocol(format!("SSE decode failed: {e}")))?;
            for event in sse_events.drain(..) {
                if event.data.len() > event_max {
                    return Err(HttpError::Protocol(format!(
                        "SSE event exceeds {event_max} bytes"
                    )));
                }
                if parser.handle_event(&event.data, &mut |e| out.push(e))? {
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
        Ok(out)
    }

    #[test]
    fn translates_messages_and_tools() {
        let request = req(
            vec![
                json!({"role": "system", "content": "be brief"}),
                json!({"role": "user", "content": "hi"}),
                json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}
                    }]
                }),
                json!({"role": "tool", "tool_call_id": "call_1", "content": "sunny"}),
            ],
            vec![json!({
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "weather",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
                }
            })],
            None,
        );
        let body = build_body(&request).unwrap();
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"], "be brief");
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "hi");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
        assert_eq!(messages[1]["content"][0]["id"], "call_1");
        assert_eq!(messages[1]["content"][0]["name"], "get_weather");
        assert_eq!(messages[1]["content"][0]["input"]["city"], "Paris");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1");
        assert_eq!(messages[2]["content"][0]["content"], "sunny");
        assert_eq!(body["tools"][0]["name"], "get_weather");
        assert_eq!(body["tools"][0]["description"], "weather");
        assert_eq!(
            body["tools"][0]["input_schema"]["properties"]["city"]["type"],
            "string"
        );
    }

    #[test]
    fn honors_explicit_max_tokens() {
        let body = build_body(&req(vec![], vec![], Some(256))).unwrap();
        assert_eq!(body["max_tokens"], 256);
    }

    #[test]
    fn streams_text_with_fragmented_utf8_and_completion() {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"caf\u{e9} \u{1f600}\"}}\n\n",
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"!\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        // Feed one byte at a time so multi-byte UTF-8 characters are split.
        let chunks: Vec<&[u8]> = sse.as_bytes().chunks(1).collect();
        let events = drive(&chunks, 64 * 1024).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::TextDelta("café 😀".to_owned()),
                ProviderEvent::TextDelta("!".to_owned()),
                ProviderEvent::Usage {
                    input_tokens: 12,
                    output_tokens: 5
                },
                ProviderEvent::Completion {
                    finish_reason: Some("stop".to_owned())
                },
            ]
        );
    }

    #[test]
    fn multiple_data_lines_are_joined() {
        let sse = concat!(
            "data: {\"type\":\"content_block_delta\",\n",
            "data: \"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"split\"}}\n\n",
        );
        let events = drive(&[sse.as_bytes()], 64 * 1024).unwrap();
        assert_eq!(events, vec![ProviderEvent::TextDelta("split".to_owned())]);
    }

    #[test]
    fn streams_tool_use_fragments_with_stable_index_and_id() {
        let sse = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"bash\",\"input\":{}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"ls\\\"}\"}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_2\",\"name\":\"read\",\"input\":{}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let chunks: Vec<&[u8]> = sse.as_bytes().chunks(13).collect();
        let events = drive(&chunks, 64 * 1024).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some("toolu_1".to_owned()),
                    name: Some("bash".to_owned()),
                    arguments_fragment: "{\"cmd\":".to_owned(),
                },
                ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    arguments_fragment: "\"ls\"}".to_owned(),
                },
                ProviderEvent::ToolCallDelta {
                    index: 1,
                    id: Some("toolu_2".to_owned()),
                    name: Some("read".to_owned()),
                    arguments_fragment: "{}".to_owned(),
                },
                ProviderEvent::Usage {
                    input_tokens: 7,
                    output_tokens: 9
                },
                ProviderEvent::Completion {
                    finish_reason: Some("tool_calls".to_owned())
                },
            ]
        );
    }

    #[test]
    fn maps_max_tokens_stop_reason_to_length() {
        let sse = concat!(
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":100}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let events = drive(&[sse.as_bytes()], 64 * 1024).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::Usage {
                    input_tokens: 0,
                    output_tokens: 100
                },
                ProviderEvent::Completion {
                    finish_reason: Some("length".to_owned())
                },
            ]
        );
    }

    #[test]
    fn maps_overloaded_and_rate_limit_errors_to_transient() {
        for kind in ["overloaded_error", "rate_limit_error"] {
            let sse = format!(
                "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"busy\"}}}}\n\n"
            );
            let err = drive(&[sse.as_bytes()], 64 * 1024).unwrap_err();
            assert!(matches!(err, HttpError::Transient(_)), "{kind} -> {err:?}");
        }
    }

    #[test]
    fn maps_other_errors_to_protocol() {
        let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"bad\"}}\n\n";
        let err = drive(&[sse.as_bytes()], 64 * 1024).unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err:?}");
    }

    #[test]
    fn rejects_malformed_json_and_missing_type() {
        let err = drive(&[b"data: {not-json}\n\n"], 64 * 1024).unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err:?}");
        let err = drive(&[b"data: {\"foo\":1}\n\n"], 64 * 1024).unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err:?}");
    }

    #[test]
    fn enforces_event_max() {
        let sse = concat!(
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "\"}}\n\n",
        );
        let err = drive(&[sse.as_bytes()], 16).unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err:?}");
    }

    #[test]
    fn rejects_invalid_tool_call_json_arguments() {
        let request = req(
            vec![json!({
                "role": "assistant",
                "tool_calls": [{"id": "c1", "function": {"name": "x", "arguments": "not json"}}]
            })],
            vec![],
            None,
        );
        let err = build_body(&request).unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err:?}");
    }

    fn image_attachment() -> crate::attach::Attachment {
        crate::attach::Attachment {
            id: "abc".to_owned(),
            media_type: "image/png".to_owned(),
            data_base64: "iVBORw0KGgo=".to_owned(),
            name: None,
            size_bytes: 8,
        }
    }

    #[test]
    fn user_content_text_override_matches_legacy_body() {
        let base = req(vec![json!({"role": "user", "content": "hi"})], vec![], None);
        let with_text = ChatRequest {
            user_content: Some(UserContent::Text("hi".to_owned())),
            ..base.clone()
        };
        assert_eq!(
            serde_json::to_string(&build_body(&base).unwrap()).unwrap(),
            serde_json::to_string(&build_body(&with_text).unwrap()).unwrap()
        );
    }

    #[test]
    fn user_content_parts_override_serializes_image() {
        let base = req(vec![json!({"role": "user", "content": "hi"})], vec![], None);
        let request = ChatRequest {
            user_content: Some(UserContent::Parts(vec![
                ContentPart::Text {
                    text: "look".to_owned(),
                },
                ContentPart::Image {
                    attachment: image_attachment(),
                },
            ])),
            ..base
        };
        let body = build_body(&request).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "text", "text": "look"},
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "iVBORw0KGgo="
                    }
                }
            ])
        );
    }
}
