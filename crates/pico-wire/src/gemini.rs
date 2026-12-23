//! Google Gemini `streamGenerateContent` streaming adapter.
//!
//! Translates the common OpenAI-shaped [`ChatRequest`] into Gemini REST shape
//! and maps SSE chunks back to [`ProviderEvent`].

use serde_json::{json, Map, Value};

use crate::attach::gemini_parts;
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpError;
use crate::openai::{ChatRequest, ProviderEvent};
use crate::sse::SseDecoder;
use crate::stream::HttpStream;

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// Streaming Gemini client.
#[derive(Debug, Clone)]
pub struct GeminiClient {
    http: HttpClient,
    base_url: String,
    api_key: String,
    event_max: usize,
}

impl GeminiClient {
    pub fn new(http: HttpClient, base_url: String, api_key: String) -> Self {
        let event_max = http.limits().event_max;
        let base_url = if base_url.trim().is_empty() {
            DEFAULT_BASE_URL.to_owned()
        } else {
            base_url
        };
        Self {
            http,
            base_url,
            api_key,
            event_max,
        }
    }

    /// POST `{base_url}/v1beta/models/{model}:streamGenerateContent?alt=sse`.
    pub async fn stream_chat(
        &self,
        req: ChatRequest,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), HttpError> {
        let base = self.base_url.trim_end_matches('/');
        let model = req.model.strip_prefix("models/").unwrap_or(&req.model);
        let url = format!("{base}/v1beta/models/{model}:streamGenerateContent?alt=sse");
        let body = build_body(&req)?;
        let encoded = serde_json::to_vec(&body)
            .map_err(|e| HttpError::Protocol(format!("encode gemini request: {e}")))?;
        let headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "text/event-stream".to_owned()),
            ("x-goog-api-key".to_owned(), self.api_key.clone()),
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
        let mut parser = GeminiParser::new();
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

/// Translate a common [`ChatRequest`] into a Gemini `generateContent` body.
pub(crate) fn build_body(req: &ChatRequest) -> Result<Value, HttpError> {
    let user_override = req
        .user_content
        .as_ref()
        .map(|content| Value::Array(gemini_parts(content)));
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
    let last_user = source_messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    let mut contents: Vec<Value> = Vec::new();
    let mut system_parts: Vec<Value> = Vec::new();
    let mut tool_names: Vec<(String, String)> = Vec::new();

    for (index, message) in source_messages.iter().enumerate() {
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
                    system_parts.push(json!({"text": text}));
                }
            }
            "user" => {
                let parts = match &user_override {
                    Some(serialized) if Some(index) == last_user => serialized.clone(),
                    _ => translate_parts(object.get("content"))?,
                };
                contents.push(json!({"role": "user", "parts": parts}));
            }
            "assistant" => {
                let mut parts: Vec<Value> = Vec::new();
                let text = extract_text(object.get("content"))?;
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                if let Some(tool_calls) = object.get("tool_calls") {
                    if !tool_calls.is_null() {
                        let calls = tool_calls.as_array().ok_or_else(|| {
                            HttpError::Protocol("assistant tool_calls is not an array".to_owned())
                        })?;
                        for call in calls {
                            let call = call.as_object().ok_or_else(|| {
                                HttpError::Protocol("tool_call is not an object".to_owned())
                            })?;
                            let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                            let function =
                                call.get("function").and_then(Value::as_object).ok_or_else(
                                    || HttpError::Protocol("tool_call function missing".to_owned()),
                                )?;
                            let name =
                                function
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .ok_or_else(|| {
                                        HttpError::Protocol(
                                            "tool_call function name missing".to_owned(),
                                        )
                                    })?;
                            let args = parse_arguments(function.get("arguments"))?;
                            tool_names.push((id.to_owned(), name.to_owned()));
                            parts.push(json!({"functionCall": {"name": name, "args": args}}));
                        }
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            "tool" => {
                let tool_call_id = object
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let name = tool_names
                    .iter()
                    .rev()
                    .find(|(id, _)| id == tool_call_id)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| "tool".to_owned());
                let content = match object.get("content") {
                    Some(Value::String(text)) => text.clone(),
                    None | Some(Value::Null) => String::new(),
                    Some(other) => other.to_string(),
                };
                contents.push(json!({
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": name,
                            "response": {"content": content}
                        }
                    }]
                }));
            }
            other => {
                return Err(HttpError::Protocol(format!(
                    "unsupported message role for gemini: {other}"
                )))
            }
        }
    }

    let mut body = Map::new();
    body.insert("contents".to_owned(), Value::Array(contents));
    if !system_parts.is_empty() {
        body.insert(
            "systemInstruction".to_owned(),
            json!({"parts": system_parts}),
        );
    }
    if !req.tools.is_empty() {
        let declarations = translate_tools(&req.tools)?;
        if !declarations.is_empty() {
            body.insert(
                "tools".to_owned(),
                json!([{"functionDeclarations": declarations}]),
            );
        }
    }
    if let Some(max_tokens) = req.max_tokens {
        body.insert(
            "generationConfig".to_owned(),
            json!({"maxOutputTokens": max_tokens}),
        );
    }
    Ok(Value::Object(body))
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

