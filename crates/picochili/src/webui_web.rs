//! Web UI daemon wiring: adapts [`ReadOnlyTurnRunner`] to
//! `pico_ext::webui::WebChatBackend` and builds the configured `WebUi`.
//!
//! The daemon backend exposes the tool registry (names/descriptions), live
//! pending approvals from the shared [`ApprovalBroker`], and approve/deny
//! decisions routed to that same broker (the Telegram store).

use std::sync::Arc;

use pico_agent::ToolExecutor;
use pico_ext::webui::{
    WebAgent, WebApproval, WebCapability, WebChatBackend, WebSession, WebTask, WebToolInfo, WebUi,
    WebUiConfig, WebUsage,
};

use crate::approvals::{ApprovalBroker, WriteGate};
use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::turn_runner::ReadOnlyTurnRunner;

/// Default prompt cap used by the web UI (matches the v12 contract).
pub const DEFAULT_MAX_PROMPT_BYTES: usize = 4096;
/// Default reply cap used by the web UI (matches the v12 contract).
pub const DEFAULT_MAX_REPLY_BYTES: usize = 32_768;
/// Bound on web tool names/descriptions exposed by the backend.
pub const MAX_TOOL_NAME_BYTES: usize = 128;
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 1024;
/// Bound on approval ids/summaries exposed by the backend.
pub const MAX_APPROVAL_ID_BYTES: usize = 128;
pub const MAX_APPROVAL_SUMMARY_BYTES: usize = 1024;
/// Maximum entries returned by the backend (the web UI enforces the same caps).
pub const MAX_TOOLS: usize = 64;
pub const MAX_APPROVALS: usize = 32;

fn bound_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= 1 {
        return String::new();
    }
    let mut end = max_bytes - 1;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// `WebChatBackend` implementation running a bounded one-shot read-only turn.
pub struct TurnWebChatBackend {
    runner: Arc<dyn ReadOnlyTurnRunner>,
    tools: Vec<WebToolInfo>,
    broker: Option<Arc<ApprovalBroker>>,
    config: Option<Config>,
    paths: Option<RuntimePaths>,
}

impl TurnWebChatBackend {
    pub fn new(runner: Arc<dyn ReadOnlyTurnRunner>) -> Self {
        Self {
            runner,
            tools: Vec::new(),
            broker: None,
            config: None,
            paths: None,
        }
    }

    /// Attach config/paths so dashboard and local diagnostics views work.
    pub fn with_context(mut self, config: Config, paths: RuntimePaths) -> Self {
        self.config = Some(config);
        self.paths = Some(paths);
        self
    }

    /// Attach the shared approval broker (daemon/Telegram store).
    pub fn with_broker(mut self, broker: Arc<ApprovalBroker>) -> Self {
        self.broker = Some(broker);
        self
    }

    /// Attach the tool registry entries listed in the web UI.
    pub fn with_tools(mut self, tools: Vec<WebToolInfo>) -> Self {
        self.tools = tools;
        self
    }
}

/// Collect tool names/descriptions from the configured pico-chili registry
/// without connecting MCP servers.
pub fn tool_infos(config: &Config, paths: &RuntimePaths) -> Vec<WebToolInfo> {
    let tools = match crate::agent_tools::build_agent_tools_with_mcp(
        config,
        paths,
        WriteGate::Denied,
        None,
    ) {
        Ok(tools) => tools,
        Err(error) => {
            if crate::env_compat::var("RUST_LOG")
                .map(|value| value.to_ascii_lowercase().contains("debug"))
                .unwrap_or(false)
            {
                eprintln!("debug: webui tool registry unavailable: {}", error.message);
            }
            return Vec::new();
        }
    };
    tools
        .specs()
        .into_iter()
        .take(MAX_TOOLS)
        .map(|spec| WebToolInfo {
            name: bound_utf8(&spec.name, MAX_TOOL_NAME_BYTES),
            description: bound_utf8(&spec.description, MAX_TOOL_DESCRIPTION_BYTES),
        })
        .collect()
}

impl WebChatBackend for TurnWebChatBackend {
    fn reply(&self, prompt: &str) -> Result<String, String> {
        self.runner.run(prompt)
    }

    fn tools(&self) -> Vec<WebToolInfo> {
        self.tools
            .iter()
            .take(MAX_TOOLS)
            .map(|tool| WebToolInfo {
                name: bound_utf8(&tool.name, MAX_TOOL_NAME_BYTES),
                description: bound_utf8(&tool.description, MAX_TOOL_DESCRIPTION_BYTES),
            })
            .collect()
    }

    fn pending_approvals(&self) -> Vec<WebApproval> {
        let Some(broker) = &self.broker else {
            return Vec::new();
        };
        broker
            .pending()
            .into_iter()
            .take(MAX_APPROVALS)
            .map(|(id, summary)| WebApproval {
                id: bound_utf8(&id, MAX_APPROVAL_ID_BYTES),
                summary: bound_utf8(&summary, MAX_APPROVAL_SUMMARY_BYTES),
            })
            .collect()
    }

