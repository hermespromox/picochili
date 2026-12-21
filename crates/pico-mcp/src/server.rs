//! MCP stdio server: handles initialize, tools/list, tools/call and ping.

use pico_agent::ToolSpec;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};

use crate::client::PROTOCOL_VERSION;
use crate::error::McpError;
use crate::jsonrpc::{encode_message, error_code, read_line_bounded, Response, MAX_MESSAGE_BYTES};

/// Injected tool executor: receives `(tool_name, arguments_json)`.
pub type ToolExecutorFn = Box<dyn FnMut(&str, &str) -> Result<String, String>>;

/// MCP server driven by injected specs and an executor closure.
pub struct McpServer {
    specs: Vec<ToolSpec>,
    executor: ToolExecutorFn,
}

impl McpServer {
    pub fn new(
        specs: Vec<ToolSpec>,
        executor: impl FnMut(&str, &str) -> Result<String, String> + 'static,
    ) -> Self {
        Self {
            specs,
            executor: Box::new(executor),
        }
    }

    /// Serve the protocol over an already-buffered reader and any writer until
    /// EOF. Messages are newline-delimited JSON bound by
    /// [`MAX_MESSAGE_BYTES`].
    pub async fn serve_lines<R, W>(
        &mut self,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<(), McpError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut pending = Vec::new();
        loop {
            let line = match read_line_bounded(reader, &mut pending, MAX_MESSAGE_BYTES).await {
                Ok(Some(line)) => line,
                Ok(None) => return Ok(()),
                Err(McpError::MessageTooLarge(len)) => {
                    let response = Response::error(
                        Value::Null,
                        error_code::PARSE_ERROR,
                        format!("message exceeds {MAX_MESSAGE_BYTES} bytes ({len})"),
                    );
                    write_response(writer, &response).await?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let response = match serde_json::from_slice::<Value>(&line) {
                Ok(value) => self.handle_message(value),
                Err(error) => Some(Response::error(
                    Value::Null,
                    error_code::PARSE_ERROR,
                    format!("parse error: {error}"),
                )),
            };
            if let Some(response) = response {
                write_response(writer, &response).await?;
            }
        }
    }

    /// Serve over tokio's stdin/stdout until EOF.
    pub async fn serve_stdio(mut self) -> Result<(), McpError> {
        let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
        let mut writer = tokio::io::stdout();
        self.serve_lines(&mut reader, &mut writer).await
    }

    fn handle_message(&mut self, value: Value) -> Option<Response> {
        let Some(object) = value.as_object() else {
            return Some(Response::error(
                Value::Null,
                error_code::INVALID_REQUEST,
                "invalid request: expected a JSON object",
            ));
        };
        let id = object.get("id").cloned();
        let is_notification = id.as_ref().is_none_or(Value::is_null);
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            if is_notification {
                return None;
            }
            return Some(Response::error(
                id.unwrap_or(Value::Null),
                error_code::INVALID_REQUEST,
                "invalid request: jsonrpc must be \"2.0\"",
            ));
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            // A response sent to the server (client replies) is ignored; a
            // malformed request with an id is rejected.
            if is_notification {
                return None;
            }
            return Some(Response::error(
                id.unwrap_or(Value::Null),
                error_code::INVALID_REQUEST,
                "invalid request: missing method",
            ));
        };
        let method = method.to_string();
        let params = object.get("params").cloned();
        if is_notification {
            // `notifications/initialized` (and any other notification): ignore.
            return None;
        }
        let id = id.unwrap_or(Value::Null);
        match method.as_str() {
            "initialize" => Some(Response::success(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": "picohermes",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            )),
            "ping" => Some(Response::success(id, json!({}))),
            "tools/list" => Some(Response::success(id, json!({"tools": self.tool_list()}))),
            "tools/call" => Some(self.handle_tools_call(id, params)),
            other => Some(Response::error(
                id,
                error_code::METHOD_NOT_FOUND,
                format!("method not found: {other}"),
            )),
        }
    }

    fn tool_list(&self) -> Vec<Value> {
        self.specs
            .iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "inputSchema": spec.parameters,
                })
            })
            .collect()
    }

    fn handle_tools_call(&mut self, id: Value, params: Option<Value>) -> Response {
        let Some(params) = params.and_then(|p| p.as_object().cloned()) else {
            return Response::error(
                id,
                error_code::INVALID_PARAMS,
                "invalid params: expected an object",
            );
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Response::error(
                id,
                error_code::INVALID_PARAMS,
                "invalid params: missing tool name",
            );
        };
        if !self.specs.iter().any(|spec| spec.name == name) {
            return Response::error(
                id,
                error_code::INVALID_PARAMS,
                format!("unknown tool: {name}"),
            );
        }
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(value) if value.is_object() => value.clone(),
            Some(_) => {
                return Response::error(
                    id,
                    error_code::INVALID_PARAMS,
                    "invalid params: arguments must be an object",
                );
            }
        };
        let arguments_json = arguments.to_string();
        match (self.executor)(name, &arguments_json) {
            Ok(text) => Response::success(id, json!({"content": [{"type": "text", "text": text}]})),
            Err(message) => Response::success(
                id,
                json!({
                    "content": [{"type": "text", "text": message}],
                    "isError": true,
                }),
            ),
        }
    }
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &Response,
) -> Result<(), McpError> {
    let line = match encode_message(response) {
        Ok(line) => line,
        Err(McpError::MessageTooLarge(len)) => {
            let fallback = Response::error(
                response.id.clone(),
                error_code::INTERNAL_ERROR,
                format!("response exceeds {MAX_MESSAGE_BYTES} bytes ({len})"),
            );
            encode_message(&fallback)?
        }
        Err(error) => return Err(error),
    };
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}
