//! Pure Streamable HTTP response parsing (status mapping, JSON and SSE).

use pico_wire::HttpError;
use serde_json::Value;

use crate::error::McpError;
use crate::jsonrpc::{decode_message, response_from_value, Response};
use pico_wire::sse::SseDecoder;

/// Look up the first header matching `name` (case-insensitive).
pub fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Map a non-2xx HTTP status to a classified [`McpError`].
///
/// 401/403 → `HttpError::Auth`, 429/5xx → `HttpError::Transient`, everything
/// else → `HttpError::Protocol`. `Retry-After` and a bounded body snippet are
/// preserved in the message.
pub fn status_error(status: u16, headers: &[(String, String)], body: &[u8]) -> Option<McpError> {
    if (200..300).contains(&status) {
        return None;
    }
    let mut message = format!("HTTP {status}");
    if let Some(retry_after) = header_value(headers, "retry-after").map(str::trim) {
        message.push_str(&format!(" (Retry-After: {retry_after})"));
    }
    let snippet = &body[..body.len().min(256)];
    let text = String::from_utf8_lossy(snippet);
    let text = text.trim();
    if !text.is_empty() {
        message.push_str(": ");
        message.push_str(text);
    }
    Some(McpError::Http(match status {
        401 | 403 => HttpError::Auth(message),
        429 | 500..=599 => HttpError::Transient(message),
        _ => HttpError::Protocol(message),
    }))
}

/// Parse a JSON or SSE response body into a JSON-RPC [`Response`].
pub fn parse_rpc_body(
    content_type: Option<&str>,
    body: &[u8],
    expected_id: &Value,
) -> Result<Response, McpError> {
    if body.is_empty() {
        return Err(McpError::Protocol("empty HTTP response body".to_string()));
    }
    let is_sse = content_type
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().eq_ignore_ascii_case("text/event-stream"))
        .unwrap_or(false);
    let response = if is_sse {
        parse_sse_rpc(body, expected_id)?
    } else {
        let value = decode_message(body)?;
        response_from_value(value)?
    };
    if &response.id != expected_id {
        return Err(McpError::Protocol(format!(
            "JSON-RPC response id mismatch: expected {expected_id}, got {}",
            response.id
        )));
    }
    Ok(response)
}

/// Parse an SSE stream (`event: message` / `data:` lines) into the JSON-RPC
/// response whose id matches `expected_id`, ignoring interleaved notifications.
pub fn parse_sse_rpc(body: &[u8], expected_id: &Value) -> Result<Response, McpError> {
    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    decoder
        .feed_into(body, &mut events)
        .map_err(|e| McpError::Protocol(format!("invalid SSE response: {e}")))?;
    decoder
        .finish()
        .map_err(|e| McpError::Protocol(format!("incomplete SSE response: {e}")))?;
    let mut last_response: Option<Response> = None;
    for event in events {
        if let Some(name) = &event.event {
            if name != "message" {
                continue;
            }
        }
        let data = event.data.trim();
        if data.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|e| McpError::Protocol(format!("invalid JSON in SSE event: {e}")))?;
        if value.get("result").is_none() && value.get("error").is_none() {
            // Notification (e.g. notifications/progress): not a response.
            continue;
        }
        let response = response_from_value(value)?;
        if &response.id == expected_id {
            return Ok(response);
        }
        last_response = Some(response);
    }
    match last_response {
        Some(response) => Err(McpError::Protocol(format!(
            "SSE response id mismatch: expected {expected_id}, got {}",
            response.id
        ))),
        None => Err(McpError::Protocol(
            "SSE stream contained no JSON-RPC response".to_string(),
        )),
    }
}

/// Parse a complete buffered HTTP response for a JSON-RPC request.
///
/// Returns the parsed response plus any `Mcp-Session-Id` response header.
pub fn parse_http_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    expected_id: &Value,
) -> Result<(Response, Option<String>), McpError> {
    if let Some(error) = status_error(status, headers, body) {
        return Err(error);
    }
    let session = header_value(headers, "mcp-session-id").map(str::to_string);
    let content_type = header_value(headers, "content-type");
    let response = parse_rpc_body(content_type, body, expected_id)?;
    Ok((response, session))
}

/// Validate the response to a notification request (which carries no
/// response body, typically `202 Accepted`), returning any captured session id.
pub fn check_notification_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<Option<String>, McpError> {
    if let Some(error) = status_error(status, headers, body) {
        return Err(error);
    }
    Ok(header_value(headers, "mcp-session-id").map(str::to_string))
}
