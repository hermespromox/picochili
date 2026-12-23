//! Optional single-page web chat UI served through `pico_wire::webhook`.
//!
//! The UI is a single self-contained HTML page (inline CSS and JavaScript,
//! no CDN and no external requests). The webhook server enforces
//! authentication (`x-pico-secret` header or `?secret=` query); the page reads
//! `?secret=` from the current location, keeps it in a JavaScript variable,
//! and sends it as the `x-pico-secret` header on chat requests.
//!
//! Plain HTTP on loopback is for local use only; expose this through a
//! TLS-terminating reverse proxy if it must reach beyond the local machine.
//!
//! Routes handled by [`WebUi`] (relative to [`WebUiConfig::path`]):
//!
//! * `GET {path}` — the chat page (200 `text/html`) with tools and approvals
//!   panels;
//! * `POST {path}api/chat` — JSON `{ "prompt": "..." }` → 200
//!   `{ "reply": "..." }` (502 on backend error, 413 prompt too large,
//!   400 bad JSON or empty prompt);
//! * `GET {path}api/tools` — 200 `{ "tools": [{ "name": "..", "description": ".." }] }`
//!   (at most [`MAX_TOOLS`] entries, bounded strings);
//! * `GET {path}api/approvals` — 200
//!   `{ "approvals": [{ "id": "..", "summary": ".." }] }` (at most
//!   [`MAX_APPROVALS`] entries, bounded strings);
//! * `POST {path}api/approvals/{id}` — JSON `{ "approve": true|false }` → 200
//!   `{ "result": ".." }` (400 bad JSON, 404 unknown id, 413 body over 4 KiB,
//!   502 on backend error);
//! * `GET {path}api/tasks` — 200
//!   `{ "tasks": [{ "id": "..", "kind": "..", "title": "..", "status": "..", "detail": ".." }],
//!      "page": 0, "page_size": 10, "total": N }` (bounded page);
//! * `GET {path}api/tasks/{page}` (optionally `/{page}/{page_size}`) — the
//!   same board payload for another bounded page;
//! * anything else — 404, or 405 for an unsupported method/route combination.

use std::fmt;
use std::sync::Arc;

use pico_wire::webhook::{WebhookConfig, WebhookHandler, WebhookRequest, WebhookResponse};
use serde_json::Value;

/// Default listen address (loopback only).
pub const DEFAULT_BIND: &str = "127.0.0.1:8790";
/// Default mount path.
pub const DEFAULT_PATH: &str = "/";
/// Default page title.
pub const DEFAULT_TITLE: &str = "PicoChili";
/// Minimal URL-encoded SVG favicon (PicoChili emblem, chili-red and green palette).
pub const FAVICON_DATA_URI: &str = "data:image/svg+xml,%3Csvg%20xmlns%3D%22http%3A%2F%2Fwww.w3.org%2F2000%2Fsvg%22%20viewBox%3D%220%200%2032%2032%22%20shape-rendering%3D%22crispEdges%22%3E%3Cpath%20fill%3D%22%23361B26%22%20d%3D%22M19%201h4v1H19zM17%202h2v1H17zM23%202h1v1H23zM16%203h1v1H16zM23%203h1v1H23zM15%204h1v1H15zM20%204h3v1H20zM15%205h1v1H15zM19%205h1v1H19zM14%206h7v1H14zM12%207h2v1H12zM21%207h2v1H21zM11%208h1v1H11zM23%208h1v1H23zM10%209h1v1H10zM24%209h1v1H24zM9%2010h1v1H9zM25%2010h1v1H25zM9%2011h1v1H9zM25%2011h1v1H25zM9%2012h1v1H9zM25%2012h1v1H25zM9%2013h1v1H9zM25%2013h1v1H25zM9%2014h1v1H9zM25%2014h1v1H25zM9%2015h1v1H9zM24%2015h1v1H24zM9%2016h1v1H9zM24%2016h1v1H24zM8%2017h1v1H8zM23%2017h1v1H23zM8%2018h1v1H8zM23%2018h1v1H23zM7%2019h1v1H7zM22%2019h1v1H22zM6%2020h1v1H6zM21%2020h1v1H21zM5%2021h1v1H5zM20%2021h1v1H20zM4%2022h1v1H4zM19%2022h1v1H19zM3%2023h1v1H3zM17%2023h2v1H17zM2%2024h1v1H2zM14%2024h3v1H14zM2%2025h1v1H2zM11%2025h3v1H11zM2%2026h1v1H2zM7%2026h4v1H7zM3%2027h4v1H3z%22%20%2F%3E%3Cpath%20fill%3D%22%23176341%22%20d%3D%22M19%202h1v1H19zM17%203h1v1H17zM16%204h1v1H16zM16%205h1v1H16zM15%207h5v1H15z%22%20%2F%3E%3Cpath%20fill%3D%22%23319A57%22%20d%3D%22M20%202h3v1H20zM18%203h1v1H18zM22%203h1v1H22zM17%204h1v1H17zM19%204h1v1H19zM17%205h2v1H17zM17%208h2v1H17z%22%20%2F%3E%3Cpath%20fill%3D%22%2383D66B%22%20d%3D%22M19%203h3v1H19zM18%204h1v1H18z%22%20%2F%3E%3Cpath%20fill%3D%22%23EF4136%22%20d%3D%22M14%207h1v1H14zM12%208h2v1H12zM19%208h2v1H19zM11%209h2v1H11zM16%209h6v1H16zM10%2010h2v1H10zM15%2010h8v1H15zM11%2011h1v1H11zM15%2011h8v1H15zM11%2012h1v1H11zM13%2012h10v1H13zM11%2013h1v1H11zM13%2013h10v1H13zM11%2014h12v1H11zM11%2015h11v1H11zM11%2016h11v1H11zM10%2017h11v1H10zM10%2018h11v1H10zM9%2019h11v1H9zM8%2020h11v1H8zM7%2021h9v1H7zM6%2022h2v1H6zM9%2022h6v1H9zM5%2023h2v1H5zM8%2023h5v1H8zM4%2024h1v1H4zM7%2024h3v1H7zM5%2025h2v1H5z%22%20%2F%3E%3Cpath%20fill%3D%22%23B52532%22%20d%3D%22M20%207h1v1H20zM21%208h2v1H21zM22%209h2v1H22zM23%2010h2v1H23zM23%2011h2v1H23zM23%2012h2v1H23zM23%2013h2v1H23zM23%2014h2v1H23zM22%2015h2v1H22zM22%2016h2v1H22zM21%2017h2v1H21zM21%2018h2v1H21zM20%2019h2v1H20zM19%2020h2v1H19zM16%2021h4v1H16zM15%2022h4v1H15zM13%2023h4v1H13zM10%2024h4v1H10zM7%2025h4v1H7zM3%2026h4v1H3z%22%20%2F%3E%3Cpath%20fill%3D%22%23FF8261%22%20d%3D%22M14%208h3v1H14zM13%209h3v1H13zM12%2010h1v1H12zM14%2010h1v1H14zM13%2011h2v1H13zM8%2022h1v1H8zM7%2023h1v1H7zM5%2024h2v1H5zM4%2025h1v1H4z%22%20%2F%3E%3Cpath%20fill%3D%22%23FFA58A%22%20d%3D%22M13%2010h1v1H13zM12%2011h1v1H12zM12%2012h1v1H12zM12%2013h1v1H12z%22%20%2F%3E%3Cpath%20fill%3D%22%23D92F34%22%20d%3D%22M10%2011h1v1H10zM10%2012h1v1H10zM10%2013h1v1H10zM10%2014h1v1H10zM10%2015h1v1H10zM10%2016h1v1H10zM9%2017h1v1H9zM9%2018h1v1H9zM8%2019h1v1H8zM7%2020h1v1H7zM6%2021h1v1H6zM5%2022h1v1H5zM4%2023h1v1H4zM3%2024h1v1H3zM3%2025h1v1H3z%22%20%2F%3E%3C%2Fsvg%3E";
/// Default accepted prompt size in bytes.
pub const DEFAULT_MAX_PROMPT_BYTES: usize = 4096;
/// Default accepted reply size in bytes.
pub const DEFAULT_MAX_REPLY_BYTES: usize = 32_768;
/// Upper bound on the rendered single-page UI HTML (24 KiB, below the 32 KiB
/// contract limit).
pub const MAX_PAGE_BYTES: usize = 24 * 1024;
/// Maximum number of tools listed by `GET {path}api/tools`.
pub const MAX_TOOLS: usize = 64;
/// Maximum number of pending approvals listed by `GET {path}api/approvals`.
pub const MAX_APPROVALS: usize = 32;
/// Maximum accepted approval decision request body in bytes (4 KiB).
pub const MAX_APPROVAL_BODY_BYTES: usize = 4 * 1024;
/// Bound on tool names returned by the API and rendered in the UI.
pub const MAX_TOOL_NAME_BYTES: usize = 128;
/// Bound on tool descriptions returned by the API and rendered in the UI.
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 1024;
/// Bound on approval ids returned by the API and rendered in the UI.
pub const MAX_APPROVAL_ID_BYTES: usize = 128;
/// Bound on approval summaries returned by the API and rendered in the UI.
pub const MAX_APPROVAL_SUMMARY_BYTES: usize = 1024;
/// Maximum number of child agents listed by `GET {path}api/agents`.
pub const MAX_AGENTS: usize = 32;
/// Bound on child agent ids/names/status strings returned by the API.
pub const MAX_AGENT_ID_BYTES: usize = 64;
pub const MAX_AGENT_NAME_BYTES: usize = 64;
pub const MAX_AGENT_STATUS_BYTES: usize = 32;
pub const MAX_AGENT_TOOL_BYTES: usize = 64;
pub const MAX_AGENT_REASON_BYTES: usize = 240;
pub const MAX_AGENT_RESULT_REF_BYTES: usize = 128;
/// Maximum accepted steering message in a web agent action body.
pub const MAX_AGENT_MESSAGE_BYTES: usize = 2048;
/// Default board page size.
pub const DEFAULT_TASKS_PAGE_SIZE: usize = 10;
/// Maximum board page size accepted by `GET {path}api/tasks...`.
pub const MAX_TASKS_PAGE_SIZE: usize = 20;
/// Maximum board page index accepted.
pub const MAX_TASKS_PAGE: usize = 1000;
/// Bound on board ids.
pub const MAX_TASK_ID_BYTES: usize = 128;
/// Bound on board kinds.
pub const MAX_TASK_KIND_BYTES: usize = 32;
/// Bound on board titles.
pub const MAX_TASK_TITLE_BYTES: usize = 256;
/// Bound on board status labels.
pub const MAX_TASK_STATUS_BYTES: usize = 64;
/// Bound on board detail text.
pub const MAX_TASK_DETAIL_BYTES: usize = 512;
/// Default rows per page for paginated dashboard endpoints.
pub const DEFAULT_PAGE_SIZE: usize = 10;
/// Maximum rows considered per collection before pagination (bounded memory).
pub const MAX_DASHBOARD_ROWS: usize = 500;
/// Bound on dashboard ids/titles/status strings.
pub const MAX_ROW_FIELD_BYTES: usize = 256;
/// Bound on the local diagnostics payload returned by `api/debug/local`.
pub const MAX_DIAGNOSTICS_BYTES: usize = 16 * 1024;

/// Configuration for [`WebUi`].
#[derive(Clone, PartialEq, Eq)]
pub struct WebUiConfig {
    /// Whether the daemon should serve the web UI.
    pub enabled: bool,
    /// Listen address, e.g. `127.0.0.1:8790`.
    pub bind: String,
    /// Base path, e.g. `/` (the chat API lives at `{path}api/chat`).
    pub path: String,
    /// Shared secret required by the webhook server.
    pub secret: String,
    /// Page title shown in the browser tab and header.
    pub title: String,
    /// Maximum accepted prompt size in bytes.
    pub max_prompt_bytes: usize,
    /// Maximum reply size in bytes (longer replies are truncated with a marker).
    pub max_reply_bytes: usize,
}

impl Default for WebUiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: DEFAULT_BIND.to_owned(),
            path: DEFAULT_PATH.to_owned(),
            secret: String::new(),
            title: DEFAULT_TITLE.to_owned(),
            max_prompt_bytes: DEFAULT_MAX_PROMPT_BYTES,
            max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
        }
    }
}

impl fmt::Debug for WebUiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebUiConfig")
            .field("enabled", &self.enabled)
            .field("bind", &self.bind)
            .field("path", &self.path)
            .field("secret", &"<redacted>")
            .field("title", &self.title)
            .field("max_prompt_bytes", &self.max_prompt_bytes)
            .field("max_reply_bytes", &self.max_reply_bytes)
            .finish()
    }
}

