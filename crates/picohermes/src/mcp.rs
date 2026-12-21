//! Async MCP client runtime exposed to the synchronous [`pico_agent::ToolExecutor`].
//!
//! `ToolExecutor` is synchronous while the MCP client is async. Like
//! `pico-tools::web` does for HTTPS, the MCP clients live on a dedicated worker
//! thread with its own current-thread Tokio runtime; the turn thread talks to
//! it over a small bounded `std::sync::mpsc` request/response channel.
//!
//! Startup connects at most 4 enabled servers (`[[mcp.server]]`). Each server
//! contributes `mcp__{server}__{tool}` specs via `pico_mcp::prefixed_specs`;
//! per-server connection/list errors are recorded and never fail the turn.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pico_agent::{ToolOutcome, ToolSpec};
use pico_mcp::{
    prefixed_specs, prefixed_tool_name, ClientTransport, HttpTransport, McpClient, McpError,
    McpTool, Notification, Request, Response, StdioTransport,
};

use crate::config::{Config, McpServerConfig};

/// Maximum number of enabled MCP servers connected at startup.
pub const MAX_MCP_SERVERS: usize = 4;

enum AnyTransport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl ClientTransport for AnyTransport {
    fn exchange<'a>(&'a self, request: Request) -> BoxFuture<'a, Result<Response, McpError>> {
        match self {
            Self::Stdio(transport) => transport.exchange(request),
            Self::Http(transport) => transport.exchange(request),
        }
    }

    fn notify<'a>(&'a self, notification: Notification) -> BoxFuture<'a, Result<(), McpError>> {
        match self {
            Self::Stdio(transport) => transport.notify(notification),
            Self::Http(transport) => transport.notify(notification),
        }
    }
}

enum WorkerCommand {
    Call {
        server: String,
        tool: String,
        arguments_json: String,
        reply: SyncSender<Result<String, String>>,
    },
    Shutdown,
}

struct WorkerClient {
    server: String,
    client: McpClient<AnyTransport>,
}

struct StartupResult {
    specs: Vec<ToolSpec>,
    routes: HashMap<String, (String, String)>,
    servers: Vec<String>,
    errors: Vec<String>,
    timeouts: HashMap<String, u64>,
}

/// Build the exposed specs and routing map for one server's tool list.
pub fn route_tools(
    server: &str,
    tools: &[McpTool],
) -> (Vec<ToolSpec>, HashMap<String, (String, String)>) {
    let mut specs = Vec::new();
    let mut routes = HashMap::new();
    for tool in tools {
        let prefixed = prefixed_tool_name(server, &tool.name);
        specs.extend(prefixed_specs(server, std::slice::from_ref(tool)));
        routes.insert(prefixed, (server.to_string(), tool.name.clone()));
    }
    (specs, routes)
}

fn connect_one(
    server: &McpServerConfig,
) -> Result<(McpClient<AnyTransport>, Vec<McpTool>), McpError> {
    let timeout = Duration::from_secs(server.timeout_secs.clamp(1, 300));
    match server.normalized_transport().as_str() {
        "stdio" => {
            let command = server
                .command
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| McpError::Protocol("stdio server has no command".to_string()))?;
            let env: Vec<(String, String)> = server
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let transport = StdioTransport::spawn(command, &server.args, &env)?;
            Ok((
                McpClient::from_transport(AnyTransport::Stdio(transport)).with_timeout(timeout),
                Vec::new(),
            ))
        }
        "http" => {
            let url = server
                .url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .ok_or_else(|| McpError::Protocol("http server has no url".to_string()))?;
            let token = match &server.token_file {
                Some(path) => match std::fs::read_to_string(path) {
                    Ok(text) => {
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    Err(err) => {
                        return Err(McpError::Io(format!(
                            "cannot read token file {}: {err}",
                            path.display()
                        )))
                    }
                },
                None => None,
            };
            let transport = HttpTransport::new(url, token)?;
            Ok((
                McpClient::from_transport(AnyTransport::Http(transport)).with_timeout(timeout),
                Vec::new(),
            ))
        }
        other => Err(McpError::Protocol(format!(
            "unsupported MCP transport `{other}`"
        ))),
    }
}

