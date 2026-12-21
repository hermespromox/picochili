//! MCP client: transport trait, stdio and Streamable HTTP transports.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use pico_agent::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

use crate::error::McpError;
use crate::http::{check_notification_response, parse_http_response};
use crate::jsonrpc::{
    decode_message, encode_message, read_line_bounded, Notification, Request, Response,
    MAX_MESSAGE_BYTES,
};

/// Default per-request timeout (30 s).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// MCP protocol version sent in the `initialize` handshake.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Client name reported in `initialize`.
pub const CLIENT_NAME: &str = "picohermes";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Low-level MCP transport: exchanges one JSON-RPC request for a response or
/// sends a notification.
pub trait ClientTransport: Send + Sync {
    fn exchange<'a>(&'a self, request: Request) -> BoxFuture<'a, Result<Response, McpError>>;
    fn notify<'a>(&'a self, notification: Notification) -> BoxFuture<'a, Result<(), McpError>>;
}

fn default_input_schema() -> Value {
    json!({"type": "object", "properties": {}})
}

/// Tool description returned by `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(
        rename = "inputSchema",
        alias = "input_schema",
        default = "default_input_schema"
    )]
    pub input_schema: Value,
}

/// Sanitise a tool-name fragment to `[A-Za-z0-9_-]`, replacing anything else
/// with `_`.
pub fn sanitize_tool_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Full prefixed tool name exposed to the model: `mcp__{server}__{tool}`.
pub fn prefixed_tool_name(server: &str, tool: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_tool_name(server),
        sanitize_tool_name(tool)
    )
}

/// Convert MCP tools from `server` into neutral [`ToolSpec`]s with names
/// prefixed `mcp__{server}__{tool}` and sanitised to `[A-Za-z0-9_-]`.
pub fn prefixed_specs(server: &str, tools: &[McpTool]) -> Vec<ToolSpec> {
    tools
        .iter()
        .map(|tool| {
            ToolSpec::new(
                prefixed_tool_name(server, &tool.name),
                tool.description.clone(),
                tool.input_schema.clone(),
            )
        })
        .collect()
}

fn parse_arguments(arguments_json: &str) -> Result<Value, McpError> {
    let trimmed = arguments_json.trim();
    let value: Value = if trimmed.is_empty() {
        json!({})
    } else {
        serde_json::from_str(trimmed)
            .map_err(|e| McpError::Protocol(format!("invalid tool arguments JSON: {e}")))?
    };
    match value {
        Value::Object(_) => Ok(value),
        _ => Err(McpError::Protocol(
            "tool arguments must be a JSON object".to_string(),
        )),
    }
}

/// Extract text from a `tools/call` result: all `content` blocks of type
/// `text` are joined with newlines. `isError: true` becomes an error.
pub fn extract_tool_text(result: &Value) -> Result<String, McpError> {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parts: Vec<String> = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    parts.push(text.to_string());
                }
            }
        }
    }
    let joined = parts.join("\n");
    if is_error {
        return Err(McpError::Tool(if joined.is_empty() {
            "tool returned an error".to_string()
        } else {
            joined
        }));
    }
    if !parts.is_empty() {
        return Ok(joined);
    }
    if let Some(text) = result.as_str() {
        return Ok(text.to_string());
    }
    if let Some(text) = result.get("text").and_then(Value::as_str) {
        return Ok(text.to_string());
    }
    if let Some(structured) = result.get("structuredContent") {
        return Ok(structured.to_string());
    }
    Ok(String::new())
}

/// MCP client generic over a transport.
pub struct McpClient<T: ClientTransport> {
    transport: T,
    timeout: Duration,
    next_id: AtomicU64,
    inflight: tokio::sync::Mutex<()>,
}

impl<T: ClientTransport> McpClient<T> {
    /// Wrap an already-constructed transport.
    pub fn from_transport(transport: T) -> Self {
        Self {
            transport,
            timeout: DEFAULT_TIMEOUT,
            next_id: AtomicU64::new(1),
            inflight: tokio::sync::Mutex::new(()),
        }
    }