/// A tool exposed to the web UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebToolInfo {
    /// Tool name.
    pub name: String,
    /// Human-readable description.
    pub description: String,
}

/// A pending approval request exposed to the web UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebApproval {
    /// Opaque approval id used to approve or deny the request.
    pub id: String,
    /// Human-readable notice (tool + args); never secrets.
    pub summary: String,
}

/// Compact child agent status exposed to the web UI (no transcript).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebAgent {
    pub id: String,
    pub name: String,
    pub status: String,
    pub elapsed_secs: u64,
    pub turns: u32,
    pub tool_calls: u32,
    pub last_tool: Option<String>,
    pub terminal_reason: Option<String>,
    pub result_ref: Option<String>,
    /// Dashboard role/state/detail (PC-27).
    pub role: String,
    pub state: String,
    pub detail: String,
}

/// One bounded entry in the `/tasks` workflow/task board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebTaskEntry {
    pub id: String,
    /// `task` or `workflow`.
    pub kind: String,
    pub title: String,
    pub status: String,
    pub detail: String,
}

/// One bounded page of board entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebTaskPage {
    pub entries: Vec<WebTaskEntry>,
    pub page: usize,
    pub page_size: usize,
    pub total: usize,
}

/// Session row shown on the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSession {
    pub id: String,
    pub summary: String,
}

/// Persistent task row shown on the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebTask {
    pub id: String,
    pub title: String,
    pub status: String,
}

/// Compact usage counters (no raw provider billing data).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebUsage {
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub detail: String,
}

/// Capability/limitation row: disabled features are shown explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebCapability {
    pub name: String,
    pub enabled: bool,
    pub detail: String,
}

/// Chat backend invoked for each accepted prompt.
pub trait WebChatBackend: Send + Sync {
    /// Produce a reply for `prompt` or return an error message.
    fn reply(&self, prompt: &str) -> Result<String, String>;

    /// Tools available to the chat, listed in the web UI (bounded to
    /// [`MAX_TOOLS`]).
    fn tools(&self) -> Vec<WebToolInfo> {
        Vec::new()
    }

    /// Pending approvals, listed in the web UI (bounded to [`MAX_APPROVALS`]).
    fn pending_approvals(&self) -> Vec<WebApproval> {
        Vec::new()
    }

    /// Approve or deny a pending approval by `id`.
    fn decide_approval(&self, _id: &str, _approve: bool) -> Result<String, String> {
        Err("approvals not supported by this backend".into())
    }

    /// Bounded session list (paginated by [`WebUi`]).
    fn sessions(&self) -> Vec<WebSession> {
        Vec::new()
    }

    /// Bounded task board (paginated by [`WebUi`]).
    fn tasks(&self) -> Vec<WebTask> {
        Vec::new()
    }

    /// Child agent runs / agent state board (bounded to [`MAX_AGENTS`]).
    fn agents(&self) -> Vec<WebAgent> {
        Vec::new()
    }

    /// Perform `stop` / `steer` / `resume` on a child agent run by `id`.
    fn agent_action(
        &self,
        _id: &str,
        _action: &str,
        _message: Option<&str>,
    ) -> Result<String, String> {
        Err("agents not supported by this backend".into())
    }

    /// One bounded page of the task/workflow board.
    fn task_page(&self, page: usize, page_size: usize) -> WebTaskPage {
        WebTaskPage {
            entries: Vec::new(),
            page,
            page_size,
            total: 0,
        }
    }

    /// Compact usage counters.
    fn usage(&self) -> WebUsage {
        WebUsage::default()
    }

    /// Capability/limitation rows (disabled features shown explicitly).
    fn capabilities(&self) -> Vec<WebCapability> {
        Vec::new()
    }

    /// Sanitized `local` diagnostics text (never secrets, never uploaded).
    fn local_diagnostics(&self) -> String {
        String::new()
    }
}

/// Web UI handler implementing [`WebhookHandler`].
pub struct WebUi {
    config: WebUiConfig,
    backend: Arc<dyn WebChatBackend>,
}

impl WebUi {
    /// Build a web UI handler from a configuration and a chat backend.
    pub fn new(config: WebUiConfig, backend: Arc<dyn WebChatBackend>) -> Self {
        Self { config, backend }
    }

    /// The configuration this UI was built with.
    pub fn config(&self) -> &WebUiConfig {
        &self.config
    }

    /// Path of the chat API endpoint (`{path}api/chat`).
    pub fn chat_path(&self) -> String {
        format!("{}api/chat", self.config.path)
    }

    /// Path of the tools API endpoint (`{path}api/tools`).
    pub fn tools_path(&self) -> String {
        format!("{}api/tools", self.config.path)
    }

    /// Path of the approvals API endpoint (`{path}api/approvals`).
    pub fn approvals_path(&self) -> String {
        format!("{}api/approvals", self.config.path)
    }

    /// Prefix of the approval decision endpoint (`{path}api/approvals/`).
    pub fn approval_decision_prefix(&self) -> String {
        format!("{}api/approvals/", self.config.path)
    }

    /// Path of the child agents API endpoint (`{path}api/agents`).
    pub fn agents_path(&self) -> String {
        format!("{}api/agents", self.config.path)
    }

    /// Prefix of the agent action endpoint (`{path}api/agents/`).
    pub fn agent_action_prefix(&self) -> String {
        format!("{}api/agents/", self.config.path)
    }

    /// Path of the paginated sessions endpoint (`{path}api/sessions`).
    pub fn sessions_path(&self) -> String {
        format!("{}api/sessions", self.config.path)
    }

    /// Path of the task board endpoint (`{path}api/tasks`).
    pub fn tasks_path(&self) -> String {
        format!("{}api/tasks", self.config.path)
    }

    /// Prefix of the paged task board endpoint (`{path}api/tasks/`).
    pub fn tasks_page_prefix(&self) -> String {
        format!("{}api/tasks/", self.config.path)
    }

    /// Path of the usage endpoint (`{path}api/usage`).
    pub fn usage_path(&self) -> String {
        format!("{}api/usage", self.config.path)
    }

    /// Path of the capability endpoint (`{path}api/capabilities`).
    pub fn capabilities_path(&self) -> String {
        format!("{}api/capabilities", self.config.path)
    }

    /// Path of the sanitized local diagnostics endpoint (`{path}api/debug/local`).
    pub fn debug_local_path(&self) -> String {
        format!("{}api/debug/local", self.config.path)
    }

    /// Render the single-page HTML chat UI.
    pub fn page_html(&self) -> String {
        render_page(&self.config)
    }

    /// Webhook server configuration matching this UI (bind, path, secret and a
    /// body limit large enough for a maximum-size prompt plus JSON overhead).
    pub fn webhook_config(&self) -> WebhookConfig {
        WebhookConfig {
            bind: self.config.bind.clone(),
            path: self.config.path.clone(),
            secret: self.config.secret.clone(),
            max_body: self.config.max_prompt_bytes.saturating_add(1024).max(1024),
            ..WebhookConfig::default()
        }
    }

    fn error(status: u16, message: &str) -> WebhookResponse {
        WebhookResponse::json_body(status, &serde_json::json!({ "error": message }))
    }

    fn handle_chat(&self, req: &WebhookRequest) -> WebhookResponse {
        let value: Value = match serde_json::from_slice(&req.body) {
            Ok(value) => value,
            Err(_) => return Self::error(400, "invalid JSON body"),
        };
        let Some(prompt) = value.get("prompt").and_then(Value::as_str) else {
            return Self::error(400, "missing string field 'prompt'");
        };
        if prompt.len() > self.config.max_prompt_bytes {
            return Self::error(413, "prompt too large");
        }
        if prompt.trim().is_empty() {
            return Self::error(400, "prompt must not be empty");
        }
        match self.backend.reply(prompt) {
            Ok(reply) => {
                let reply = truncate_with_marker(&reply, self.config.max_reply_bytes);
                WebhookResponse::json_body(200, &serde_json::json!({ "reply": reply }))
            }
            Err(message) => {
                let message = truncate_with_marker(&message, self.config.max_reply_bytes);
                WebhookResponse::json_body(502, &serde_json::json!({ "error": message }))
            }
        }
    }

    fn handle_tools(&self) -> WebhookResponse {
        let tools: Vec<Value> = self
            .backend
            .tools()
            .into_iter()
            .take(MAX_TOOLS)
            .map(|tool| {
                serde_json::json!({
                    "name": truncate_with_marker(&tool.name, MAX_TOOL_NAME_BYTES),
                    "description": truncate_with_marker(
                        &tool.description,
                        MAX_TOOL_DESCRIPTION_BYTES,
                    ),
                })
            })
            .collect();
        WebhookResponse::json_body(200, &serde_json::json!({ "tools": tools }))
    }

    fn handle_approvals(&self) -> WebhookResponse {
        let approvals: Vec<Value> = self
            .backend
            .pending_approvals()
            .into_iter()
            .take(MAX_APPROVALS)
            .map(|approval| {
                serde_json::json!({
                    "id": truncate_with_marker(&approval.id, MAX_APPROVAL_ID_BYTES),
                    "summary": truncate_with_marker(
                        &approval.summary,
                        MAX_APPROVAL_SUMMARY_BYTES,
                    ),
                })
            })
            .collect();
        WebhookResponse::json_body(200, &serde_json::json!({ "approvals": approvals }))
    }

    fn handle_tasks(&self, page: usize, page_size: usize) -> WebhookResponse {
        let page = page.min(MAX_TASKS_PAGE);
        let page_size = page_size.clamp(1, MAX_TASKS_PAGE_SIZE);
        let board = self.backend.task_page(page, page_size);
        let tasks: Vec<Value> = board
            .entries
            .into_iter()
            .take(MAX_TASKS_PAGE_SIZE)
            .map(|entry| {
                serde_json::json!({
                    "id": truncate_with_marker(&entry.id, MAX_TASK_ID_BYTES),
                    "kind": truncate_with_marker(&entry.kind, MAX_TASK_KIND_BYTES),
                    "title": truncate_with_marker(&entry.title, MAX_TASK_TITLE_BYTES),
                    "status": truncate_with_marker(&entry.status, MAX_TASK_STATUS_BYTES),
                    "detail": truncate_with_marker(&entry.detail, MAX_TASK_DETAIL_BYTES),
                })
            })
            .collect();
        WebhookResponse::json_body(
            200,
            &serde_json::json!({
                "tasks": tasks,
                "page": page,
                "page_size": page_size,
                "total": board.total,
            }),
        )
    }

    fn paged_response(items: Vec<Value>, page: usize, key: &str) -> WebhookResponse {
        let total = items.len();
        let page_size = DEFAULT_PAGE_SIZE;
        let pages = if total == 0 {
            0
        } else {
            total.div_ceil(page_size)
        };
        let start = page.saturating_sub(1).saturating_mul(page_size);
        let slice: Vec<Value> = items.into_iter().skip(start).take(page_size).collect();
        WebhookResponse::json_body(
            200,
            &serde_json::json!({
                key: slice,
                "page": page,
                "page_size": page_size,
                "total": total,
                "pages": pages,
                "has_more": page < pages,
            }),
        )
    }