fn worker_main(
    servers: Vec<McpServerConfig>,
    cmd_rx: mpsc::Receiver<WorkerCommand>,
    start_tx: SyncSender<StartupResult>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            let _ = start_tx.send(StartupResult {
                specs: Vec::new(),
                routes: HashMap::new(),
                servers: Vec::new(),
                errors: vec![format!("cannot create MCP runtime: {err}")],
                timeouts: HashMap::new(),
            });
            return;
        }
    };

    let mut clients: Vec<WorkerClient> = Vec::new();
    let mut result = StartupResult {
        specs: Vec::new(),
        routes: HashMap::new(),
        servers: Vec::new(),
        errors: Vec::new(),
        timeouts: HashMap::new(),
    };

    for server in servers.iter().take(MAX_MCP_SERVERS) {
        let (client, _) = match connect_one(server) {
            Ok(client) => client,
            Err(err) => {
                result
                    .errors
                    .push(format!("mcp server `{}`: {err}", server.name));
                continue;
            }
        };
        let listed = runtime.block_on(async {
            client.initialize().await?;
            client.list_tools().await
        });
        match listed {
            Ok(tools) => {
                let (specs, routes) = route_tools(&server.name, &tools);
                result.specs.extend(specs);
                result.routes.extend(routes);
                result
                    .timeouts
                    .insert(server.name.clone(), server.timeout_secs);
                result.servers.push(server.name.clone());
                clients.push(WorkerClient {
                    server: server.name.clone(),
                    client,
                });
            }
            Err(err) => result
                .errors
                .push(format!("mcp server `{}`: {err}", server.name)),
        }
    }

    if start_tx.send(result).is_err() {
        return;
    }

    while let Ok(command) = cmd_rx.recv() {
        match command {
            WorkerCommand::Call {
                server,
                tool,
                arguments_json,
                reply,
            } => {
                let response = match clients.iter().find(|c| c.server == server) {
                    Some(entry) => runtime
                        .block_on(entry.client.call_tool(&tool, &arguments_json))
                        .map_err(|e| e.to_string()),
                    None => Err(format!("MCP server `{server}` is not connected")),
                };
                let _ = reply.send(response);
            }
            WorkerCommand::Shutdown => break,
        }
    }
}

use std::sync::mpsc::RecvTimeoutError;

struct McpInner {
    tx: Mutex<SyncSender<WorkerCommand>>,
    specs: Vec<ToolSpec>,
    routes: HashMap<String, (String, String)>,
    servers: Vec<String>,
    errors: Vec<String>,
    call_timeout: Duration,
}

/// Cheaply cloneable handle to the MCP worker thread.
#[derive(Clone)]
pub struct McpRuntime {
    inner: Arc<McpInner>,
}

impl McpRuntime {
    /// Connect all enabled MCP servers (at most 4) on a dedicated worker.
    /// Returns `None` when no servers are enabled.
    pub fn connect(config: &Config) -> Option<Self> {
        let enabled: Vec<McpServerConfig> = config
            .mcp
            .enabled_servers()
            .into_iter()
            .take(MAX_MCP_SERVERS)
            .cloned()
            .collect();
        if enabled.is_empty() {
            return None;
        }
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<WorkerCommand>(8);
        let (start_tx, start_rx) = mpsc::sync_channel::<StartupResult>(1);
        let servers_for_thread = enabled.clone();
        let spawn = std::thread::Builder::new()
            .name("picohermes-mcp".to_string())
            .spawn(move || worker_main(servers_for_thread, cmd_rx, start_tx));
        if let Err(err) = spawn {
            let _ = cmd_tx.try_send(WorkerCommand::Shutdown);
            return Some(Self::failed(format!(
                "cannot spawn MCP worker thread: {err}"
            )));
        }
        let max_timeout = enabled
            .iter()
            .map(|s| s.timeout_secs.clamp(1, 300))
            .max()
            .unwrap_or(30);
        let wait =
            Duration::from_secs(max_timeout.saturating_mul(enabled.len() as u64).min(120) + 2);
        let result = match start_rx.recv_timeout(wait) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                let _ = cmd_tx.try_send(WorkerCommand::Shutdown);
                return Some(Self::failed(
                    "MCP startup timed out waiting for servers".to_string(),
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Some(Self::failed("MCP worker exited during startup".to_string()));
            }
        };
        let max_timeout = result
            .timeouts
            .values()
            .copied()
            .max()
            .unwrap_or(max_timeout);
        Some(Self {
            inner: Arc::new(McpInner {
                tx: Mutex::new(cmd_tx),
                specs: result.specs,
                routes: result.routes,
                servers: result.servers,
                errors: result.errors,
                call_timeout: Duration::from_secs(max_timeout.clamp(1, 300) + 5),
            }),
        })
    }

