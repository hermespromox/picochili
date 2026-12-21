//! JSON-RPC 2.0 message types, bounded encoding/decoding and line framing.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

use crate::error::McpError;

/// JSON-RPC protocol version string.
pub const JSONRPC_VERSION: &str = "2.0";
/// Maximum serialized message size (1 MiB) accepted in either direction.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

/// Standard JSON-RPC 2.0 error codes.
pub mod error_code {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;
}

/// JSON-RPC 2.0 request object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Request {
    pub fn new(id: Value, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 response object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn success(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }

    pub fn error_with_data(id: Value, code: i32, message: impl Into<String>, data: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: Some(data),
            }),
        }
    }

    /// Convert into the success value or an [`McpError::Rpc`].
    pub fn into_result(self) -> Result<Value, McpError> {
        if let Some(err) = self.error {
            return Err(McpError::Rpc {
                code: err.code,
                message: err.message,
            });
        }
        Ok(self.result.unwrap_or(Value::Null))
    }
}

/// JSON-RPC 2.0 notification (no id).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Notification {
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.into(),
            params,
        }
    }
}

/// Serialize a message, rejecting anything larger than [`MAX_MESSAGE_BYTES`].
/// The returned string has no trailing newline.
pub fn encode_message<T: Serialize>(message: &T) -> Result<String, McpError> {
    let encoded = serde_json::to_string(message)
        .map_err(|e| McpError::Protocol(format!("failed to encode JSON-RPC message: {e}")))?;
    if encoded.len() > MAX_MESSAGE_BYTES {
        return Err(McpError::MessageTooLarge(encoded.len()));
    }
    Ok(encoded)
}

/// Parse a JSON message, rejecting anything larger than [`MAX_MESSAGE_BYTES`].
pub fn decode_message(bytes: &[u8]) -> Result<Value, McpError> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(McpError::MessageTooLarge(bytes.len()));
    }
    serde_json::from_slice(bytes).map_err(|e| McpError::Protocol(format!("invalid JSON: {e}")))
}

/// Parse a [`Response`] from a JSON value, validating the envelope.
pub fn response_from_value(value: Value) -> Result<Response, McpError> {
    let Some(object) = value.as_object() else {
        return Err(McpError::Protocol(
            "JSON-RPC response must be an object".to_string(),
        ));
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
        return Err(McpError::Protocol(
            "JSON-RPC response has an invalid version".to_string(),
        ));
    }
    if !object.contains_key("result") && !object.contains_key("error") {
        return Err(McpError::Protocol(
            "JSON-RPC response has neither result nor error".to_string(),
        ));
    }
    serde_json::from_value(value)
        .map_err(|e| McpError::Protocol(format!("invalid JSON-RPC response: {e}")))
}

/// Read one newline-delimited message with a hard size bound.
///
/// `pending` holds bytes already read from `reader` that do not yet form a
/// complete line; it must be retained across calls (and across cancellations).
/// Returns:
/// * `Ok(Some(line))` — line without the trailing `\n` / `\r\n`;
/// * `Ok(None)` — clean EOF with no partial line;
/// * `Err(McpError::MessageTooLarge(_))` — the line exceeded `max` bytes; the
///   remainder of that line is drained so the stream stays synchronized;
/// * `Err(McpError::Protocol(_))` — EOF in the middle of a line.
pub async fn read_line_bounded<R>(
    reader: &mut R,
    pending: &mut Vec<u8>,
    max: usize,
) -> Result<Option<Vec<u8>>, McpError>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        if let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = pending.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.len() > max {
                return Err(McpError::MessageTooLarge(line.len()));
            }
            return Ok(Some(line));
        }
        if pending.len() > max {
            let mut total = pending.len();
            pending.clear();
            // Drain the rest of the oversized line so the stream stays synced.
            loop {
                let (newline_pos, available_len) = {
                    let available = reader.fill_buf().await?;
                    if available.is_empty() {
                        return Err(McpError::MessageTooLarge(total));
                    }
                    (available.iter().position(|&b| b == b'\n'), available.len())
                };
                match newline_pos {
                    Some(pos) => {
                        reader.consume(pos + 1);
                        return Err(McpError::MessageTooLarge(total + pos + 1));
                    }
                    None => {
                        total = total.saturating_add(available_len);
                        reader.consume(available_len);
                    }
                }
            }
        }
        let consumed = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if pending.is_empty() {
                    return Ok(None);
                }
                return Err(McpError::Protocol(
                    "message stream ended without a newline".to_string(),
                ));
            }
            let allowed = max + 1 - pending.len();
            let scan = available.len().min(allowed);
            if let Some(pos) = available[..scan].iter().position(|&b| b == b'\n') {
                pending.extend_from_slice(&available[..=pos]);
                pos + 1
            } else {
                pending.extend_from_slice(&available[..scan]);
                scan
            }
        };
        reader.consume(consumed);
    }
}