    fn page_param(path: &str, base: &str) -> Option<Result<usize, WebhookResponse>> {
        if path == base {
            return Some(Ok(1));
        }
        let rest = path.strip_prefix(base)?.strip_prefix('/')?;
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return Some(Err(Self::error(400, "invalid page number")));
        }
        match rest.parse::<usize>() {
            Ok(page) if page >= 1 => Some(Ok(page)),
            _ => Some(Err(Self::error(400, "invalid page number"))),
        }
    }

    fn handle_sessions(&self, page: usize) -> WebhookResponse {
        let items: Vec<Value> = self
            .backend
            .sessions()
            .into_iter()
            .take(MAX_DASHBOARD_ROWS)
            .map(|row| {
                serde_json::json!({
                    "id": truncate_with_marker(&row.id, MAX_ROW_FIELD_BYTES),
                    "summary": truncate_with_marker(&row.summary, MAX_TOOL_DESCRIPTION_BYTES),
                })
            })
            .collect();
        Self::paged_response(items, page, "sessions")
    }

    fn handle_dashboard_tasks(&self, page: usize) -> WebhookResponse {
        let items: Vec<Value> = self
            .backend
            .tasks()
            .into_iter()
            .take(MAX_DASHBOARD_ROWS)
            .map(|row| {
                serde_json::json!({
                    "id": truncate_with_marker(&row.id, MAX_ROW_FIELD_BYTES),
                    "title": truncate_with_marker(&row.title, MAX_TOOL_DESCRIPTION_BYTES),
                    "status": truncate_with_marker(&row.status, MAX_ROW_FIELD_BYTES),
                })
            })
            .collect();
        Self::paged_response(items, page, "tasks")
    }

    fn handle_agents_page(&self, page: usize) -> WebhookResponse {
        let items: Vec<Value> = self
            .backend
            .agents()
            .into_iter()
            .take(MAX_DASHBOARD_ROWS)
            .map(|row| {
                serde_json::json!({
                    "id": truncate_with_marker(&row.id, MAX_ROW_FIELD_BYTES),
                    "role": truncate_with_marker(&row.role, MAX_ROW_FIELD_BYTES),
                    "state": truncate_with_marker(&row.state, MAX_ROW_FIELD_BYTES),
                    "detail": truncate_with_marker(&row.detail, MAX_TOOL_DESCRIPTION_BYTES),
                })
            })
            .collect();
        Self::paged_response(items, page, "agents")
    }

    fn handle_usage(&self) -> WebhookResponse {
        let usage = self.backend.usage();
        WebhookResponse::json_body(
            200,
            &serde_json::json!({
                "usage": {
                    "turns": usage.turns,
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "detail": truncate_with_marker(&usage.detail, MAX_TOOL_DESCRIPTION_BYTES),
                }
            }),
        )
    }

    fn handle_capabilities(&self) -> WebhookResponse {
        let rows: Vec<Value> = self
            .backend
            .capabilities()
            .into_iter()
            .take(MAX_TOOLS)
            .map(|row| {
                serde_json::json!({
                    "name": truncate_with_marker(&row.name, MAX_TOOL_NAME_BYTES),
                    "enabled": row.enabled,
                    "detail": truncate_with_marker(&row.detail, MAX_TOOL_DESCRIPTION_BYTES),
                })
            })
            .collect();
        WebhookResponse::json_body(
            200,
            &serde_json::json!({
                "capabilities": rows,
                "target": format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
            }),
        )
    }

    fn handle_debug_local(&self) -> WebhookResponse {
        let raw = self.backend.local_diagnostics();
        let text = if raw.trim().is_empty() {
            "no local diagnostics available".to_string()
        } else {
            truncate_with_marker(&raw, MAX_DIAGNOSTICS_BYTES)
        };
        WebhookResponse::json_body(
            200,
            &serde_json::json!({
                "scope": "local",
                "diagnostics": text,
                "upload": false,
                "notice": "LOCAL DIAGNOSTICS — review before sharing. Never uploaded automatically; no secrets or hidden reasoning included.",
            }),
        )
    }

    fn handle_decide(&self, id: &str, req: &WebhookRequest) -> WebhookResponse {
        if req.body.len() > MAX_APPROVAL_BODY_BYTES {
            return Self::error(413, "request body too large");
        }
        let value: Value = match serde_json::from_slice(&req.body) {
            Ok(value) => value,
            Err(_) => return Self::error(400, "invalid JSON body"),
        };
        let Some(approve) = value.get("approve").and_then(Value::as_bool) else {
            return Self::error(400, "missing boolean field 'approve'");
        };
        let known = self
            .backend
            .pending_approvals()
            .into_iter()
            .take(MAX_APPROVALS)
            .any(|approval| approval.id == id);
        if !known {
            return Self::error(404, "unknown approval id");
        }
        match self.backend.decide_approval(id, approve) {
            Ok(result) => {
                let result = truncate_with_marker(&result, self.config.max_reply_bytes);
                WebhookResponse::json_body(200, &serde_json::json!({ "result": result }))
            }
            Err(message) => {
                let message = truncate_with_marker(&message, self.config.max_reply_bytes);
                WebhookResponse::json_body(502, &serde_json::json!({ "error": message }))
            }
        }
    }

    fn handle_agents(&self) -> WebhookResponse {
        let agents: Vec<Value> = self
            .backend
            .agents()
            .into_iter()
            .take(MAX_AGENTS)
            .map(|agent| {
                serde_json::json!({
                    "id": truncate_with_marker(&agent.id, MAX_AGENT_ID_BYTES),
                    "name": truncate_with_marker(&agent.name, MAX_AGENT_NAME_BYTES),
                    "status": truncate_with_marker(&agent.status, MAX_AGENT_STATUS_BYTES),
                    "elapsed_secs": agent.elapsed_secs,
                    "turns": agent.turns,
                    "tool_calls": agent.tool_calls,
                    "last_tool": agent.last_tool.map(|tool| {
                        truncate_with_marker(&tool, MAX_AGENT_TOOL_BYTES)
                    }),
                    "terminal_reason": agent.terminal_reason.map(|reason| {
                        truncate_with_marker(&reason, MAX_AGENT_REASON_BYTES)
                    }),
                    "result_ref": agent.result_ref.map(|result_ref| {
                        truncate_with_marker(&result_ref, MAX_AGENT_RESULT_REF_BYTES)
                    }),
                    "role": truncate_with_marker(&agent.role, MAX_ROW_FIELD_BYTES),
                    "state": truncate_with_marker(&agent.state, MAX_ROW_FIELD_BYTES),
                    "detail": truncate_with_marker(&agent.detail, MAX_TOOL_DESCRIPTION_BYTES),
                })
            })
            .collect();
        WebhookResponse::json_body(200, &serde_json::json!({ "agents": agents }))
    }

    fn valid_agent_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= MAX_AGENT_ID_BYTES
            && id != "."
            && id != ".."
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }

    fn handle_agent_action(&self, id: &str, req: &WebhookRequest) -> WebhookResponse {
        if !Self::valid_agent_id(id) {
            return Self::error(400, "invalid agent id");
        }
        if req.body.len() > MAX_APPROVAL_BODY_BYTES {
            return Self::error(413, "request body too large");
        }
        let value: Value = match serde_json::from_slice(&req.body) {
            Ok(value) => value,
            Err(_) => return Self::error(400, "invalid JSON body"),
        };
        let Some(action) = value.get("action").and_then(Value::as_str) else {
            return Self::error(400, "missing string field 'action'");
        };
        if !matches!(action, "stop" | "steer" | "resume") {
            return Self::error(400, "action must be stop, steer or resume");
        }
        let message = value.get("message").and_then(Value::as_str);
        if let Some(message) = message {
            if message.len() > MAX_AGENT_MESSAGE_BYTES {
                return Self::error(413, "agent message too large");
            }
        }
        if action == "steer" && message.is_none_or(|text| text.trim().is_empty()) {
            return Self::error(400, "steer requires a non-empty message");
        }
        match self.backend.agent_action(id, action, message) {
            Ok(result) => {
                let result = truncate_with_marker(&result, self.config.max_reply_bytes);
                WebhookResponse::json_body(200, &serde_json::json!({ "result": result }))
            }
            Err(message) if message.contains("not found") => {
                Self::error(404, "unknown agent run id")
            }
            Err(message) => {
                let message = truncate_with_marker(&message, self.config.max_reply_bytes);
                WebhookResponse::json_body(502, &serde_json::json!({ "error": message }))
            }
        }
    }
}

impl WebhookHandler for WebUi {
    fn handle(&self, _req: &WebhookRequest) -> Result<u16, String> {
        // Routing is handled in `respond`; callers should not rely on this.
        Ok(404)
    }

    fn respond(&self, req: &WebhookRequest) -> WebhookResponse {
        let method = req.method.as_str();
        if method != "GET" && method != "POST" {
            return Self::error(405, "method not allowed");
        }
        let chat_path = self.chat_path();
        if req.path == self.config.path {
            if method == "GET" {
                return WebhookResponse::html(200, self.page_html());
            }
            return Self::error(405, "method not allowed");
        }
        if req.path == chat_path {
            if method == "POST" {
                return self.handle_chat(req);
            }
            return Self::error(405, "method not allowed");
        }
        if req.path == self.tools_path() {
            if method == "GET" {
                return self.handle_tools();
            }
            return Self::error(405, "method not allowed");
        }
        if req.path == self.approvals_path() {
            if method == "GET" {
                return self.handle_approvals();
            }
            return Self::error(405, "method not allowed");
        }
        let prefix = self.approval_decision_prefix();
        if let Some(id) = req.path.strip_prefix(&prefix) {
            if id.is_empty() {
                return Self::error(404, "not found");
            }
            if method == "POST" {
                return self.handle_decide(id, req);
            }
            return Self::error(405, "method not allowed");
        }
        let sessions_base = self.sessions_path();
        if let Some(page) = Self::page_param(&req.path, &sessions_base) {
            return match page {
                Ok(page) if method == "GET" => self.handle_sessions(page),
                Ok(_) => Self::error(405, "method not allowed"),
                Err(resp) => resp,
            };
        }
        if req.path == self.tasks_path() {
            if method == "GET" {
                return self.handle_tasks(0, DEFAULT_TASKS_PAGE_SIZE);
            }
            return Self::error(405, "method not allowed");
        }
        let tasks_prefix = self.tasks_page_prefix();
        if let Some(rest) = req.path.strip_prefix(&tasks_prefix) {
            if method != "GET" {
                return Self::error(405, "method not allowed");
            }
            let parts: Vec<&str> = rest.split('/').collect();
            if parts.is_empty() || parts.len() > 2 || parts[0].is_empty() {
                return Self::error(404, "not found");
            }
            let Ok(page) = parts[0].parse::<usize>() else {
                return Self::error(404, "not found");
            };
            if let Some(size_part) = parts.get(1) {
                let Ok(page_size) = size_part.parse::<usize>() else {
                    return Self::error(404, "not found");
                };
                return self.handle_tasks(page, page_size);
            }
            // Dashboard task rows are served when a backend exposes a
            // non-empty dashboard task list; otherwise the paged board runs.
            if !self.backend.tasks().is_empty() {
                if page == 0 {
                    return Self::error(400, "invalid page number");
                }
                return self.handle_dashboard_tasks(page);
            }
            return self.handle_tasks(page, DEFAULT_TASKS_PAGE_SIZE);
        }
        if req.path == self.agents_path() {
            if method == "GET" {
                return self.handle_agents();
            }
            return Self::error(405, "method not allowed");
        }
        let agent_prefix = self.agent_action_prefix();
        if let Some(id) = req.path.strip_prefix(&agent_prefix) {
            if id.is_empty() {
                return Self::error(404, "not found");
            }
            if method == "POST" {
                return self.handle_agent_action(id, req);
            }
            if method == "GET" && id.bytes().all(|b| b.is_ascii_digit()) {
                return match id.parse::<usize>() {
                    Ok(page) if page >= 1 => self.handle_agents_page(page),
                    _ => Self::error(400, "invalid page number"),
                };
            }
            return Self::error(405, "method not allowed");
        }
        if req.path == self.usage_path() {
            if method == "GET" {
                return self.handle_usage();
            }
            return Self::error(405, "method not allowed");
        }
        if req.path == self.capabilities_path() {
            if method == "GET" {
                return self.handle_capabilities();
            }
            return Self::error(405, "method not allowed");
        }
        if req.path == self.debug_local_path() {
            if method == "GET" {
                return self.handle_debug_local();
            }
            return Self::error(405, "method not allowed");
        }
        Self::error(404, "not found")
    }
}

/// Escape text for safe inclusion in HTML element content or a quoted
/// attribute value.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Truncate `text` to at most `max_bytes` bytes on a UTF-8 boundary, appending
/// a `[truncated]` marker when the text had to be cut.
pub fn truncate_with_marker(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const MARKER: &str = "\n[truncated]";
    if max_bytes <= MARKER.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let mut end = max_bytes - MARKER.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(MARKER);
    out
}

fn js_string(value: &str) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