    fn failed(error: String) -> Self {
        let (tx, _rx) = mpsc::sync_channel::<WorkerCommand>(1);
        Self {
            inner: Arc::new(McpInner {
                tx: Mutex::new(tx),
                specs: Vec::new(),
                routes: HashMap::new(),
                servers: Vec::new(),
                errors: vec![error],
                call_timeout: Duration::from_secs(5),
            }),
        }
    }

    /// Tool specs exposed to the model (`mcp__{server}__{tool}`).
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs.clone()
    }

    /// Connected server names.
    pub fn servers(&self) -> &[String] {
        &self.inner.servers
    }

    /// Per-server startup errors (never fatal).
    pub fn errors(&self) -> Vec<String> {
        self.inner.errors.clone()
    }

    /// Whether `name` routes to a connected MCP tool.
    pub fn has_tool(&self, name: &str) -> bool {
        self.inner.routes.contains_key(name)
    }

    /// Route one `mcp__*` call to its server worker.
    pub fn call(&self, name: &str, arguments_json: &str) -> Result<String, String> {
        let Some((server, tool)) = self.inner.routes.get(name) else {
            return Err(format!("unknown MCP tool `{name}`"));
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let tx = self
                .inner
                .tx
                .lock()
                .map_err(|_| "MCP worker channel is unavailable".to_string())?;
            tx.send(WorkerCommand::Call {
                server: server.clone(),
                tool: tool.clone(),
                arguments_json: arguments_json.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "MCP worker is not running".to_string())?;
        }
        match reply_rx.recv_timeout(self.inner.call_timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(format!("MCP tool `{name}` timed out")),
            Err(RecvTimeoutError::Disconnected) => {
                Err(format!("MCP worker exited while calling `{name}`"))
            }
        }
    }

    /// Execute a tool call as a `ToolOutcome` for `ToolExecutor`.
    pub fn execute(&self, name: &str, arguments_json: &str) -> ToolOutcome {
        match self.call(name, arguments_json) {
            Ok(text) => ToolOutcome::Ok(text),
            Err(message) => ToolOutcome::Err(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, description: &str) -> McpTool {
        McpTool {
            name: name.to_string(),
            description: description.to_string(),
            input_schema: json!({"type": "object", "properties": {}}),
        }
    }

    #[test]
    fn route_tools_prefixes_names_and_maps_back_to_original() {
        let (specs, routes) = route_tools(
            "files",
            &[tool("read-file", "read"), tool("list", "list files")],
        );
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["mcp__files__read-file", "mcp__files__list"]);
        assert_eq!(
            routes.get("mcp__files__read-file"),
            Some(&("files".to_string(), "read-file".to_string()))
        );
        assert_eq!(specs[0].description, "read");
    }

    #[test]
    fn route_tools_sanitizes_server_and_tool_segments() {
        let (specs, routes) = route_tools("my server", &[tool("do.thing", "d")]);
        assert_eq!(specs[0].name, "mcp__my_server__do_thing");
        assert_eq!(
            routes.get("mcp__my_server__do_thing"),
            Some(&("my server".to_string(), "do.thing".to_string()))
        );
    }

    #[test]
    fn connect_returns_none_without_enabled_servers() {
        let text = r#"
schema_version = 1
data_dir = "/tmp/picohermes-mcp-none"
workspace = "/tmp/picohermes-mcp-work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[[mcp.server]]
name = "off"
transport = "stdio"
command = "/bin/true"
enabled = false
"#;
        let config = Config::parse_str(text).unwrap();
        assert!(McpRuntime::connect(&config).is_none());
    }

    #[test]
    fn connect_reports_spawn_error_without_failing() {
        let text = r#"
schema_version = 1
data_dir = "/tmp/picohermes-mcp-err"
workspace = "/tmp/picohermes-mcp-work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[[mcp.server]]
name = "missing"
transport = "stdio"
command = "/nonexistent/picohermes-no-such-mcp-server"
timeout_secs = 1
"#;
        let config = Config::parse_str(text).unwrap();
        let runtime = McpRuntime::connect(&config).unwrap();
        assert!(runtime.specs().is_empty());
        assert!(runtime.servers().is_empty());
        assert!(!runtime.errors().is_empty());
        assert!(runtime.errors()[0].contains("missing"));
        assert!(runtime.call("mcp__missing__x", "{}").is_err());
    }
}