fn translate_parts(content: Option<&Value>) -> Result<Value, HttpError> {
    match content {
        Some(Value::String(text)) => Ok(Value::Array(vec![json!({"text": text})])),
        Some(Value::Array(parts)) => {
            let mut out = Vec::new();
            for part in parts {
                match part {
                    Value::String(text) => out.push(json!({"text": text})),
                    Value::Object(object) => {
                        if let Some(text) = object.get("text").and_then(Value::as_str) {
                            out.push(json!({"text": text}));
                        } else {
                            return Err(HttpError::Protocol(
                                "unsupported content part for gemini".to_owned(),
                            ));
                        }
                    }
                    _ => {
                        return Err(HttpError::Protocol(
                            "content part is not an object".to_owned(),
                        ))
                    }
                }
            }
            Ok(Value::Array(out))
        }
        None | Some(Value::Null) => Ok(Value::Array(vec![json!({"text": ""})])),
        Some(_) => Err(HttpError::Protocol(
            "message content is not a string or array".to_owned(),
        )),
    }
}

fn parse_arguments(arguments: Option<&Value>) -> Result<Value, HttpError> {
    match arguments {
        Some(Value::String(raw)) if !raw.trim().is_empty() => serde_json::from_str::<Value>(raw)
            .map_err(|e| HttpError::Protocol(format!("tool_call arguments are not JSON: {e}"))),
        Some(Value::String(_)) | None | Some(Value::Null) => Ok(json!({})),
        Some(value @ Value::Object(_)) => Ok(value.clone()),
        Some(_) => Err(HttpError::Protocol(
            "tool_call arguments is not a string or object".to_owned(),
        )),
    }
}

fn translate_tools(tools: &[Value]) -> Result<Vec<Value>, HttpError> {
    let mut out = Vec::new();
    for tool in tools {
        let function = match tool.get("function") {
            Some(function) => function
                .as_object()
                .ok_or_else(|| HttpError::Protocol("tool function is not an object".to_owned()))?,
            None if tool.get("name").is_some() => tool
                .as_object()
                .ok_or_else(|| HttpError::Protocol("tool is not an object".to_owned()))?,
            None => continue,
        };
        if tool.get("function").is_some()
            && tool
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t != "function")
        {
            continue;
        }
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| HttpError::Protocol("tool function name missing".to_owned()))?;
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let parameters = function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        out.push(json!({
            "name": name,
            "description": description,
            "parameters": parameters,
        }));
    }
    Ok(out)
}

/// Incremental Gemini SSE event parser.
#[derive(Debug, Default)]
pub(crate) struct GeminiParser {
    next_tool_index: usize,
}