    fn decide_approval(&self, id: &str, approve: bool) -> Result<String, String> {
        let Some(broker) = &self.broker else {
            return Err("approvals not supported by this backend".into());
        };
        broker.decide(id, approve)
    }

    fn sessions(&self) -> Vec<WebSession> {
        let (Some(config), Some(paths)) = (&self.config, &self.paths) else {
            return Vec::new();
        };
        crate::ops::sessions(config, paths)
            .into_iter()
            .map(|row| WebSession {
                id: bound_utf8(&row.id, MAX_TOOL_NAME_BYTES),
                summary: bound_utf8(&row.summary, MAX_TOOL_DESCRIPTION_BYTES),
            })
            .collect()
    }

    fn tasks(&self) -> Vec<WebTask> {
        let Some(config) = &self.config else {
            return Vec::new();
        };
        crate::ops::tasks(&config.data_dir)
            .into_iter()
            .map(|row| WebTask {
                id: bound_utf8(&row.id, MAX_TOOL_NAME_BYTES),
                title: bound_utf8(&row.title, MAX_TOOL_DESCRIPTION_BYTES),
                status: bound_utf8(&row.status, MAX_TOOL_NAME_BYTES),
            })
            .collect()
    }

    fn agents(&self) -> Vec<WebAgent> {
        let Some(config) = &self.config else {
            return Vec::new();
        };
        let status = self.paths.as_ref().and_then(crate::ops::status_snapshot);
        let pending = self
            .broker
            .as_ref()
            .map(|broker| broker.pending().len())
            .unwrap_or(0);
        crate::ops::agents(config, status.as_ref(), pending)
            .into_iter()
            .map(|row| WebAgent {
                id: bound_utf8(&row.id, MAX_TOOL_NAME_BYTES),
                role: bound_utf8(&row.role, MAX_TOOL_NAME_BYTES),
                state: bound_utf8(&row.state, MAX_TOOL_NAME_BYTES),
                detail: bound_utf8(&row.detail, MAX_TOOL_DESCRIPTION_BYTES),
            })
            .collect()
    }

    fn usage(&self) -> WebUsage {
        let (Some(config), Some(paths)) = (&self.config, &self.paths) else {
            return WebUsage::default();
        };
        let usage = crate::ops::usage(config, paths);
        WebUsage {
            turns: usage.turns,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            detail: bound_utf8(&usage.detail, MAX_TOOL_DESCRIPTION_BYTES),
        }
    }

    fn capabilities(&self) -> Vec<WebCapability> {
        let Some(config) = &self.config else {
            return Vec::new();
        };
        crate::ops::capabilities(config)
            .into_iter()
            .map(|row| WebCapability {
                name: bound_utf8(&row.name, MAX_TOOL_NAME_BYTES),
                enabled: row.enabled,
                detail: bound_utf8(&row.detail, MAX_TOOL_DESCRIPTION_BYTES),
            })
            .collect()
    }

    fn local_diagnostics(&self) -> String {
        let (Some(config), Some(paths)) = (&self.config, &self.paths) else {
            return String::new();
        };
        let config_path = crate::paths::resolve_config_path(None);
        crate::diagnostics::local_report(config, paths, Some(&config_path))
    }
}

/// Translate `[webui]` config + resolved secret into the crate config.
pub fn webui_config(config: &Config, secret: String) -> WebUiConfig {
    WebUiConfig {
        enabled: config.webui.enabled,
        bind: config.webui.bind.clone(),
        path: config.webui.path.clone(),
        secret,
        title: config.webui.title.clone(),
        max_prompt_bytes: DEFAULT_MAX_PROMPT_BYTES,
        max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
    }
}

/// Build the `WebUi` handler backed by a read-only one-shot turn runner.
pub fn build_webui(config: &Config, secret: String, runner: Arc<dyn ReadOnlyTurnRunner>) -> WebUi {
    build_webui_with_broker(config, secret, runner, None)
}