    /// Override the per-request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Send one JSON-RPC request and await its response. At most one request
    /// is in flight at a time; the timeout applies to the exchange.
    pub async fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, McpError> {
        let _guard = self.inflight.lock().await;
        let id = json!(self.next_id.fetch_add(1, Ordering::Relaxed));
        let request = Request::new(id.clone(), method, params);
        let response = tokio::time::timeout(self.timeout, self.transport.exchange(request))
            .await
            .map_err(|_| McpError::Timeout)??;
        if response.id != id {
            return Err(McpError::Protocol(format!(
                "JSON-RPC response id mismatch: expected {id}, got {}",
                response.id
            )));
        }
        response.into_result()
    }

    /// Send a JSON-RPC notification (no response expected).
    pub async fn send_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), McpError> {
        let _guard = self.inflight.lock().await;
        let notification = Notification::new(method, params);
        tokio::time::timeout(self.timeout, self.transport.notify(notification))
            .await
            .map_err(|_| McpError::Timeout)?
    }

    /// Perform the MCP `initialize` handshake followed by
    /// `notifications/initialized`. Returns the raw initialize result.
    pub async fn initialize(&self) -> Result<Value, McpError> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")},
        });
        let result = self.send_request("initialize", Some(params)).await?;
        if !result.is_object() {
            return Err(McpError::Protocol(
                "initialize result is not an object".to_string(),
            ));
        }
        self.send_notification("notifications/initialized", None)
            .await?;
        Ok(result)
    }

    /// Fetch the server's tools via `tools/list`.
    pub async fn list_tools(&self) -> Result<Vec<McpTool>, McpError> {
        let result = self.send_request("tools/list", Some(json!({}))).await?;
        let tools = result.get("tools").ok_or_else(|| {
            McpError::Protocol("tools/list result is missing `tools`".to_string())
        })?;
        serde_json::from_value(tools.clone())
            .map_err(|e| McpError::Protocol(format!("invalid tools/list result: {e}")))
    }

    /// Invoke a tool via `tools/call` and return its joined text content.
    pub async fn call_tool(&self, name: &str, arguments_json: &str) -> Result<String, McpError> {
        let arguments = parse_arguments(arguments_json)?;
        let result = self
            .send_request(
                "tools/call",
                Some(json!({"name": name, "arguments": arguments})),
            )
            .await?;
        extract_tool_text(&result)
    }

    /// Send a `ping` request.
    pub async fn ping(&self) -> Result<(), McpError> {
        self.send_request("ping", Some(json!({}))).await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// stdio transport
// ---------------------------------------------------------------------------

type BoxRead = Box<dyn AsyncRead + Unpin + Send>;
type BoxWrite = Box<dyn AsyncWrite + Unpin + Send>;

struct StdioIo {
    stdin: BoxWrite,
    stdout: BufReader<BoxRead>,
    pending: Vec<u8>,
}

/// Newline-delimited JSON over a child process' stdin/stdout.
pub struct StdioTransport {
    child: StdMutex<Option<Child>>,
    io: tokio::sync::Mutex<StdioIo>,
}

impl StdioTransport {
    /// Spawn `command` with piped stdin/stdout. The child is killed on drop.
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &[(String, String)],
    ) -> Result<Self, McpError> {
        let mut cmd = Command::new(command);
        cmd.args(args);
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| McpError::Io(format!("failed to spawn MCP server `{command}`: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Io("child stdin was not piped".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Io("child stdout was not piped".to_string()))?;
        Ok(Self::from_parts(
            Box::new(stdin) as Box<dyn AsyncWrite + Unpin + Send>,
            Box::new(stdout) as Box<dyn AsyncRead + Unpin + Send>,
            Some(child),
        ))
    }

    /// Build a transport over arbitrary in-process streams (for tests).
    pub fn from_io<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_parts(Box::new(writer), Box::new(reader), None)
    }

    fn from_parts(stdin: BoxWrite, stdout: BoxRead, child: Option<Child>) -> Self {
        Self {
            child: StdMutex::new(child),
            io: tokio::sync::Mutex::new(StdioIo {
                stdin,
                stdout: BufReader::new(stdout),
                pending: Vec::new(),
            }),
        }
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.start_kill();
            }
        }
    }
}