impl GeminiParser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Handle one SSE `data:` payload. Returns `true` on `[DONE]`.
    pub(crate) fn handle_event(
        &mut self,
        data: &str,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<bool, HttpError> {
        let text = data.trim();
        if text.is_empty() {
            return Ok(false);
        }
        if text == "[DONE]" {
            return Ok(true);
        }
        let value: Value = serde_json::from_str(text)
            .map_err(|e| HttpError::Protocol(format!("malformed gemini JSON: {e}")))?;
        let object = value
            .as_object()
            .ok_or_else(|| HttpError::Protocol("gemini event is not an object".to_owned()))?;
        if let Some(error) = object.get("error") {
            if !error.is_null() {
                return Err(map_error(error));
            }
        }
        if let Some(candidates) = object.get("candidates") {
            if !candidates.is_null() {
                let candidates = candidates
                    .as_array()
                    .ok_or_else(|| HttpError::Protocol("candidates is not an array".to_owned()))?;
                if let Some(choice) = candidates.first() {
                    let choice = choice.as_object().ok_or_else(|| {
                        HttpError::Protocol("candidate is not an object".to_owned())
                    })?;
                    if let Some(content) = choice.get("content") {
                        if !content.is_null() {
                            self.emit_content(content, on_event)?;
                        }
                    }
                    if let Some(reason) = choice.get("finishReason") {
                        match reason {
                            Value::String(reason) => {
                                let mapped = match reason.as_str() {
                                    "STOP" => "stop".to_owned(),
                                    "MAX_TOKENS" => "length".to_owned(),
                                    other => other.to_ascii_lowercase(),
                                };
                                on_event(ProviderEvent::Completion {
                                    finish_reason: Some(mapped),
                                });
                            }
                            Value::Null => {}
                            _ => {
                                return Err(HttpError::Protocol(
                                    "finishReason is not a string".to_owned(),
                                ))
                            }
                        }
                    }
                }
            }
        }
        if let Some(usage) = object.get("usageMetadata") {
            if !usage.is_null() {
                self.emit_usage(usage, on_event)?;
            }
        }
        Ok(false)
    }

    fn emit_content(
        &mut self,
        content: &Value,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), HttpError> {
        let content = content
            .as_object()
            .ok_or_else(|| HttpError::Protocol("content is not an object".to_owned()))?;
        let Some(parts) = content.get("parts") else {
            return Ok(());
        };
        if parts.is_null() {
            return Ok(());
        }
        let parts = parts
            .as_array()
            .ok_or_else(|| HttpError::Protocol("content.parts is not an array".to_owned()))?;
        for part in parts {
            let part = part
                .as_object()
                .ok_or_else(|| HttpError::Protocol("part is not an object".to_owned()))?;
            if let Some(text) = part.get("text") {
                match text {
                    Value::String(text) => {
                        if !text.is_empty() {
                            on_event(ProviderEvent::TextDelta(text.clone()));
                        }
                    }
                    Value::Null => {}
                    _ => return Err(HttpError::Protocol("part.text is not a string".to_owned())),
                }
            }
            if let Some(call) = part.get("functionCall") {
                if !call.is_null() {
                    let call = call.as_object().ok_or_else(|| {
                        HttpError::Protocol("functionCall is not an object".to_owned())
                    })?;
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| HttpError::Protocol("functionCall name missing".to_owned()))?
                        .to_owned();
                    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                    let arguments_fragment = serde_json::to_string(&args).map_err(|e| {
                        HttpError::Protocol(format!("encode functionCall args: {e}"))
                    })?;
                    let index = self.next_tool_index;
                    self.next_tool_index += 1;
                    on_event(ProviderEvent::ToolCallDelta {
                        index,
                        id: Some(format!("gemini_call_{index}")),
                        name: Some(name),
                        arguments_fragment,
                    });
                }
            }
        }
        Ok(())
    }

    fn emit_usage(
        &mut self,
        usage: &Value,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), HttpError> {
        let usage = usage
            .as_object()
            .ok_or_else(|| HttpError::Protocol("usageMetadata is not an object".to_owned()))?;
        let input = usage.get("promptTokenCount").and_then(Value::as_u64);
        let output = usage.get("candidatesTokenCount").and_then(Value::as_u64);
        if input.is_none() && output.is_none() {
            return Ok(());
        }
        let input_tokens = u32::try_from(input.unwrap_or(0))
            .map_err(|_| HttpError::Protocol("promptTokenCount out of range".to_owned()))?;
        let output_tokens = u32::try_from(output.unwrap_or(0))
            .map_err(|_| HttpError::Protocol("candidatesTokenCount out of range".to_owned()))?;
        on_event(ProviderEvent::Usage {
            input_tokens,
            output_tokens,
        });
        Ok(())
    }
}