/// Build the daemon `WebUi` with tool listing and shared approval management.
pub fn build_webui_with_broker(
    config: &Config,
    secret: String,
    runner: Arc<dyn ReadOnlyTurnRunner>,
    broker: Option<Arc<ApprovalBroker>>,
) -> WebUi {
    let paths = RuntimePaths::from_config(config);
    let tools = tool_infos(config, &paths);
    let mut backend = TurnWebChatBackend::new(runner)
        .with_tools(tools)
        .with_context(config.clone(), paths.clone());
    if let Some(broker) = broker {
        backend = backend.with_broker(broker);
    }
    let backend: Arc<dyn WebChatBackend> = Arc::new(backend);
    WebUi::new(webui_config(config, secret), backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pico_wire::webhook::{WebhookHandler, WebhookRequest};
    use serde_json::Value;
    use std::path::Path;

    struct FakeRunner;

    impl ReadOnlyTurnRunner for FakeRunner {
        fn run(&self, prompt: &str) -> Result<String, String> {
            if prompt == "fail" {
                Err("backend failed".to_string())
            } else {
                Ok(format!("fake reply: {prompt}"))
            }
        }
    }

    fn config() -> Config {
        let root = Path::new("/tmp/pico-webui-test");
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/token"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[webui]
enabled = true
secret_file = "/etc/webui-secret"
title = "Test UI"
"#,
            root.join("data").display(),
            root.join("work").display()
        );
        Config::parse_str(&text).expect("config")
    }

    #[test]
    fn backend_adapter_delegates_to_runner() {
        let backend = TurnWebChatBackend::new(Arc::new(FakeRunner));
        assert_eq!(backend.reply("hello").unwrap(), "fake reply: hello");
        assert!(backend.reply("fail").is_err());
    }

    #[test]
    fn webui_config_maps_fields_and_defaults() {
        let config = config();
        let ui = webui_config(&config, "top-secret".to_string());
        assert!(ui.enabled);
        assert_eq!(ui.bind, "127.0.0.1:8790");
        assert_eq!(ui.path, "/");
        assert_eq!(ui.title, "Test UI");
        assert_eq!(ui.secret, "top-secret");
        assert_eq!(ui.max_prompt_bytes, 4096);
        assert_eq!(ui.max_reply_bytes, 32768);
    }

    #[test]
    fn fake_backend_wired_through_webui_respond() {
        let config = config();
        let ui = build_webui(&config, "secret".to_string(), Arc::new(FakeRunner));
        let req = WebhookRequest {
            method: "POST".to_string(),
            path: "/api/chat".to_string(),
            headers: Vec::new(),
            body: br#"{"prompt":"ping"}"#.to_vec(),
        };
        let response = ui.respond(&req);
        assert_eq!(response.status, 200);
        let value: Value = serde_json::from_slice(&response.body).expect("json");
        assert_eq!(value["reply"], "fake reply: ping");
    }

    fn temp_broker() -> (tempfile::TempDir, Arc<ApprovalBroker>) {
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
            dir.path().join("data").display(),
            dir.path().join("work").display(),
            dir.path().join("key").display(),
            dir.path().join("token").display()
        );
        let config = Config::parse_str(&text).unwrap();
        let paths = RuntimePaths::from_config(&config);
        (dir, Arc::new(ApprovalBroker::new(&config, &paths)))
    }

    fn queue_terminal_approval(broker: &Arc<ApprovalBroker>) -> String {
        let terminal_config = pico_tools::terminal::TerminalConfig {
            enabled: true,
            allow_commands: vec!["echo".to_string()],
            timeout_secs: 5,
            max_output_bytes: 1024,
            cwd_subdir: None,
        };
        let terminal = pico_tools::terminal::TerminalTool::new(
            std::path::PathBuf::from("/tmp/pico-webui-test/work"),
            terminal_config,
        );
        let mut gated =
            crate::approvals::GatedTerminal::new(terminal, WriteGate::Broker(broker.clone()));
        let _ = gated.execute("terminal", r#"{"command":"echo hi"}"#);
        broker.pending().first().map(|(id, _)| id.clone()).unwrap()
    }

    #[test]
    fn backend_lists_tools_approvals_and_decides_against_fake_broker() {
        let config = config();
        let paths = RuntimePaths::from_config(&config);
        let tools = tool_infos(&config, &paths);
        assert!(tools.iter().any(|tool| tool.name == "write_file"));
        assert!(tools
            .iter()
            .all(|tool| tool.name.len() <= MAX_TOOL_NAME_BYTES));

        let (_dir, broker) = temp_broker();
        assert!(broker.pending().is_empty());
        let id = queue_terminal_approval(&broker);
        let backend = TurnWebChatBackend::new(Arc::new(FakeRunner))
            .with_tools(tools)
            .with_broker(broker.clone());
        assert!(!backend.tools().is_empty());
        let pending = backend.pending_approvals();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, id);
        assert!(pending[0].summary.contains("terminal") || pending[0].summary.contains("echo"));

        let denied = backend.decide_approval(&id, false).unwrap();
        assert!(denied.contains("denied"), "{denied}");
        assert!(backend.pending_approvals().is_empty());
        assert!(backend.decide_approval(&id, true).is_err());
        assert!(backend.decide_approval("unknown", true).is_err());
    }

    #[test]
    fn backend_without_broker_reports_unsupported_approvals() {
        let backend = TurnWebChatBackend::new(Arc::new(FakeRunner));
        assert!(backend.pending_approvals().is_empty());
        assert!(backend.decide_approval("x", true).is_err());
    }
}