fn render_page(config: &WebUiConfig) -> String {
    let base = &config.path;
    let title_html = escape_html(&config.title);
    let favicon_uri = FAVICON_DATA_URI;
    let chat_path_js = js_string(&format!("{base}api/chat"));
    let tools_path_js = js_string(&format!("{base}api/tools"));
    let approvals_path_js = js_string(&format!("{base}api/approvals"));
    let sessions_path_js = js_string(&format!("{base}api/sessions"));
    let tasks_path_js = js_string(&format!("{base}api/tasks"));
    let agents_path_js = js_string(&format!("{base}api/agents"));
    let usage_path_js = js_string(&format!("{base}api/usage"));
    let capabilities_path_js = js_string(&format!("{base}api/capabilities"));
    let debug_path_js = js_string(&format!("{base}api/debug/local"));
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title_html}</title>
<link rel="icon" type="image/svg+xml" href="{favicon_uri}">
<style>
*{{box-sizing:border-box}}
body{{margin:0;font-family:system-ui,-apple-system,"Segoe UI",sans-serif;background:#0f1115;color:#e6e8ee;display:flex;flex-direction:column;min-height:100vh}}
header{{display:flex;align-items:center;gap:.55rem;padding:.75rem 1rem;border-bottom:1px solid #262b36;font-weight:600}}
header svg{{flex:none;width:1.75rem;height:1.75rem}}
header h1{{margin:0;font-size:1.05rem}}
#panels{{display:flex;gap:.75rem;padding:.75rem 1rem;border-bottom:1px solid #262b36;flex-wrap:wrap}}
.panel{{flex:1 1 16rem;min-width:14rem;background:#151922;border:1px solid #262b36;border-radius:.5rem;padding:.5rem .75rem}}
.panel h2{{margin:.1rem 0 .4rem;font-size:.8rem;text-transform:uppercase;letter-spacing:.05em;color:#9aa3b2}}
.panel ul{{list-style:none;margin:0;padding:0;display:flex;flex-direction:column;gap:.35rem;max-height:10rem;overflow-y:auto}}
.panel li{{font-size:.8rem;line-height:1.35;word-wrap:break-word}}
.panel .empty{{color:#7c8594}}
.tool-name{{font-weight:600}}
.tool-desc{{color:#9aa3b2}}
.approval{{display:flex;flex-direction:column;gap:.3rem}}
.approval .actions{{display:flex;gap:.35rem}}
.approval button{{padding:.25rem .6rem;border:0;border-radius:.35rem;font:inherit;font-size:.75rem;cursor:pointer;color:#fff}}
.approve{{background:#1f7a4d}}
.deny{{background:#8a2f2f}}
.pager{{display:flex;align-items:center;gap:.4rem;margin-top:.4rem;font-size:.75rem}}
.pager button{{padding:.2rem .55rem;border:0;border-radius:.35rem;background:#2b3345;color:inherit;font:inherit;cursor:pointer}}
.pager button:disabled{{opacity:.4;cursor:default}}
.panel .hint{{font-size:.7rem;color:#9aa3b2;margin:.35rem 0}}
.panel pre{{max-height:9rem;overflow:auto;margin:.35rem 0 0;padding:.4rem;background:#0f1115;border:1px solid #262b36;border-radius:.35rem;font-size:.7rem;white-space:pre-wrap}}
.cap-disabled{{color:#f3b4b4}}
#log{{flex:1;overflow-y:auto;padding:1rem;display:flex;flex-direction:column;gap:.6rem}}
.msg{{max-width:80%;padding:.55rem .75rem;border-radius:.6rem;white-space:pre-wrap;word-wrap:break-word;line-height:1.4}}
.msg.user{{align-self:flex-end;background:#2b5cd9;color:#fff}}
.msg.bot{{align-self:flex-start;background:#1c2029;border:1px solid #2a3040}}
.msg.error{{align-self:flex-start;background:#3a1d1d;border:1px solid #6b2b2b;color:#f3b4b4}}
#composer{{display:flex;gap:.5rem;padding:.75rem 1rem;border-top:1px solid #262b36}}
#prompt{{flex:1;resize:vertical;min-height:2.4rem;max-height:10rem;padding:.55rem .7rem;border-radius:.5rem;border:1px solid #2a3040;background:#151922;color:inherit;font:inherit}}
#send{{padding:.55rem 1rem;border:0;border-radius:.5rem;background:#2b5cd9;color:#fff;font:inherit;cursor:pointer}}
#send:disabled{{opacity:.5;cursor:default}}
</style>
</head>
<body>
<header><svg viewBox="0 0 32 32" width="28" height="28" shape-rendering="crispEdges" aria-hidden="true" focusable="false"><path fill="#361B26" d="M19 1h4v1H19zM17 2h2v1H17zM23 2h1v1H23zM16 3h1v1H16zM23 3h1v1H23zM15 4h1v1H15zM20 4h3v1H20zM15 5h1v1H15zM19 5h1v1H19zM14 6h7v1H14zM12 7h2v1H12zM21 7h2v1H21zM11 8h1v1H11zM23 8h1v1H23zM10 9h1v1H10zM24 9h1v1H24zM9 10h1v1H9zM25 10h1v1H25zM9 11h1v1H9zM25 11h1v1H25zM9 12h1v1H9zM25 12h1v1H25zM9 13h1v1H9zM25 13h1v1H25zM9 14h1v1H9zM25 14h1v1H25zM9 15h1v1H9zM24 15h1v1H24zM9 16h1v1H9zM24 16h1v1H24zM8 17h1v1H8zM23 17h1v1H23zM8 18h1v1H8zM23 18h1v1H23zM7 19h1v1H7zM22 19h1v1H22zM6 20h1v1H6zM21 20h1v1H21zM5 21h1v1H5zM20 21h1v1H20zM4 22h1v1H4zM19 22h1v1H19zM3 23h1v1H3zM17 23h2v1H17zM2 24h1v1H2zM14 24h3v1H14zM2 25h1v1H2zM11 25h3v1H11zM2 26h1v1H2zM7 26h4v1H7zM3 27h4v1H3z" /><path fill="#176341" d="M19 2h1v1H19zM17 3h1v1H17zM16 4h1v1H16zM16 5h1v1H16zM15 7h5v1H15z" /><path fill="#319A57" d="M20 2h3v1H20zM18 3h1v1H18zM22 3h1v1H22zM17 4h1v1H17zM19 4h1v1H19zM17 5h2v1H17zM17 8h2v1H17z" /><path fill="#83D66B" d="M19 3h3v1H19zM18 4h1v1H18z" /><path fill="#EF4136" d="M14 7h1v1H14zM12 8h2v1H12zM19 8h2v1H19zM11 9h2v1H11zM16 9h6v1H16zM10 10h2v1H10zM15 10h8v1H15zM11 11h1v1H11zM15 11h8v1H15zM11 12h1v1H11zM13 12h10v1H13zM11 13h1v1H11zM13 13h10v1H13zM11 14h12v1H11zM11 15h11v1H11zM11 16h11v1H11zM10 17h11v1H10zM10 18h11v1H10zM9 19h11v1H9zM8 20h11v1H8zM7 21h9v1H7zM6 22h2v1H6zM9 22h6v1H9zM5 23h2v1H5zM8 23h5v1H8zM4 24h1v1H4zM7 24h3v1H7zM5 25h2v1H5z" /><path fill="#B52532" d="M20 7h1v1H20zM21 8h2v1H21zM22 9h2v1H22zM23 10h2v1H23zM23 11h2v1H23zM23 12h2v1H23zM23 13h2v1H23zM23 14h2v1H23zM22 15h2v1H22zM22 16h2v1H22zM21 17h2v1H21zM21 18h2v1H21zM20 19h2v1H20zM19 20h2v1H19zM16 21h4v1H16zM15 22h4v1H15zM13 23h4v1H13zM10 24h4v1H10zM7 25h4v1H7zM3 26h4v1H3z" /><path fill="#FF8261" d="M14 8h3v1H14zM13 9h3v1H13zM12 10h1v1H12zM14 10h1v1H14zM13 11h2v1H13zM8 22h1v1H8zM7 23h1v1H7zM5 24h2v1H5zM4 25h1v1H4z" /><path fill="#FFA58A" d="M13 10h1v1H13zM12 11h1v1H12zM12 12h1v1H12zM12 13h1v1H12z" /><path fill="#D92F34" d="M10 11h1v1H10zM10 12h1v1H10zM10 13h1v1H10zM10 14h1v1H10zM10 15h1v1H10zM10 16h1v1H10zM9 17h1v1H9zM9 18h1v1H9zM8 19h1v1H8zM7 20h1v1H7zM6 21h1v1H6zM5 22h1v1H5zM4 23h1v1H4zM3 24h1v1H3zM3 25h1v1H3z" /></svg><h1>{title_html}</h1></header>
<section id="panels">
<div class="panel" id="tools-panel">
<h2>Tools</h2>
<ul id="tools"><li class="empty">Loading...</li></ul>
</div>
<div class="panel" id="approvals-panel">
<h2>Approvals</h2>
<ul id="approvals"><li class="empty">No pending approvals</li></ul>
</div>
<div class="panel" id="agents-panel">
<h2>Agents</h2>
<ul id="agents"><li class="empty">No child agents</li></ul>
</div>
<div class="panel" id="sessions-panel">
<h2>Sessions</h2>
<ul id="sessions" aria-live="polite"><li class="empty">Loading...</li></ul>
<div class="pager"><button id="sessions-prev">Prev</button><span id="sessions-page">Page 1</span><button id="sessions-next" aria-label="Next sessions page">Next</button></div>
</div>
<div class="panel" id="tasks-panel">
<h2>Tasks</h2>
<ul id="tasks" aria-live="polite"><li class="empty">Loading...</li></ul>
<div class="pager"><button id="tasks-prev" disabled>Prev</button><button id="tasks-next" disabled>Next</button></div>
</div>
<div class="panel" id="usage-panel">
<h2>Usage</h2>
<p id="usage" class="empty">Loading...</p>
</div>
<div class="panel" id="capabilities-panel">
<h2>Capabilities</h2>
<ul id="capabilities"><li class="empty">Loading...</li></ul>
</div>
<div class="panel" id="diagnostics-panel">
<h2>Local diagnostics</h2>
<button id="debug-btn">Show /debug local</button>
<p class="hint" id="debug-hint">Never uploaded automatically.</p>
<pre id="debug-out" hidden></pre>
</div>
</section>
<main id="log" aria-live="polite"></main>
<form id="composer">
<textarea id="prompt" rows="2" placeholder="Message..." autocomplete="off"></textarea>
<button id="send" type="submit">Send</button>
</form>
<script>
(function () {{
  'use strict';
  var API = {chat_path_js};
  var TOOLS_API = {tools_path_js};
  var APPROVALS_API = {approvals_path_js};
  var AGENTS_API = {agents_path_js};
  var SESSIONS_API = {sessions_path_js};
  var TASKS_API = {tasks_path_js};
  var USAGE_API = {usage_path_js};
  var CAPABILITIES_API = {capabilities_path_js};
  var DEBUG_API = {debug_path_js};
  var PAGE_MS = 5000;
  var pages = {{ sessions: 1, tasks: 1 }};
  var SECRET = new URLSearchParams(location.search).get('secret') || '';
  var MAX_HISTORY = 50;
  var POLL_MS = 2000;
  var log = document.getElementById('log');
  var form = document.getElementById('composer');
  var input = document.getElementById('prompt');
  var send = document.getElementById('send');
  var toolsList = document.getElementById('tools');
  var approvalsList = document.getElementById('approvals');
  var agentsList = document.getElementById('agents');
  var tasksList = document.getElementById('tasks');
  var tasksPrev = document.getElementById('tasks-prev');
  var tasksNext = document.getElementById('tasks-next');
  var tasksPage = 0;
  var tasksTotal = 0;
  var TASKS_PAGE_SIZE = 10;

  function esc(text) {{
    return String(text).replace(/[&<>"']/g, function (ch) {{
      return {{ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }}[ch];
    }});
  }}

  function add(role, text) {{
    while (log.children.length >= MAX_HISTORY) {{
      log.removeChild(log.firstChild);
    }}
    var item = document.createElement('div');
    item.className = 'msg ' + role;
    item.innerHTML = esc(text).replace(/\n/g, '<br>');
    log.appendChild(item);
    log.scrollTop = log.scrollHeight;
  }}

  function getJSON(url) {{
    return fetch(url, {{ headers: {{ 'x-pico-secret': SECRET }} }}).then(function (r) {{
      return r.json();
    }});
  }}

  function renderTools(data) {{
    var items = (data && Array.isArray(data.tools)) ? data.tools : [];
    toolsList.textContent = '';
    if (!items.length) {{
      var empty = document.createElement('li');
      empty.className = 'empty';
      empty.textContent = 'No tools';
      toolsList.appendChild(empty);
      return;
    }}
    items.forEach(function (tool) {{
      var li = document.createElement('li');
      var name = document.createElement('span');
      name.className = 'tool-name';
      name.textContent = String(tool && tool.name !== undefined ? tool.name : '');
      var desc = document.createElement('div');
      desc.className = 'tool-desc';
      desc.textContent = String(tool && tool.description !== undefined ? tool.description : '');
      li.appendChild(name);
      li.appendChild(desc);
      toolsList.appendChild(li);
    }});
  }}

  function decide(id, approve) {{
    fetch(APPROVALS_API + '/' + encodeURIComponent(id), {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/json', 'x-pico-secret': SECRET }},
      body: JSON.stringify({{ approve: approve }})
    }}).then(function (r) {{
      return r.json().catch(function () {{ return {{ error: 'HTTP ' + r.status }}; }});
    }}).then(function (data) {{
      if (!data || typeof data.result !== 'string') {{
        add('error', (data && data.error) ? String(data.error) : 'Approval failed');
      }}
      refreshApprovals();
    }}).catch(function () {{ add('error', 'Network error'); }});
  }}

  function renderApprovals(data) {{
    var items = (data && Array.isArray(data.approvals)) ? data.approvals : [];
    approvalsList.textContent = '';
    if (!items.length) {{
      var empty = document.createElement('li');
      empty.className = 'empty';
      empty.textContent = 'No pending approvals';
      approvalsList.appendChild(empty);
      return;
    }}
    items.forEach(function (approval) {{
      var id = String(approval && approval.id !== undefined ? approval.id : '');
      var li = document.createElement('li');
      li.className = 'approval';
      var summary = document.createElement('div');
      summary.textContent = String(approval && approval.summary !== undefined ? approval.summary : '');
      var actions = document.createElement('div');
      actions.className = 'actions';
      var yes = document.createElement('button');
      yes.type = 'button';
      yes.className = 'approve';
      yes.textContent = 'Approve';
      yes.addEventListener('click', function () {{ decide(id, true); }});
      var no = document.createElement('button');
      no.type = 'button';
      no.className = 'deny';
      no.textContent = 'Deny';
      no.addEventListener('click', function () {{ decide(id, false); }});
      actions.appendChild(yes);
      actions.appendChild(no);
      li.appendChild(summary);
      li.appendChild(actions);
      approvalsList.appendChild(li);
    }});
  }}

  function refreshApprovals() {{
    return getJSON(APPROVALS_API).then(renderApprovals).catch(function () {{
      approvalsList.textContent = '';
      var err = document.createElement('li');
      err.className = 'empty';
      err.textContent = 'Approvals unavailable';
      approvalsList.appendChild(err);
    }});
  }}

  function agentAction(id, action, message) {{
    var body = {{ action: action }};
    if (message !== undefined) {{ body.message = message; }}
    fetch(AGENTS_API + '/' + encodeURIComponent(id), {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/json', 'x-pico-secret': SECRET }},
      body: JSON.stringify(body)
    }}).then(function (r) {{
      return r.json().catch(function () {{ return {{ error: 'HTTP ' + r.status }}; }});
    }}).then(function (data) {{
      if (!data || typeof data.result !== 'string') {{
        add('error', (data && data.error) ? String(data.error) : 'Agent action failed');
      }}
      refreshAgents();
    }}).catch(function () {{ add('error', 'Network error'); }});
  }}

  function renderAgents(data) {{
    var items = (data && Array.isArray(data.agents)) ? data.agents : [];
    agentsList.textContent = '';
    if (!items.length) {{
      var empty = document.createElement('li');
      empty.className = 'empty';
      empty.textContent = 'No child agents';
      agentsList.appendChild(empty);
      return;
    }}
    items.forEach(function (agent) {{
      var id = String(agent && agent.id !== undefined ? agent.id : '');
      var li = document.createElement('li');
      li.className = 'approval';
      var summary = document.createElement('div');
      summary.textContent = String(agent && agent.name !== undefined ? agent.name : '') + ' ' +
        String(agent && agent.status !== undefined ? agent.status : '') + ' ' +
        String(agent && agent.elapsed_secs !== undefined ? agent.elapsed_secs : 0) + 's';
      var actions = document.createElement('div');
      actions.className = 'actions';
      var stop = document.createElement('button');
      stop.type = 'button';
      stop.className = 'deny';
      stop.textContent = 'Stop';
      stop.addEventListener('click', function () {{ agentAction(id, 'stop'); }});
      var steer = document.createElement('button');
      steer.type = 'button';
      steer.className = 'approve';
      steer.textContent = 'Steer';
      steer.addEventListener('click', function () {{
        var msg = window.prompt('Steer message');
        if (msg && msg.trim()) {{ agentAction(id, 'steer', msg); }}
      }});
      var resume = document.createElement('button');
      resume.type = 'button';
      resume.className = 'approve';
      resume.textContent = 'Resume';
      resume.addEventListener('click', function () {{ agentAction(id, 'resume'); }});
      actions.appendChild(stop);
      actions.appendChild(steer);
      actions.appendChild(resume);
      li.appendChild(summary);
      li.appendChild(actions);
      agentsList.appendChild(li);
    }});
  }}

  function refreshAgents() {{
    return getJSON(AGENTS_API).then(renderAgents).catch(function () {{
      agentsList.textContent = '';
      var err = document.createElement('li');
      err.className = 'empty';
      err.textContent = 'Agents unavailable';
      agentsList.appendChild(err);
    }});
  }}

  function renderTasks(data) {{
    var items = (data && Array.isArray(data.tasks)) ? data.tasks : [];
    tasksTotal = (data && typeof data.total === 'number') ? data.total : items.length;
    tasksPage = (data && typeof data.page === 'number') ? data.page : tasksPage;
    tasksList.textContent = '';
    if (!items.length) {{
      var empty = document.createElement('li');
      empty.className = 'empty';
      empty.textContent = 'No tasks or workflows';
      tasksList.appendChild(empty);
    }}
    items.forEach(function (item) {{
      var li = document.createElement('li');
      var head = document.createElement('span');
      head.className = 'tool-name';
      head.textContent = String(item && item.kind !== undefined ? item.kind : '') + ': ' +
        String(item && item.id !== undefined ? item.id : '') + ' [' +
        String(item && item.status !== undefined ? item.status : '') + ']';
      var body = document.createElement('div');
      body.className = 'tool-desc';
      body.textContent = String(item && item.title !== undefined ? item.title : '') +
        (item && item.detail && item.detail !== '-' ? ' - ' + String(item.detail) : '');
      li.appendChild(head);
      li.appendChild(body);
      tasksList.appendChild(li);
    }});
    tasksPrev.disabled = tasksPage <= 0;
    tasksNext.disabled = (tasksPage + 1) * TASKS_PAGE_SIZE >= tasksTotal;
  }}

  function refreshTasks() {{
    return getJSON(TASKS_API + '/' + tasksPage + '/' + TASKS_PAGE_SIZE)
      .then(renderTasks)
      .catch(function () {{
        tasksList.textContent = '';
        var err = document.createElement('li');
        err.className = 'empty';
        err.textContent = 'Tasks unavailable';
        tasksList.appendChild(err);
      }});
  }}


  function rows(listId, items, emptyText, label) {{
    var list = document.getElementById(listId);
    list.textContent = '';
    if (!items || !items.length) {{
      var empty = document.createElement('li');
      empty.className = 'empty';
      empty.textContent = emptyText;
      list.appendChild(empty);
      return;
    }}
    items.forEach(function (item) {{
      var li = document.createElement('li');
      li.textContent = label(item);
      list.appendChild(li);
    }});
  }}

  function loadPage(kind, api, listId, prevId, nextId, labelId, emptyText, label) {{
    getJSON(api + '/' + pages[kind]).then(function (data) {{
      var items = (data && Array.isArray(data[kind])) ? data[kind] : [];
      rows(listId, items, emptyText, label);
      if (data && data.page) {{ pages[kind] = data.page; }}
      document.getElementById(prevId).disabled = pages[kind] <= 1;
      document.getElementById(nextId).disabled = !(data && data.has_more);
      document.getElementById(labelId).textContent =
        'Page ' + pages[kind] + ' of ' + (data && data.pages ? data.pages : 0);
    }}).catch(function () {{
      rows(listId, [], 'Unavailable', function () {{ return ''; }});
    }});
  }}

  function loadSessions() {{
    loadPage('sessions', SESSIONS_API, 'sessions', 'sessions-prev', 'sessions-next',
      'sessions-page', 'No sessions', function (s) {{ return s.id + ' — ' + s.summary; }});
  }}

  function renderDash() {{
    getJSON(USAGE_API).then(function (data) {{
      var u = (data && data.usage) || {{}};
      var p = document.getElementById('usage');
      p.className = '';
      p.textContent = 'turns=' + (u.turns || 0) + ' input_tokens=' + (u.input_tokens || 0) +
        ' output_tokens=' + (u.output_tokens || 0) + ' — ' + (u.detail || '');
    }}).catch(function () {{
      var p = document.getElementById('usage');
      p.className = 'empty';
      p.textContent = 'Usage unavailable';
    }});
    getJSON(CAPABILITIES_API).then(function (data) {{
      var list = document.getElementById('capabilities');
      list.textContent = '';
      var items = (data && Array.isArray(data.capabilities)) ? data.capabilities : [];
      if (!items.length) {{
        var empty = document.createElement('li');
        empty.className = 'empty';
        empty.textContent = 'No capability data';
        list.appendChild(empty);
        return;
      }}
      items.forEach(function (c) {{
        var li = document.createElement('li');
        if (!c.enabled) {{ li.className = 'cap-disabled'; }}
        li.textContent = c.name + ': ' + (c.enabled ? 'enabled' : 'disabled') + ' — ' + c.detail;
        list.appendChild(li);
      }});
    }}).catch(function () {{ rows('capabilities', [], 'Capabilities unavailable', function () {{ return ''; }}); }});
  }}

  document.getElementById('sessions-prev').addEventListener('click', function () {{
    if (pages.sessions > 1) {{ pages.sessions -= 1; loadSessions(); }}
  }});
  document.getElementById('sessions-next').addEventListener('click', function () {{
    pages.sessions += 1; loadSessions();
  }});
  document.getElementById('debug-btn').addEventListener('click', function () {{
    var out = document.getElementById('debug-out');
    getJSON(DEBUG_API).then(function (data) {{
      out.hidden = false;
      out.textContent = ((data && data.diagnostics) ? String(data.diagnostics) : 'No diagnostics') +
        '\n\n' + ((data && data.notice) ? String(data.notice) : '');
    }}).catch(function () {{
      out.hidden = false;
      out.textContent = 'Local diagnostics unavailable';
    }});
  }});

  getJSON(TOOLS_API).then(renderTools).catch(function () {{
    toolsList.textContent = '';
    var err = document.createElement('li');
    err.className = 'empty';
    err.textContent = 'Tools unavailable';
    toolsList.appendChild(err);
  }});
  refreshApprovals();
  refreshAgents();
  setInterval(refreshApprovals, POLL_MS);
  setInterval(refreshAgents, POLL_MS);
  refreshTasks();
  setInterval(refreshTasks, POLL_MS * 3);
  tasksPrev.addEventListener('click', function () {{
    if (tasksPage > 0) {{ tasksPage -= 1; refreshTasks(); }}
  }});
  tasksNext.addEventListener('click', function () {{
    if ((tasksPage + 1) * TASKS_PAGE_SIZE < tasksTotal) {{ tasksPage += 1; refreshTasks(); }}
  }});
  loadSessions();
  renderDash();
  setInterval(renderDash, PAGE_MS);

  form.addEventListener('submit', function (event) {{
    event.preventDefault();
    var prompt = input.value.trim();
    if (!prompt) {{ return; }}
    add('user', prompt);
    input.value = '';
    send.disabled = true;
    fetch(API, {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/json', 'x-pico-secret': SECRET }},
      body: JSON.stringify({{ prompt: prompt }})
    }}).then(function (response) {{
      return response.json().catch(function () {{
        return {{ error: 'HTTP ' + response.status }};
      }});
    }}).then(function (data) {{
      if (data && typeof data.reply === 'string') {{
        add('bot', data.reply);
      }} else {{
        add('error', (data && data.error) ? String(data.error) : 'Request failed');
      }}
    }}).catch(function () {{
      add('error', 'Network error');
    }}).then(function () {{
      send.disabled = false;
      input.focus();
    }});
  }});
}})();
</script>
</body>
</html>
"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeBackend {
        reply: Result<String, String>,
        seen: Mutex<Vec<String>>,
    }

    impl FakeBackend {
        fn ok(text: &str) -> Self {
            Self {
                reply: Ok(text.to_owned()),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn err(message: &str) -> Self {
            Self {
                reply: Err(message.to_owned()),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn prompts(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl WebChatBackend for FakeBackend {
        fn reply(&self, prompt: &str) -> Result<String, String> {
            self.seen.lock().unwrap().push(prompt.to_owned());
            self.reply.clone()
        }
    }

    fn ui_with(backend: FakeBackend, config: WebUiConfig) -> WebUi {
        WebUi::new(config, Arc::new(backend))
    }

    fn request(method: &str, path: &str, body: &[u8]) -> WebhookRequest {
        WebhookRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            headers: Vec::new(),
            body: body.to_vec(),
        }
    }

    fn json(response: &WebhookResponse) -> Value {
        serde_json::from_slice(&response.body).unwrap()
    }

    #[test]
    fn config_defaults_and_secret_debug_redaction() {
        let config = WebUiConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.bind, "127.0.0.1:8790");
        assert_eq!(config.path, "/");
        assert_eq!(config.secret, "");
        assert_eq!(config.title, "PicoChili");
        assert_eq!(config.max_prompt_bytes, 4096);
        assert_eq!(config.max_reply_bytes, 32768);

        let with_secret = WebUiConfig {
            secret: "hide-me".to_owned(),
            ..WebUiConfig::default()
        };
        let text = format!("{with_secret:?}");
        assert!(!text.contains("hide-me"));
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn html_contains_title_and_has_no_external_references() {
        let config = WebUiConfig {
            title: "My <Chat>".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("hi"), config);
        let html = ui.page_html();

        assert!(html.contains("<title>My &lt;Chat&gt;</title>"));
        assert!(html.contains("<h1>My &lt;Chat&gt;</h1>"));
        assert!(html.contains("<!doctype html>"));
        assert!(html.contains(&format!(
            "<link rel=\"icon\" type=\"image/svg+xml\" href=\"{FAVICON_DATA_URI}\">"
        )));
        assert!(html.contains("<header><svg viewBox=\"0 0 32 32\""));
        assert_eq!(html.matches("<link").count(), 1);
        assert!(html.len() < MAX_PAGE_BYTES, "page is {} bytes", html.len());

        for forbidden in [
            "http://",
            "https://",
            "//cdn",
            "<script src",
            "@import",
            "url(",
        ] {
            assert!(
                !html.contains(forbidden),
                "page must not contain {forbidden:?}"
            );
        }

        // The page keeps the secret in a JS variable and posts to the chat API
        // with the x-pico-secret header.
        assert!(html.contains("var SECRET = new URLSearchParams(location.search).get('secret')"));
        assert!(html.contains("var API = \"/api/chat\""));
        assert!(html.contains("'x-pico-secret': SECRET"));
        assert!(html.contains("MAX_HISTORY = 50"));
        assert!(html.contains("function esc("));
    }

    #[test]
    fn html_embeds_picochili_brand_and_default_title() {
        const {
            assert!(MAX_PAGE_BYTES <= 32 * 1024, "hard cap is 32 KiB");
        }
        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let html = ui.page_html();

        assert!(html.contains("<title>PicoChili</title>"));
        assert!(
            html.contains("<link rel=\"icon\" type=\"image/svg+xml\" href=\"data:image/svg+xml,")
        );
        assert!(html.contains("<header><svg viewBox=\"0 0 32 32\""));
        assert!(html.contains("fill=\"#EF4136\""));
        assert!(html.contains("fill=\"#319A57\""));
        assert!(html.contains("shape-rendering=\"crispEdges\""));
        assert_eq!(html.matches("<link").count(), 1);
        assert!(html.len() < MAX_PAGE_BYTES, "page is {} bytes", html.len());
        assert!(html.len() < 32 * 1024, "page is {} bytes", html.len());
    }

    #[test]
    fn html_escapes_malicious_title() {
        let config = WebUiConfig {
            title: "<script>alert(1)</script>".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("hi"), config);
        let html = ui.page_html();
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[test]
    fn escape_html_covers_all_special_characters() {
        assert_eq!(
            escape_html("a & b < c > d \" e ' f"),
            "a &amp; b &lt; c &gt; d &quot; e &#39; f"
        );
        assert_eq!(escape_html("plain"), "plain");
        assert_eq!(escape_html(""), "");
    }

    #[test]
    fn get_path_serves_html() {
        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let resp = ui.respond(&request("GET", "/", &[]));
        assert_eq!(resp.status, 200);
        assert!(resp.content_type.starts_with("text/html"));
        assert_eq!(resp.body, ui.page_html().into_bytes());
    }

    #[test]
    fn post_chat_returns_reply_and_passes_prompt_to_backend() {
        let backend = Arc::new(FakeBackend::ok("hello back"));
        let ui = WebUi::new(WebUiConfig::default(), backend.clone());
        let resp = ui.respond(&request("POST", "/api/chat", br#"{"prompt":"hello"}"#));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(json(&resp)["reply"], "hello back");
        assert_eq!(backend.prompts(), vec!["hello".to_owned()]);
    }

    #[test]
    fn chat_path_follows_configured_mount_path() {
        let config = WebUiConfig {
            path: "/ui/".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("ok"), config);
        assert_eq!(ui.chat_path(), "/ui/api/chat");
        let resp = ui.respond(&request("GET", "/ui/", &[]));
        assert_eq!(resp.status, 200);
        let resp = ui.respond(&request("POST", "/ui/api/chat", br#"{"prompt":"x"}"#));
        assert_eq!(resp.status, 200);
        let resp = ui.respond(&request("POST", "/ui/", br#"{"prompt":"x"}"#));
        assert_eq!(resp.status, 405);
    }

    #[test]
    fn bad_json_and_empty_prompt_get_400() {
        let backend = Arc::new(FakeBackend::ok("never"));
        let ui = WebUi::new(WebUiConfig::default(), backend.clone());
        for body in [
            &b"not json"[..],
            &b"[]"[..],
            &b"{}"[..],
            &br#"{"prompt":7}"#[..],
            &br#"{"prompt":"   "}"#[..],
            &br#"{"prompt":""}"#[..],
            &b""[..],
        ] {
            let resp = ui.respond(&request("POST", "/api/chat", body));
            assert_eq!(
                resp.status,
                400,
                "body: {:?}",
                String::from_utf8_lossy(body)
            );
            assert!(json(&resp).get("error").is_some());
        }
        assert!(backend.prompts().is_empty());
    }

    #[test]
    fn oversized_prompt_gets_413_without_calling_backend() {
        let backend = Arc::new(FakeBackend::ok("never"));
        let config = WebUiConfig {
            max_prompt_bytes: 8,
            ..WebUiConfig::default()
        };
        let ui = WebUi::new(config, backend.clone());

        let body = serde_json::json!({ "prompt": "123456789" }).to_string();
        let resp = ui.respond(&request("POST", "/api/chat", body.as_bytes()));
        assert_eq!(resp.status, 413);
        assert!(json(&resp).get("error").is_some());

        // Exactly at the limit is accepted.
        let body = serde_json::json!({ "prompt": "12345678" }).to_string();
        let resp = ui.respond(&request("POST", "/api/chat", body.as_bytes()));
        assert_eq!(resp.status, 200);
        assert!(backend.prompts().is_empty() || backend.prompts().len() == 1);
    }

    #[test]
    fn backend_error_becomes_502_json() {
        let ui = ui_with(
            FakeBackend::err("upstream exploded"),
            WebUiConfig::default(),
        );
        let resp = ui.respond(&request("POST", "/api/chat", br#"{"prompt":"hi"}"#));
        assert_eq!(resp.status, 502);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(json(&resp)["error"], "upstream exploded");
    }

    #[test]
    fn unknown_paths_get_404_and_bad_methods_get_405() {
        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let resp = ui.respond(&request("GET", "/nope", &[]));
        assert_eq!(resp.status, 404);
        let resp = ui.respond(&request("POST", "/nope", &[]));
        assert_eq!(resp.status, 404);
        let resp = ui.respond(&request("DELETE", "/", &[]));
        assert_eq!(resp.status, 405);
        let resp = ui.respond(&request("PUT", "/api/chat", &[]));
        assert_eq!(resp.status, 405);
        let resp = ui.respond(&request("POST", "/", br#"{"prompt":"x"}"#));
        assert_eq!(resp.status, 405);
        let resp = ui.respond(&request("GET", "/api/chat", &[]));
        assert_eq!(resp.status, 405);
    }

    #[test]
    fn long_reply_is_truncated_with_marker_within_cap() {
        let config = WebUiConfig {
            max_reply_bytes: 32,
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok(&"a".repeat(1000)), config);
        let resp = ui.respond(&request("POST", "/api/chat", br#"{"prompt":"hi"}"#));
        assert_eq!(resp.status, 200);
        let reply = json(&resp)["reply"].as_str().unwrap().to_owned();
        assert!(reply.len() <= 32, "reply len {}", reply.len());
        assert!(reply.ends_with("[truncated]"));
        assert!(reply.starts_with("aaaa"));
    }

    #[test]
    fn truncate_helper_respects_utf8_boundaries() {
        assert_eq!(truncate_with_marker("short", 10), "short");
        let text = "é".repeat(40);
        let cut = truncate_with_marker(&text, 33);
        assert!(cut.len() <= 33);
        assert!(cut.ends_with("[truncated]"));
        assert!(std::str::from_utf8(cut.as_bytes()).is_ok());
        let tiny = truncate_with_marker(&text, 3);
        assert!(tiny.len() <= 3);
        assert!(std::str::from_utf8(tiny.as_bytes()).is_ok());
    }

    #[test]
    fn long_error_is_bounded_too() {
        let config = WebUiConfig {
            max_reply_bytes: 32,
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::err(&"e".repeat(1000)), config);
        let resp = ui.respond(&request("POST", "/api/chat", br#"{"prompt":"hi"}"#));
        assert_eq!(resp.status, 502);
        let message = json(&resp)["error"].as_str().unwrap().to_owned();
        assert!(message.len() <= 32);
        assert!(message.ends_with("[truncated]"));
    }

    #[test]
    fn webhook_config_matches_ui_config() {
        let config = WebUiConfig {
            bind: "127.0.0.1:9999".to_owned(),
            path: "/chat".to_owned(),
            secret: "s".to_owned(),
            max_prompt_bytes: 2048,
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("hi"), config);
        let hook = ui.webhook_config();
        assert_eq!(hook.bind, "127.0.0.1:9999");
        assert_eq!(hook.path, "/chat");
        assert_eq!(hook.secret, "s");
        assert!(hook.max_body >= 2048);
    }

    struct PanelBackend {
        tools: Vec<WebToolInfo>,
        approvals: Vec<WebApproval>,
        decisions: Mutex<Vec<(String, bool)>>,
        result: Result<String, String>,
    }

    impl PanelBackend {
        fn new() -> Self {
            Self {
                tools: Vec::new(),
                approvals: Vec::new(),
                decisions: Mutex::new(Vec::new()),
                result: Ok("done".to_owned()),
            }
        }

        fn decisions(&self) -> Vec<(String, bool)> {
            self.decisions.lock().unwrap().clone()
        }
    }

    impl WebChatBackend for PanelBackend {
        fn reply(&self, _prompt: &str) -> Result<String, String> {
            Ok("ok".to_owned())
        }

        fn tools(&self) -> Vec<WebToolInfo> {
            self.tools.clone()
        }

        fn pending_approvals(&self) -> Vec<WebApproval> {
            self.approvals.clone()
        }

        fn decide_approval(&self, id: &str, approve: bool) -> Result<String, String> {
            self.decisions
                .lock()
                .unwrap()
                .push((id.to_owned(), approve));
            self.result.clone()
        }
    }

    #[test]
    fn backend_defaults_report_no_tools_approvals_or_support() {
        let backend = FakeBackend::ok("hi");
        assert!(backend.tools().is_empty());
        assert!(backend.pending_approvals().is_empty());
        assert!(backend.decide_approval("id", true).is_err());

        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let resp = ui.respond(&request("GET", "/api/tools", &[]));
        assert_eq!(resp.status, 200);
        assert_eq!(json(&resp), serde_json::json!({ "tools": [] }));

        let resp = ui.respond(&request("GET", "/api/approvals", &[]));
        assert_eq!(resp.status, 200);
        assert_eq!(json(&resp), serde_json::json!({ "approvals": [] }));

        // Unknown id is rejected with 404 before touching the default backend.
        let resp = ui.respond(&request(
            "POST",
            "/api/approvals/abc",
            br#"{"approve":true}"#,
        ));
        assert_eq!(resp.status, 404);
        assert!(json(&resp).get("error").is_some());
    }

    #[test]
    fn tools_endpoint_returns_shaped_and_capped_list() {
        let mut backend = PanelBackend::new();
        backend.tools = (0..MAX_TOOLS + 5)
            .map(|i| WebToolInfo {
                name: format!("tool-{i}"),
                description: format!("desc-{i}"),
            })
            .collect();
        let ui = WebUi::new(WebUiConfig::default(), Arc::new(backend));

        let resp = ui.respond(&request("GET", "/api/tools", &[]));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type, "application/json");
        let body = json(&resp);
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), MAX_TOOLS);
        assert_eq!(tools[0]["name"], "tool-0");
        assert_eq!(tools[0]["description"], "desc-0");
        assert_eq!(
            tools[MAX_TOOLS - 1]["name"],
            format!("tool-{}", MAX_TOOLS - 1)
        );
    }

    #[test]
    fn approvals_endpoint_returns_shaped_and_capped_list() {
        let mut backend = PanelBackend::new();
        backend.approvals = (0..MAX_APPROVALS + 4)
            .map(|i| WebApproval {
                id: format!("id-{i}"),
                summary: format!("run host-{i}"),
            })
            .collect();
        let ui = WebUi::new(WebUiConfig::default(), Arc::new(backend));

        let resp = ui.respond(&request("GET", "/api/approvals", &[]));
        assert_eq!(resp.status, 200);
        let body = json(&resp);
        let approvals = body["approvals"].as_array().unwrap();
        assert_eq!(approvals.len(), MAX_APPROVALS);
        assert_eq!(approvals[0]["id"], "id-0");
        assert_eq!(approvals[0]["summary"], "run host-0");
    }

    #[test]
    fn tools_and_approvals_strings_are_bounded() {
        let mut backend = PanelBackend::new();
        backend.tools = vec![WebToolInfo {
            name: "n".repeat(MAX_TOOL_NAME_BYTES + 100),
            description: "d".repeat(MAX_TOOL_DESCRIPTION_BYTES + 100),
        }];
        backend.approvals = vec![WebApproval {
            id: "i".repeat(MAX_APPROVAL_ID_BYTES + 100),
            summary: "s".repeat(MAX_APPROVAL_SUMMARY_BYTES + 100),
        }];
        let ui = WebUi::new(WebUiConfig::default(), Arc::new(backend));

        let body = json(&ui.respond(&request("GET", "/api/tools", &[])));
        let name = body["tools"][0]["name"].as_str().unwrap();
        let desc = body["tools"][0]["description"].as_str().unwrap();
        assert!(name.len() <= MAX_TOOL_NAME_BYTES);
        assert!(desc.len() <= MAX_TOOL_DESCRIPTION_BYTES);
        assert!(name.ends_with("[truncated]"));
        assert!(desc.ends_with("[truncated]"));

        let body = json(&ui.respond(&request("GET", "/api/approvals", &[])));
        let id = body["approvals"][0]["id"].as_str().unwrap();
        let summary = body["approvals"][0]["summary"].as_str().unwrap();
        assert!(id.len() <= MAX_APPROVAL_ID_BYTES);
        assert!(summary.len() <= MAX_APPROVAL_SUMMARY_BYTES);
        assert!(id.ends_with("[truncated]"));
        assert!(summary.ends_with("[truncated]"));
    }

    #[test]
    fn decide_approval_success_and_backend_error() {
        let mut backend = PanelBackend::new();
        backend.approvals = vec![WebApproval {
            id: "abc".to_owned(),
            summary: "run ls".to_owned(),
        }];
        backend.result = Ok("approved".to_owned());
        let backend = Arc::new(backend);
        let ui = WebUi::new(WebUiConfig::default(), backend.clone());

        let resp = ui.respond(&request(
            "POST",
            "/api/approvals/abc",
            br#"{"approve":true}"#,
        ));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(json(&resp)["result"], "approved");
        assert_eq!(backend.decisions(), vec![("abc".to_owned(), true)]);

        let resp = ui.respond(&request(
            "POST",
            "/api/approvals/abc",
            br#"{"approve":false}"#,
        ));
        assert_eq!(resp.status, 200);
        assert_eq!(
            backend.decisions(),
            vec![("abc".to_owned(), true), ("abc".to_owned(), false)]
        );

        let failing = Arc::new(PanelBackend {
            tools: Vec::new(),
            approvals: vec![WebApproval {
                id: "abc".to_owned(),
                summary: "run ls".to_owned(),
            }],
            decisions: Mutex::new(Vec::new()),
            result: Err("broker said no".to_owned()),
        });
        let ui = WebUi::new(WebUiConfig::default(), failing);
        let resp = ui.respond(&request(
            "POST",
            "/api/approvals/abc",
            br#"{"approve":true}"#,
        ));
        assert_eq!(resp.status, 502);
        assert_eq!(json(&resp)["error"], "broker said no");
    }

    #[test]
    fn decide_approval_errors_400_404_413() {
        let mut backend = PanelBackend::new();
        backend.approvals = vec![WebApproval {
            id: "known".to_owned(),
            summary: "run ls".to_owned(),
        }];
        let backend = Arc::new(backend);
        let ui = WebUi::new(WebUiConfig::default(), backend.clone());

        for body in [
            &b"not json"[..],
            &b"[]"[..],
            &b"{}"[..],
            &br#"{"approve":"yes"}"#[..],
            &br#"{"approve":1}"#[..],
            &b""[..],
        ] {
            let resp = ui.respond(&request("POST", "/api/approvals/known", body));
            assert_eq!(
                resp.status,
                400,
                "body: {:?}",
                String::from_utf8_lossy(body)
            );
            assert!(json(&resp).get("error").is_some());
        }

        let resp = ui.respond(&request(
            "POST",
            "/api/approvals/missing",
            br#"{"approve":true}"#,
        ));
        assert_eq!(resp.status, 404);
        assert!(json(&resp).get("error").is_some());

        let big = vec![b' '; MAX_APPROVAL_BODY_BYTES + 1];
        let resp = ui.respond(&request("POST", "/api/approvals/known", &big));
        assert_eq!(resp.status, 413);
        assert!(json(&resp).get("error").is_some());

        // Exactly at the body limit is accepted (valid JSON padded with spaces).
        let mut at_limit = br#"{"approve":false}"#.to_vec();
        at_limit.resize(MAX_APPROVAL_BODY_BYTES, b' ');
        let resp = ui.respond(&request("POST", "/api/approvals/known", &at_limit));
        assert_eq!(resp.status, 200);

        // Only the valid decision reached the backend.
        assert_eq!(backend.decisions(), vec![("known".to_owned(), false)]);
    }

    #[test]
    fn tools_and_approvals_follow_mount_path_and_methods() {
        let mut backend = PanelBackend::new();
        backend.tools = vec![WebToolInfo {
            name: "shell".to_owned(),
            description: "Run commands".to_owned(),
        }];
        backend.approvals = vec![WebApproval {
            id: "a1".to_owned(),
            summary: "run id".to_owned(),
        }];
        let config = WebUiConfig {
            path: "/ui/".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = WebUi::new(config, Arc::new(backend));

        assert_eq!(ui.tools_path(), "/ui/api/tools");
        assert_eq!(ui.approvals_path(), "/ui/api/approvals");
        assert_eq!(ui.approval_decision_prefix(), "/ui/api/approvals/");

        assert_eq!(
            ui.respond(&request("GET", "/ui/api/tools", &[])).status,
            200
        );
        assert_eq!(
            ui.respond(&request("GET", "/ui/api/approvals", &[])).status,
            200
        );
        let resp = ui.respond(&request(
            "POST",
            "/ui/api/approvals/a1",
            br#"{"approve":true}"#,
        ));
        assert_eq!(resp.status, 200);

        // Unsupported methods and bare slash route.
        for (method, path) in [
            ("POST", "/ui/api/tools"),
            ("POST", "/ui/api/approvals"),
            ("GET", "/ui/api/approvals/a1"),
            ("DELETE", "/ui/api/approvals/a1"),
        ] {
            let resp = ui.respond(&request(method, path, &[]));
            assert_eq!(resp.status, 405, "{method} {path}");
        }
        for path in ["/ui/api/approvals/", "/api/tools", "/api/approvals"] {
            let resp = ui.respond(&request("GET", path, &[]));
            assert_eq!(resp.status, 404, "GET {path}");
        }
    }

    #[test]
    fn html_contains_tools_and_approvals_panels_with_polling() {
        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let html = ui.page_html();

        assert!(html.len() < MAX_PAGE_BYTES, "page is {} bytes", html.len());
        assert!(html.len() < 32 * 1024);
        for needle in [
            "id=\"tools-panel\"",
            "id=\"approvals-panel\"",
            "id=\"tools\"",
            "id=\"approvals\"",
            "<h2>Tools</h2>",
            "<h2>Approvals</h2>",
            "var TOOLS_API = \"/api/tools\"",
            "var APPROVALS_API = \"/api/approvals\"",
            "var POLL_MS = 2000",
            "setInterval(refreshApprovals, POLL_MS)",
            "yes.textContent = 'Approve'",
            "no.textContent = 'Deny'",
            "method: 'POST'",
            "'x-pico-secret': SECRET",
            "textContent",
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
        for forbidden in [
            "http://",
            "https://",
            "//cdn",
            "<script src",
            "@import",
            "url(",
        ] {
            assert!(
                !html.contains(forbidden),
                "page must not contain {forbidden:?}"
            );
        }
    }

    #[test]
    fn html_escapes_mount_paths_embedded_in_script() {
        let config = WebUiConfig {
            path: "/<script>x/".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("hi"), config);
        let html = ui.page_html();
        assert!(!html.contains("<script>x"));
        assert!(html.contains("\\u003cscript\\u003e"));
    }

    #[test]
    fn agents_api_lists_bounded_agents_and_actions() {
        let actions = Arc::new(Mutex::new(Vec::new()));
        struct SharedBackend {
            agents: Vec<WebAgent>,
            #[allow(clippy::type_complexity)]
            actions: Arc<Mutex<Vec<(String, String, Option<String>)>>>,
        }
        impl WebChatBackend for SharedBackend {
            fn reply(&self, _prompt: &str) -> Result<String, String> {
                Ok("hi".to_owned())
            }
            fn agents(&self) -> Vec<WebAgent> {
                self.agents.clone()
            }
            fn agent_action(
                &self,
                id: &str,
                action: &str,
                message: Option<&str>,
            ) -> Result<String, String> {
                if !self.agents.iter().any(|agent| agent.id == id) {
                    return Err(format!("agent run {id:?} not found for this owner"));
                }
                self.actions.lock().unwrap().push((
                    id.to_owned(),
                    action.to_owned(),
                    message.map(str::to_owned),
                ));
                Ok(format!("{action} {id}: status=cancelled"))
            }
        }
        let backend = Arc::new(SharedBackend {
            agents: vec![WebAgent {
                id: "run-1-abc".to_owned(),
                name: "worker".to_owned(),
                status: "running".to_owned(),
                elapsed_secs: 7,
                turns: 2,
                tool_calls: 3,
                last_tool: Some("read_file".to_owned()),
                terminal_reason: None,
                result_ref: None,
                role: String::new(),
                state: String::new(),
                detail: String::new(),
            }],
            actions: actions.clone(),
        });
        let config = WebUiConfig {
            path: "/ui/".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = WebUi::new(config, backend);
        assert_eq!(ui.agents_path(), "/ui/api/agents");
        assert_eq!(ui.agent_action_prefix(), "/ui/api/agents/");

        let resp = ui.respond(&request("GET", "/ui/api/agents", &[]));
        assert_eq!(resp.status, 200);
        let body = json(&resp);
        assert_eq!(body["agents"][0]["id"], "run-1-abc");
        assert_eq!(body["agents"][0]["status"], "running");
        assert_eq!(body["agents"][0]["turns"], 2);
        assert_eq!(body["agents"][0]["last_tool"], "read_file");

        let resp = ui.respond(&request(
            "POST",
            "/ui/api/agents/run-1-abc",
            br#"{"action":"steer","message":"focus"}"#,
        ));
        assert_eq!(resp.status, 200);
        assert_eq!(json(&resp)["result"], "steer run-1-abc: status=cancelled");
        assert_eq!(
            actions.lock().unwrap().as_slice(),
            &[(
                "run-1-abc".to_owned(),
                "steer".to_owned(),
                Some("focus".to_owned())
            )]
        );

        let resp = ui.respond(&request(
            "POST",
            "/ui/api/agents/run-1-abc",
            br#"{"action":"stop"}"#,
        ));
        assert_eq!(resp.status, 200);
        let resp = ui.respond(&request(
            "POST",
            "/ui/api/agents/run-1-abc",
            br#"{"action":"resume"}"#,
        ));
        assert_eq!(resp.status, 200);

        // Validation and scoping errors.
        for bad in [
            &b"not json"[..],
            &br#"{}"#[..],
            &br#"{"action":"boom"}"#[..],
            &br#"{"action":"steer"}"#[..],
            &br#"{"action":"steer","message":"   "}"#[..],
        ] {
            let resp = ui.respond(&request("POST", "/ui/api/agents/run-1-abc", bad));
            assert_eq!(resp.status, 400, "body: {:?}", String::from_utf8_lossy(bad));
        }
        let big_message = format!(
            r#"{{"action":"steer","message":"{}"}}"#,
            "x".repeat(MAX_AGENT_MESSAGE_BYTES + 1)
        );
        let resp = ui.respond(&request(
            "POST",
            "/ui/api/agents/run-1-abc",
            big_message.as_bytes(),
        ));
        assert_eq!(resp.status, 413);
        let resp = ui.respond(&request(
            "POST",
            "/ui/api/agents/run-1-abc",
            &vec![b' '; MAX_APPROVAL_BODY_BYTES + 1],
        ));
        assert_eq!(resp.status, 413);

        let resp = ui.respond(&request(
            "POST",
            "/ui/api/agents/run-missing",
            br#"{"action":"stop"}"#,
        ));
        assert_eq!(resp.status, 404);
        let resp = ui.respond(&request(
            "POST",
            "/ui/api/agents/../escape",
            br#"{"action":"stop"}"#,
        ));
        assert_eq!(resp.status, 400);
        assert_eq!(
            ui.respond(&request("POST", "/ui/api/agents", &[])).status,
            405
        );
        assert_eq!(
            ui.respond(&request("GET", "/ui/api/agents/run-1-abc", &[]))
                .status,
            405
        );
    }

    #[test]
    fn html_includes_agents_panel_and_stays_bounded() {
        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let html = ui.page_html();
        assert!(html.contains("id=\"agents-panel\""), "missing agents panel");
        assert!(html.contains("<h2>Agents</h2>"));
        assert!(html.contains("var AGENTS_API = \"/api/agents\""));
        assert!(html.contains("refreshAgents()"));
        assert!(html.len() < MAX_PAGE_BYTES, "page is {} bytes", html.len());
    }

    struct BoardBackend {
        total: usize,
    }

    impl WebChatBackend for BoardBackend {
        fn reply(&self, _prompt: &str) -> Result<String, String> {
            Ok("ok".to_string())
        }

        fn task_page(&self, page: usize, page_size: usize) -> WebTaskPage {
            let entries: Vec<WebTaskEntry> = (0..self.total)
                .map(|i| WebTaskEntry {
                    id: format!("wf-{i}"),
                    kind: "workflow".to_string(),
                    title: format!("Workflow {i}"),
                    status: "pending".to_string(),
                    detail: "0/3 done".to_string(),
                })
                .collect();
            let start = (page * page_size).min(entries.len());
            let end = (start + page_size).min(entries.len());
            WebTaskPage {
                entries: entries[start..end].to_vec(),
                page,
                page_size,
                total: entries.len(),
            }
        }
    }

    #[test]
    fn tasks_endpoint_pages_and_bounds_and_renders_panel() {
        let ui = WebUi::new(WebUiConfig::default(), Arc::new(BoardBackend { total: 30 }));
        assert_eq!(ui.tasks_path(), "/api/tasks");
        assert_eq!(ui.tasks_page_prefix(), "/api/tasks/");
        let resp = ui.respond(&request("GET", "/api/tasks", &[]));
        assert_eq!(resp.status, 200);
        let body = json(&resp);
        assert_eq!(body["page"], 0);
        assert_eq!(body["page_size"], DEFAULT_TASKS_PAGE_SIZE);
        assert_eq!(body["total"], 30);
        assert_eq!(
            body["tasks"].as_array().unwrap().len(),
            DEFAULT_TASKS_PAGE_SIZE
        );
        assert_eq!(body["tasks"][0]["kind"], "workflow");

        let resp = ui.respond(&request("GET", "/api/tasks/1/1000", &[]));
        assert_eq!(resp.status, 200);
        let body = json(&resp);
        assert_eq!(body["page"], 1);
        assert_eq!(body["page_size"], MAX_TASKS_PAGE_SIZE);
        assert_eq!(
            body["tasks"].as_array().unwrap().len(),
            30 - MAX_TASKS_PAGE_SIZE
        );

        // Out-of-range page index is clamped, never unbounded.
        let resp = ui.respond(&request("GET", "/api/tasks/999999/10", &[]));
        assert_eq!(resp.status, 200);
        assert_eq!(json(&resp)["page"], MAX_TASKS_PAGE);

        for (method, path) in [
            ("POST", "/api/tasks"),
            ("POST", "/api/tasks/0"),
            ("GET", "/api/tasks/abc"),
            ("GET", "/api/tasks/1/abc"),
            ("GET", "/api/tasks/1/2/3"),
            ("GET", "/api/tasks/"),
        ] {
            let resp = ui.respond(&request(method, path, &[]));
            assert!(
                resp.status == 404 || resp.status == 405,
                "{method} {path} -> {}",
                resp.status
            );
        }

        let html = ui.page_html();
        assert!(html.len() < MAX_PAGE_BYTES, "page is {} bytes", html.len());
        assert!(html.contains("id=\"tasks-panel\""));
        assert!(html.contains("<h2>Tasks</h2>"));
        assert!(html.contains("var TASKS_API = \"/api/tasks\""));
        assert!(html.contains("tasksPrev.addEventListener"));
    }

    #[test]
    fn tasks_endpoint_follows_mount_path_and_empty_default() {
        let config = WebUiConfig {
            path: "/ui/".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("hi"), config);
        let resp = ui.respond(&request("GET", "/ui/api/tasks", &[]));
        assert_eq!(resp.status, 200);
        let body = json(&resp);
        assert_eq!(body["total"], 0);
        assert!(body["tasks"].as_array().unwrap().is_empty());
        assert_eq!(ui.respond(&request("GET", "/api/tasks", &[])).status, 404);
    }

    struct DashboardBackend {
        sessions: Vec<WebSession>,
        tasks: Vec<WebTask>,
        agents: Vec<WebAgent>,
        usage: WebUsage,
        capabilities: Vec<WebCapability>,
        diagnostics: String,
    }

    impl DashboardBackend {
        fn new() -> Self {
            Self {
                sessions: Vec::new(),
                tasks: Vec::new(),
                agents: Vec::new(),
                usage: WebUsage::default(),
                capabilities: Vec::new(),
                diagnostics: String::new(),
            }
        }
    }

    impl WebChatBackend for DashboardBackend {
        fn reply(&self, _prompt: &str) -> Result<String, String> {
            Ok("ok".to_owned())
        }

        fn sessions(&self) -> Vec<WebSession> {
            self.sessions.clone()
        }

        fn tasks(&self) -> Vec<WebTask> {
            self.tasks.clone()
        }

        fn agents(&self) -> Vec<WebAgent> {
            self.agents.clone()
        }

        fn usage(&self) -> WebUsage {
            self.usage.clone()
        }

        fn capabilities(&self) -> Vec<WebCapability> {
            self.capabilities.clone()
        }

        fn local_diagnostics(&self) -> String {
            self.diagnostics.clone()
        }
    }

    #[test]
    fn dashboard_lists_paginate_with_bounded_pages_and_validation() {
        let mut backend = DashboardBackend::new();
        backend.sessions = (0..23)
            .map(|i| WebSession {
                id: format!("s-{i}"),
                summary: format!("turns={i}"),
            })
            .collect();
        backend.tasks = (0..12)
            .map(|i| WebTask {
                id: format!("t-{i}"),
                title: format!("task {i}"),
                status: "running".to_owned(),
            })
            .collect();
        backend.agents = vec![WebAgent {
            id: "main".to_owned(),
            role: "primary".to_owned(),
            state: "blocked (approval pending)".to_owned(),
            detail: "pending_approvals=1".to_owned(),
            name: String::new(),
            status: String::new(),
            elapsed_secs: 0,
            turns: 0,
            tool_calls: 0,
            last_tool: None,
            terminal_reason: None,
            result_ref: None,
        }];
        let ui = WebUi::new(WebUiConfig::default(), Arc::new(backend));

        let body = json(&ui.respond(&request("GET", "/api/sessions", &[])));
        assert_eq!(
            body["sessions"].as_array().unwrap().len(),
            DEFAULT_PAGE_SIZE
        );
        assert_eq!(body["total"], 23);
        assert_eq!(body["pages"], 3);
        assert_eq!(body["page"], 1);
        assert_eq!(body["has_more"], true);
        assert_eq!(body["sessions"][0]["id"], "s-0");

        let body = json(&ui.respond(&request("GET", "/api/sessions/3", &[])));
        assert_eq!(body["sessions"].as_array().unwrap().len(), 3);
        assert_eq!(body["sessions"][0]["id"], "s-20");
        assert_eq!(body["has_more"], false);

        let resp = ui.respond(&request("GET", "/api/sessions/0", &[]));
        assert_eq!(resp.status, 400);
        let resp = ui.respond(&request("GET", "/api/sessions/abc", &[]));
        assert_eq!(resp.status, 400);
        let resp = ui.respond(&request("POST", "/api/sessions", &[]));
        assert_eq!(resp.status, 405);

        let body = json(&ui.respond(&request("GET", "/api/tasks/2", &[])));
        assert_eq!(body["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(body["tasks"][0]["status"], "running");
        let body = json(&ui.respond(&request("GET", "/api/agents", &[])));
        assert_eq!(body["agents"][0]["id"], "main");
        assert!(body["agents"][0]["state"]
            .as_str()
            .unwrap()
            .contains("blocked"));
    }

    #[test]
    fn usage_capabilities_and_local_debug_endpoints_are_sanitized_and_read_only() {
        let mut backend = DashboardBackend::new();
        backend.usage = WebUsage {
            turns: 4,
            input_tokens: 10,
            output_tokens: 20,
            detail: "tokens not persisted".to_owned(),
        };
        backend.capabilities = vec![
            WebCapability {
                name: "webui".to_owned(),
                enabled: true,
                detail: "enabled".to_owned(),
            },
            WebCapability {
                name: "ssh".to_owned(),
                enabled: false,
                detail: "not compiled in this build".to_owned(),
            },
        ];
        backend.diagnostics = format!("LOCAL DIAGNOSTICS token=[REDACTED] {}", "x".repeat(40_000));
        let ui = WebUi::new(WebUiConfig::default(), Arc::new(backend));

        let body = json(&ui.respond(&request("GET", "/api/usage", &[])));
        assert_eq!(body["usage"]["turns"], 4);
        assert_eq!(body["usage"]["detail"], "tokens not persisted");

        let body = json(&ui.respond(&request("GET", "/api/capabilities", &[])));
        let caps = body["capabilities"].as_array().unwrap();
        assert_eq!(caps.len(), 2);
        assert_eq!(caps[1]["name"], "ssh");
        assert_eq!(caps[1]["enabled"], false);
        assert!(body["target"].as_str().unwrap().contains('-'));

        let body = json(&ui.respond(&request("GET", "/api/debug/local", &[])));
        assert_eq!(body["scope"], "local");
        assert_eq!(body["upload"], false);
        assert!(body["notice"]
            .as_str()
            .unwrap()
            .contains("review before sharing"));
        let text = body["diagnostics"].as_str().unwrap();
        assert!(text.starts_with("LOCAL DIAGNOSTICS"));
        assert!(text.len() <= MAX_DIAGNOSTICS_BYTES);
        assert!(text.ends_with("[truncated]"));

        for (method, path, status) in [
            ("POST", "/api/usage", 405),
            ("POST", "/api/capabilities", 405),
            ("POST", "/api/debug/local", 405),
            ("GET", "/api/debug/remote", 404),
            ("GET", "/api/debug", 404),
        ] {
            let resp = ui.respond(&request(method, path, &[]));
            assert_eq!(resp.status, status, "{method} {path}");
        }
    }

    #[test]
    fn html_exposes_dashboard_panels_pagination_and_local_debug_without_upload() {
        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let html = ui.page_html();
        for needle in [
            "id=\"sessions-panel\"",
            "id=\"tasks-panel\"",
            "id=\"agents-panel\"",
            "id=\"usage-panel\"",
            "id=\"capabilities-panel\"",
            "id=\"diagnostics-panel\"",
            "aria-label=\"Next sessions page\"",
            "var SESSIONS_API = \"/api/sessions\"",
            "var TASKS_API = \"/api/tasks\"",
            "var DEBUG_API = \"/api/debug/local\"",
            "Never uploaded automatically",
            "Show /debug local",
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
        assert!(html.len() < MAX_PAGE_BYTES, "page is {} bytes", html.len());
    }
}