fn map_error(error: &Value) -> HttpError {
    let object = match error.as_object() {
        Some(object) => object,
        None => return HttpError::Protocol("gemini error is not an object".to_owned()),
    };
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("provider error");
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let code = object.get("code").and_then(Value::as_u64).unwrap_or(0);
    let transient = matches!(code, 429 | 500..=599)
        || matches!(status, "RESOURCE_EXHAUSTED" | "UNAVAILABLE" | "INTERNAL");
    let auth =
        matches!(code, 401 | 403) || matches!(status, "UNAUTHENTICATED" | "PERMISSION_DENIED");
    if transient {
        HttpError::Transient(format!("gemini {status}: {message}"))
    } else if auth {
        HttpError::Auth(format!("gemini {status}: {message}"))
    } else {
        HttpError::Protocol(format!("gemini error {status}: {message}"))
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
    use crate::attach::{ContentPart, UserContent};

    fn req(messages: Vec<Value>, tools: Vec<Value>, max_tokens: Option<u32>) -> ChatRequest {
        ChatRequest {
            model: "gemini-test".to_owned(),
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
        let mut parser = GeminiParser::new();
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
    fn translates_messages_tools_and_system() {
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
                json!({"role": "tool", "tool_call_id": "missing", "content": "unknown"}),
            ],
            vec![json!({
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "weather",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
                }
            })],
            Some(512),
        );
        let body = build_body(&request).unwrap();
        assert_eq!(
            body["systemInstruction"],
            json!({"parts": [{"text": "be brief"}]})
        );
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 4);
        assert_eq!(
            contents[0],
            json!({"role": "user", "parts": [{"text": "hi"}]})
        );
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(
            contents[1]["parts"][0],
            json!({"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}})
        );
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"],
            json!({"name": "get_weather", "response": {"content": "sunny"}})
        );
        assert_eq!(contents[3]["parts"][0]["functionResponse"]["name"], "tool");
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["name"],
            "get_weather"
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["description"],
            "weather"
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parameters"]["properties"]["city"]["type"],
            "string"
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 512);
    }

    #[test]
    fn omits_optional_fields_when_absent() {
        let body = build_body(&req(
            vec![json!({"role": "user", "content": "hi"})],
            vec![],
            None,
        ))
        .unwrap();
        assert!(body.get("systemInstruction").is_none());
        assert!(body.get("tools").is_none());
        assert!(body.get("generationConfig").is_none());
    }

    #[test]
    fn streams_text_with_fragmented_utf8_usage_and_finish() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"caf\u{e9} \u{1f600}\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"!\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":4,\"candidatesTokenCount\":3}}\n\n",
        );
        // Feed one byte at a time so multi-byte UTF-8 characters are split.
        let chunks: Vec<&[u8]> = sse.as_bytes().chunks(1).collect();
        let events = drive(&chunks, 64 * 1024).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::TextDelta("café 😀".to_owned()),
                ProviderEvent::TextDelta("!".to_owned()),
                ProviderEvent::Completion {
                    finish_reason: Some("stop".to_owned())
                },
                ProviderEvent::Usage {
                    input_tokens: 4,
                    output_tokens: 3
                },
            ]
        );
    }

    #[test]
    fn multiple_data_lines_are_joined() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":\n",
            "data: [{\"text\":\"split\"}]}}]}\n\n",
        );
        let events = drive(&[sse.as_bytes()], 64 * 1024).unwrap();
        assert_eq!(events, vec![ProviderEvent::TextDelta("split".to_owned())]);
    }

    #[test]
    fn streams_function_calls_with_synthetic_ids() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"bash\",\"args\":{\"cmd\":\"ls\"}}}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read\",\"args\":{\"path\":\"a.txt\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":6}}\n\n",
        );
        let chunks: Vec<&[u8]> = sse.as_bytes().chunks(7).collect();
        let events = drive(&chunks, 64 * 1024).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some("gemini_call_0".to_owned()),
                    name: Some("bash".to_owned()),
                    arguments_fragment: "{\"cmd\":\"ls\"}".to_owned(),
                },
                ProviderEvent::ToolCallDelta {
                    index: 1,
                    id: Some("gemini_call_1".to_owned()),
                    name: Some("read".to_owned()),
                    arguments_fragment: "{\"path\":\"a.txt\"}".to_owned(),
                },
                ProviderEvent::Completion {
                    finish_reason: Some("stop".to_owned())
                },
                ProviderEvent::Usage {
                    input_tokens: 10,
                    output_tokens: 6
                },
            ]
        );
    }

    #[test]
    fn maps_finish_reasons() {
        let sse = concat!(
            "data: {\"candidates\":[{\"finishReason\":\"MAX_TOKENS\"}]}\n\n",
            "data: {\"candidates\":[{\"finishReason\":\"SAFETY\"}]}\n\n",
        );
        let events = drive(&[sse.as_bytes()], 64 * 1024).unwrap();
        assert_eq!(
            events,
            vec![
                ProviderEvent::Completion {
                    finish_reason: Some("length".to_owned())
                },
                ProviderEvent::Completion {
                    finish_reason: Some("safety".to_owned())
                },
            ]
        );
    }

    #[test]
    fn maps_error_events() {
        let sse = "data: {\"error\":{\"code\":429,\"status\":\"RESOURCE_EXHAUSTED\",\"message\":\"slow down\"}}\n\n";
        let err = drive(&[sse.as_bytes()], 64 * 1024).unwrap_err();
        assert!(matches!(err, HttpError::Transient(_)), "{err:?}");

        let sse = "data: {\"error\":{\"code\":400,\"status\":\"INVALID_ARGUMENT\",\"message\":\"bad\"}}\n\n";
        let err = drive(&[sse.as_bytes()], 64 * 1024).unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err:?}");
    }

    #[test]
    fn rejects_malformed_json_and_enforces_event_max() {
        let err = drive(&[b"data: {not-json}\n\n"], 64 * 1024).unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err:?}");
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "\"}]}}]}\n\n",
        );
        let err = drive(&[sse.as_bytes()], 16).unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err:?}");
    }

    fn image_attachment() -> crate::attach::Attachment {
        crate::attach::Attachment {
            id: "abc".to_owned(),
            media_type: "image/jpeg".to_owned(),
            data_base64: "/9j/4AAQ".to_owned(),
            name: None,
            size_bytes: 6,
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
    fn user_content_parts_override_serializes_inline_data() {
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
            body["contents"][0]["parts"],
            json!([
                {"text": "look"},
                {
                    "inline_data": {
                        "mime_type": "image/jpeg",
                        "data": "/9j/4AAQ"
                    }
                }
            ])
        );
    }
}