impl ClientTransport for StdioTransport {
    fn exchange<'a>(&'a self, request: Request) -> BoxFuture<'a, Result<Response, McpError>> {
        Box::pin(async move {
            let mut io = self.io.lock().await;
            let line = encode_message(&request)?;
            io.stdin.write_all(line.as_bytes()).await?;
            io.stdin.write_all(b"\n").await?;
            io.stdin.flush().await?;
            let bytes = {
                let StdioIo {
                    stdout, pending, ..
                } = &mut *io;
                read_line_bounded(stdout, pending, MAX_MESSAGE_BYTES).await?
            }
            .ok_or(McpError::Closed)?;
            let value = decode_message(&bytes)?;
            crate::jsonrpc::response_from_value(value)
        })
    }

    fn notify<'a>(&'a self, notification: Notification) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            let mut io = self.io.lock().await;
            let line = encode_message(&notification)?;
            io.stdin.write_all(line.as_bytes()).await?;
            io.stdin.write_all(b"\n").await?;
            io.stdin.flush().await?;
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Streamable HTTP transport
// ---------------------------------------------------------------------------

/// MCP client over Streamable HTTP using `pico_wire::HttpClient`.
pub struct HttpTransport {
    base_url: String,
    token: Option<String>,
    session_id: StdMutex<Option<String>>,
    wire: pico_wire::HttpClient,
}

impl HttpTransport {
    /// Create an HTTP transport for `base_url` with an optional bearer token.
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Result<Self, McpError> {
        let wire = pico_wire::HttpClient::new(pico_wire::HttpLimits::default(), None)
            .map_err(McpError::Http)?;
        Ok(Self {
            base_url: base_url.into(),
            token,
            session_id: StdMutex::new(None),
            wire,
        })
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            (
                "Accept".to_string(),
                "application/json, text/event-stream".to_string(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        if let Some(token) = &self.token {
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
        }
        if let Ok(guard) = self.session_id.lock() {
            if let Some(session) = guard.as_ref() {
                headers.push(("Mcp-Session-Id".to_string(), session.clone()));
            }
        }
        headers
    }

    fn set_session(&self, session: Option<String>) {
        if let Some(session) = session {
            if !session.is_empty() {
                if let Ok(mut guard) = self.session_id.lock() {
                    *guard = Some(session);
                }
            }
        }
    }

    /// Currently captured `Mcp-Session-Id`, if any.
    pub fn session_id(&self) -> Option<String> {
        self.session_id.lock().ok().and_then(|g| g.clone())
    }
}

impl ClientTransport for HttpTransport {
    fn exchange<'a>(&'a self, request: Request) -> BoxFuture<'a, Result<Response, McpError>> {
        Box::pin(async move {
            let expected_id = request.id.clone();
            let body = encode_message(&request)?.into_bytes();
            let response = self
                .wire
                .send("POST", &self.base_url, &self.headers(), Some(body))
                .await
                .map_err(McpError::Http)?;
            let (parsed, session) = parse_http_response(
                response.status,
                &response.headers,
                &response.body,
                &expected_id,
            )?;
            self.set_session(session);
            Ok(parsed)
        })
    }

    fn notify<'a>(&'a self, notification: Notification) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            let body = encode_message(&notification)?.into_bytes();
            let response = self
                .wire
                .send("POST", &self.base_url, &self.headers(), Some(body))
                .await
                .map_err(McpError::Http)?;
            let session =
                check_notification_response(response.status, &response.headers, &response.body)?;
            self.set_session(session);
            Ok(())
        })
    }
}

/// Client over a spawned child process' stdio.
pub type StdioClient = McpClient<StdioTransport>;

/// Client over Streamable HTTP.
pub type HttpClient = McpClient<HttpTransport>;

impl McpClient<StdioTransport> {
    /// Spawn the server process and perform the MCP handshake.
    pub async fn start(
        command: &str,
        args: &[String],
        env: &[(String, String)],
    ) -> Result<Self, McpError> {
        let transport = StdioTransport::spawn(command, args, env)?;
        let client = McpClient::from_transport(transport);
        client.initialize().await?;
        Ok(client)
    }
}

impl McpClient<HttpTransport> {
    /// Create an uninitialised client; call [`Self::initialize`] (or use
    /// [`Self::connect`]) before `tools/list` / `tools/call`.
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Result<Self, McpError> {
        let transport = HttpTransport::new(base_url, token)?;
        Ok(McpClient::from_transport(transport))
    }

    /// Create an HTTP client and perform the MCP handshake.
    pub async fn connect(
        base_url: impl Into<String>,
        token: Option<String>,
    ) -> Result<Self, McpError> {
        let client = Self::new(base_url, token)?;
        client.initialize().await?;
        Ok(client)
    }
}
