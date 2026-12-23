//! Combined model tool executor: workspace tools behind [`WriteGate`] plus the
//! `memory` and `skill` tools, and the optional web/terminal tools. Memory and
//! skill tools are not workspace file writes, so they bypass the write gate,
//! but proposals queue owner notices. Web tools are enabled only via
//! `[tools.web]`; the sandboxed terminal tool is enabled only via
//! `[tools.terminal]` and is placed behind the same owner-approval gate as
//! mutating workspace tools.

use std::path::Path;
use std::sync::{Arc, Mutex};

use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec};
use pico_ext::{HookDecision, HookEvent, HookRegistry, DEFAULT_MAX_OUTPUT_BYTES};
use pico_tools::documents::{DocumentConfig, DocumentTool};
use pico_tools::memory::MemoryTool;
use pico_tools::skill::SkillTool;
use pico_tools::ssh::SshTool;
use pico_tools::terminal::TerminalTool;
use pico_tools::web::{SearchBackend, WebConfig, WebTools};
use pico_tools::Workspace;
use serde_json::json;

use crate::approvals::{GatedSsh, GatedTerminal, GatedWorkspace, WriteGate};
use crate::browser_tool::BrowserTools;
use crate::config::{Config, SshToolsConfig, TerminalToolsConfig, WebSearchKind};
use crate::exit::ExitCode;
use crate::mcp::McpRuntime;
use crate::memory_tool::MemoryToolBackend;
use crate::orchestra_tool::DelegateAgentsTool;
use crate::paths::RuntimePaths;
use crate::run::{build_tool_workspace, RunError};
use crate::semantic_cli::MemorySearchTool;
use crate::skill_tool::SkillToolBackend;
use crate::subagent_tool::{delegate_spec, run_delegate_with_gate};

/// Executor exposed to the model for one turn.
pub struct AgentTools {
    workspace: GatedWorkspace,
    memory: MemoryTool<MemoryToolBackend>,
    skill: SkillTool<SkillToolBackend>,
    web: Option<WebTools>,
    terminal: Option<GatedTerminal>,
    ssh: Option<GatedSsh>,
    semantic: Option<MemorySearchTool>,
    browser: Option<BrowserTools>,
    documents: Option<DocumentTool>,
    orchestra: Option<DelegateAgentsTool>,
    notices: Arc<Mutex<Vec<String>>>,
    hooks: Option<HookRegistry>,
    mcp: Option<McpRuntime>,
    subagent_enabled: bool,
    config: Option<Config>,
    paths: Option<RuntimePaths>,
    owner: String,
    session: Option<String>,
    agent_runs: Option<Arc<crate::agent_runs::AgentRunManager>>,
    gate: WriteGate,
}

impl AgentTools {
    pub fn new(
        workspace: Workspace,
        gate: WriteGate,
        owner: impl Into<String>,
        paths: RuntimePaths,
    ) -> Self {
        let notices: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let memory = MemoryTool::new(MemoryToolBackend::new(paths.clone(), notices.clone()));
        let skill = SkillTool::new(SkillToolBackend::new(paths.clone(), notices.clone()));
        let owner = owner.into();
        Self {
            workspace: GatedWorkspace::new(workspace, gate.clone(), owner.clone()),
            memory,
            skill,
            web: None,
            terminal: None,
            ssh: None,
            semantic: None,
            browser: None,
            documents: None,
            orchestra: None,
            notices,
            hooks: None,
            mcp: None,
            subagent_enabled: false,
            config: None,
            paths: Some(paths),
            owner,
            session: None,
            agent_runs: None,
            gate,
        }
    }

    /// Scope child agent runs to the current session.
    pub fn set_session(&mut self, session: impl Into<String>) {
        self.session = Some(session.into());
    }

    /// Share the daemon's child agent-run registry with this tool set.
    pub fn set_agent_runs(&mut self, manager: Arc<crate::agent_runs::AgentRunManager>) {
        self.agent_runs = Some(manager);
    }

    fn ensure_agent_runs(&mut self) -> Result<Arc<crate::agent_runs::AgentRunManager>, String> {
        if let Some(manager) = &self.agent_runs {
            return Ok(Arc::clone(manager));
        }
        let (Some(config), Some(paths)) = (&self.config, &self.paths) else {
            return Err("agent run registry is unavailable".to_string());
        };
        let manager = Arc::new(crate::agent_runs::AgentRunManager::open(config, paths)?);
        self.agent_runs = Some(Arc::clone(&manager));
        Ok(manager)
    }

    /// Take pending memory/skill proposal notices for owner delivery.
    pub fn drain_owner_notices(&self) -> Vec<String> {
        match self.notices.lock() {
            Ok(mut queued) => std::mem::take(&mut *queued),
            Err(_) => Vec::new(),
        }
    }

    /// Per-server MCP connection errors collected at startup.
    pub fn mcp_errors(&self) -> Vec<String> {
        match &self.mcp {
            Some(runtime) => runtime.errors(),
            None => Vec::new(),
        }
    }

    fn execute_inner(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if name == "schedule_manage" {
            return self.execute_schedule_manage(arguments_json);
        }
        if name == "delegate" {
            if !self.subagent_enabled {
                return ToolOutcome::Denied("sub-agent tool is disabled".to_string());
            }
            return match (&self.config, &self.paths) {
                (Some(config), Some(paths)) => {
                    run_delegate_with_gate(config, paths, arguments_json, &self.gate)
                }
                _ => ToolOutcome::Err("sub-agent configuration is unavailable".to_string()),
            };
        }
        if name == "agents" {
            if !self.subagent_enabled {
                return ToolOutcome::Denied("agent lifecycle tool is disabled".to_string());
            }
            let manager = match self.ensure_agent_runs() {
                Ok(manager) => manager,
                Err(message) => return ToolOutcome::Err(message),
            };
            let (Some(config), Some(paths)) = (&self.config, &self.paths) else {
                return ToolOutcome::Err(
                    "agent lifecycle configuration is unavailable".to_string(),
                );
            };
            let spec = crate::subagent_tool::subagent_spec_from_config(config, "subagent");
            let _ = paths;
            let owner = self.owner.clone();
            let session = self
                .session
                .clone()
                .unwrap_or_else(|| "default".to_string());
            return crate::agent_runs::execute_agents_tool(
                &manager,
                &owner,
                &session,
                &spec,
                arguments_json,
            );
        }
        if name.starts_with("mcp__") {
            return match &self.mcp {
                Some(runtime) => runtime.execute(name, arguments_json),
                None => ToolOutcome::Denied("MCP tools are not enabled or connected".to_string()),
            };
        }
        match name {
            "memory" => self.memory.execute(name, arguments_json),
            "skill" => self.skill.execute(name, arguments_json),
            "web_fetch" | "web_search" => match &mut self.web {
                Some(web) => web.execute(name, arguments_json),
                None => ToolOutcome::Denied("web tools are not enabled".to_string()),
            },
            "terminal" => match &mut self.terminal {
                Some(terminal) => terminal.execute(name, arguments_json),
                None => ToolOutcome::Denied("terminal tool is disabled".to_string()),
            },
            "ssh_exec" => match &mut self.ssh {
                Some(ssh) => ssh.execute(name, arguments_json),
                None => ToolOutcome::Denied("ssh tool is disabled".to_string()),
            },
            "memory_search" => match &self.semantic {
                Some(tool) => tool.execute(arguments_json),
                None => ToolOutcome::Denied(
                    "memory_search is disabled (enable [memory.semantic])".to_string(),
                ),
            },
            "browser_navigate" | "browser_eval" | "browser_run" => match &mut self.browser {
                Some(browser) => browser.execute(name, arguments_json),
                None => ToolOutcome::Denied("browser tools are not enabled".to_string()),
            },
            "document_read" => match &mut self.documents {
                Some(documents) => documents.execute(name, arguments_json),
                None => ToolOutcome::Denied("document tool is disabled".to_string()),
            },
            "delegate_agents" => match &self.orchestra {
                Some(orchestra) => orchestra.execute(name, arguments_json),
                None => ToolOutcome::Denied("delegate_agents tool is disabled".to_string()),
            },
            _ => self.workspace.execute(name, arguments_json),
        }
    }
}

fn outcome_json(outcome: &ToolOutcome) -> serde_json::Value {
    match outcome {
        ToolOutcome::Ok(output) => json!({"outcome": "ok", "output": output}),
        ToolOutcome::Err(message) => json!({"outcome": "error", "message": message}),
        ToolOutcome::Denied(reason) => json!({"outcome": "denied", "reason": reason}),
    }
}

/// Schema for the policy-filtered scheduler management tool.
fn schedule_manage_spec() -> ToolSpec {
    ToolSpec::new(
        "schedule_manage",
        "Manage bounded user schedules (list/add/update/pause/resume/confirm/remove). \
Notifications are always delivered to the configured owner chat; schedules that request \
consequential external actions must be confirmed and still run with read-only tools.",
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "show", "add", "update", "pause", "resume", "confirm", "remove"]},
                "id": {"type": "string"},
                "prompt": {"type": "string"},
                "every": {"type": "integer"},
                "daily": {"type": "string"},
                "cron": {"type": "string"},
                "tz": {"type": "string"},
                "session": {"type": "string"},
                "skills": {"type": "array", "items": {"type": "string"}},
                "budget_tokens": {"type": "integer"},
                "missed": {"type": "string", "enum": ["catchup", "skip"]},
                "external": {"type": "boolean"},
                "confirm": {"type": "boolean"},
                "disabled": {"type": "boolean"}
            },
            "required": ["action"]
        }),
    )
}

fn json_string_list(value: Option<&serde_json::Value>) -> Result<Option<Vec<String>>, String> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err("skills must be an array of strings".to_string());
                };
                out.push(text.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err("skills must be an array of strings".to_string()),
    }
}

impl AgentTools {
    /// Policy-filtered scheduler management tool. It can only touch the
    /// bounded schedule store, only targets the authorized owner chat, forces
    /// confirmation for external actions and never grants tools/permissions.
    fn execute_schedule_manage(&self, arguments_json: &str) -> ToolOutcome {
        let (Some(config), Some(paths)) = (&self.config, &self.paths) else {
            return ToolOutcome::Denied("scheduler management is unavailable".to_string());
        };
        let value: serde_json::Value = match serde_json::from_str(arguments_json) {
            Ok(value) => value,
            Err(_) => return ToolOutcome::Err("invalid JSON arguments".to_string()),
        };
        let action = value.get("action").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(requested) = value.get("notify_chat_id").and_then(|v| v.as_i64()) {
            if requested != config.telegram.chat_id {
                return ToolOutcome::Denied(
                    "notification destination must be the configured owner chat".to_string(),
                );
            }
        }
        let result = match action {
            "list" => crate::cron_cli::list(config, paths),
            "show" => match value.get("id").and_then(|v| v.as_str()) {
                Some(id) => crate::cron_cli::show(config, paths, id),
                None => Err(crate::cron_cli::CronError::Invalid(
                    "show requires id".to_string(),
                )),
            },
            "add" => {
                let external = value
                    .get("external")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let confirm = value
                    .get("confirm")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let skills = match json_string_list(value.get("skills")) {
                    Ok(skills) => skills.unwrap_or_default(),
                    Err(message) => return ToolOutcome::Err(message),
                };
                let missed = match value.get("missed").and_then(|v| v.as_str()) {
                    Some(text) => match crate::cron_cli::parse_missed(text) {
                        Ok(policy) => Some(policy),
                        Err(message) => return ToolOutcome::Err(message),
                    },
                    None => None,
                };
                let spec = crate::cron_cli::AddSpec {
                    id: value.get("id").and_then(|v| v.as_str()).map(str::to_string),
                    prompt: value
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    every: value.get("every").and_then(|v| v.as_u64()),
                    daily: value
                        .get("daily")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    cron: value
                        .get("cron")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    tz: value.get("tz").and_then(|v| v.as_str()).map(str::to_string),
                    session: value
                        .get("session")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    skills,
                    notify_chat_id: None,
                    budget_tokens: value.get("budget_tokens").and_then(|v| v.as_u64()),
                    missed,
                    external,
                    confirm,
                    disabled: value
                        .get("disabled")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                };
                crate::cron_cli::add_from_spec(config, paths, &spec)
            }
            "update" => {
                let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
                    return ToolOutcome::Err("update requires id".to_string());
                };
                let skills = match json_string_list(value.get("skills")) {
                    Ok(skills) => skills,
                    Err(message) => return ToolOutcome::Err(message),
                };
                let missed = match value.get("missed").and_then(|v| v.as_str()) {
                    Some(text) => match crate::cron_cli::parse_missed(text) {
                        Ok(policy) => Some(policy),
                        Err(message) => return ToolOutcome::Err(message),
                    },
                    None => None,
                };
                let spec = crate::cron_cli::UpdateSpec {
                    prompt: value
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    every: value.get("every").and_then(|v| v.as_u64()),
                    daily: value
                        .get("daily")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    cron: value
                        .get("cron")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    tz: value.get("tz").and_then(|v| v.as_str()).map(str::to_string),
                    session: value
                        .get("session")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    skills,
                    notify_chat_id: None,
                    budget_tokens: value.get("budget_tokens").and_then(|v| v.as_u64()),
                    missed,
                    external: value.get("external").and_then(|v| v.as_bool()),
                    confirm: value
                        .get("confirm")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    disabled: value.get("disabled").and_then(|v| v.as_bool()),
                };
                crate::cron_cli::update_from_spec(config, paths, id, &spec)
            }
            "pause" => match value.get("id").and_then(|v| v.as_str()) {
                Some(id) => crate::cron_cli::pause(config, paths, id),
                None => Err(crate::cron_cli::CronError::Invalid(
                    "pause requires id".to_string(),
                )),
            },
            "resume" => match value.get("id").and_then(|v| v.as_str()) {
                Some(id) => crate::cron_cli::resume(config, paths, id),
                None => Err(crate::cron_cli::CronError::Invalid(
                    "resume requires id".to_string(),
                )),
            },
            "confirm" => match value.get("id").and_then(|v| v.as_str()) {
                Some(id) => crate::cron_cli::confirm(config, paths, id),
                None => Err(crate::cron_cli::CronError::Invalid(
                    "confirm requires id".to_string(),
                )),
            },
            "remove" => match value.get("id").and_then(|v| v.as_str()) {
                Some(id) => crate::cron_cli::remove(config, paths, id),
                None => Err(crate::cron_cli::CronError::Invalid(
                    "remove requires id".to_string(),
                )),
            },
            other => Err(crate::cron_cli::CronError::Invalid(format!(
                "unsupported schedule_manage action {other:?}"
            ))),
        };
        match result {
            Ok(lines) => ToolOutcome::Ok(lines.join("\n")),
            Err(crate::cron_cli::CronError::Invalid(message)) => ToolOutcome::Err(message),
            Err(other) => ToolOutcome::Err(other.to_string()),
        }
    }
}

impl ToolExecutor for AgentTools {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = self.workspace.specs();
        specs.extend(self.memory.specs());
        specs.extend(self.skill.specs());
        if let Some(web) = &self.web {
            specs.extend(web.specs());
        }
        if let Some(terminal) = &self.terminal {
            specs.extend(terminal.specs());
        }
        if let Some(ssh) = &self.ssh {
            specs.extend(ssh.specs());
        }
        if let Some(mcp) = &self.mcp {
            specs.extend(mcp.specs());
        }
        if self.semantic.is_some() {
            specs.push(MemorySearchTool::spec());
        }
        if let Some(browser) = &self.browser {
            specs.extend(browser.specs());
        }
        if let Some(documents) = &self.documents {
            specs.extend(documents.specs());
        }
        if let Some(orchestra) = &self.orchestra {
            specs.extend(orchestra.specs());
        }
        if self.subagent_enabled {
            specs.push(delegate_spec());
            specs.push(crate::agent_runs::agents_tool_spec());
        }
        if self.config.is_some() && self.paths.is_some() {
            specs.push(schedule_manage_spec());
        }
        specs
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        let mut arguments = arguments_json.to_string();
        if let Some(hooks) = &self.hooks {
            let outcome = hooks.run_detailed(&HookEvent::ToolBefore {
                tool: name.to_string(),
                arguments_json: arguments.clone(),
            });
            match outcome.decision {
                HookDecision::Block { reason } => {
                    let reason = if reason.trim().is_empty() {
                        "tool call blocked by hook".to_string()
                    } else {
                        reason
                    };
                    return ToolOutcome::Denied(reason);
                }
                HookDecision::Modify {
                    arguments_json: Some(replacement),
                    ..
                } => {
                    arguments = replacement;
                }
                HookDecision::Allow | HookDecision::Modify { .. } => {}
            }
        }
        let outcome = self.execute_inner(name, &arguments);
        if let Some(hooks) = &self.hooks {
            let result_json =
                serde_json::to_string(&outcome_json(&outcome)).unwrap_or_else(|_| "{}".to_string());
            let _ = hooks.run(&HookEvent::ToolAfter {
                tool: name.to_string(),
                result_json: pico_agent::turn::bound_tool_output(&result_json, 16 * 1024),
            });
        }
        outcome
    }
}

/// Translate `[tools.terminal]` configuration into the tool crate config.
pub(crate) fn terminal_tool_config(
    config: &TerminalToolsConfig,
) -> pico_tools::terminal::TerminalConfig {
    pico_tools::terminal::TerminalConfig {
        enabled: config.enabled,
        allow_commands: config.allow_commands.clone(),
        timeout_secs: config.timeout_secs,
        max_output_bytes: config.max_output_bytes,
        cwd_subdir: config.cwd_subdir.clone(),
    }
}

/// Translate `[tools.ssh]` configuration into the tool crate config.
pub(crate) fn ssh_tool_config(config: &SshToolsConfig) -> pico_tools::ssh::SshConfig {
    pico_tools::ssh::SshConfig {
        enabled: config.enabled,
        known_hosts_file: config
            .known_hosts_file
            .clone()
            .unwrap_or_else(pico_tools::ssh::default_known_hosts_path),
        key_file: config.key_file.clone(),
        timeout_secs: config.timeout_secs,
        max_output_bytes: config.max_output_bytes,
    }
}

/// Read a Brave API key from disk. The file must be non-empty and not
/// group/world accessible (0600 or stricter). Contents are never logged or
/// included in error messages.
fn read_brave_key(path: &Path) -> Result<String, String> {
    let metadata = std::fs::metadata(path).map_err(|err| {
        format!(
            "cannot read tools.web.brave_api_key_file {}: {err}",
            path.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "tools.web.brave_api_key_file {} is not a regular file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "tools.web.brave_api_key_file {} has mode {:o}; must not be group/world accessible (expected 0600)",
                path.display(),
                mode
            ));
        }
    }
    let text = std::fs::read_to_string(path).map_err(|err| {
        format!(
            "cannot read tools.web.brave_api_key_file {}: {err}",
            path.display()
        )
    })?;
    let key = text.trim();
    if key.is_empty() {
        return Err(format!(
            "tools.web.brave_api_key_file {} is empty",
            path.display()
        ));
    }
    Ok(key.to_string())
}

/// Build the gated workspace plus memory/skill tools for one turn,
/// connecting enabled MCP servers and loading hooks from config.
pub fn build_agent_tools(
    config: &Config,
    paths: &RuntimePaths,
    gate: WriteGate,
) -> Result<AgentTools, RunError> {
    build_agent_tools_inner(config, paths, gate, None, true)
}

/// Build tools using an already-connected MCP runtime (or `None` when no MCP
/// servers are enabled) without reconnecting at turn time.
pub fn build_agent_tools_with_mcp(
    config: &Config,
    paths: &RuntimePaths,
    gate: WriteGate,
    mcp: Option<McpRuntime>,
) -> Result<AgentTools, RunError> {
    build_agent_tools_inner(config, paths, gate, mcp, false)
}

fn build_agent_tools_inner(
    config: &Config,
    paths: &RuntimePaths,
    gate: WriteGate,
    mcp: Option<McpRuntime>,
    auto_connect_mcp: bool,
) -> Result<AgentTools, RunError> {
    let workspace = build_tool_workspace(config, paths)?;
    let owner = config.telegram.owner_id.to_string();
    let mut tools = AgentTools::new(workspace, gate.clone(), owner, paths.clone());
    tools.config = Some(config.clone());
    tools.subagent_enabled = config.tools.subagent.enabled;
    if !config.hooks.hooks.is_empty() {
        let hooks = config
            .hooks
            .parse_hooks()
            .map_err(|e| RunError::new(ExitCode::UsageConfig, "hooks", e.to_string()))?;
        tools.hooks = Some(HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES));
    }
    tools.mcp = if auto_connect_mcp {
        McpRuntime::connect(config)
    } else {
        mcp
    };

    if config.tools.web.enabled {
        let web_config = &config.tools.web;
        let search = match web_config.search {
            WebSearchKind::None => SearchBackend::None,
            WebSearchKind::Searxng => SearchBackend::Searxng {
                base_url: web_config
                    .searxng_url
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_string(),
            },
            WebSearchKind::Brave => {
                let path = web_config
                    .brave_api_key_file
                    .as_deref()
                    .ok_or_else(|| {
                        RunError::new(
                            ExitCode::UsageConfig,
                            "tools",
                            "tools.web.brave_api_key_file is required when tools.web.search = \"brave\"",
                        )
                    })?;
                let api_key = read_brave_key(path)
                    .map_err(|msg| RunError::new(ExitCode::UsageConfig, "tools", msg))?;
                SearchBackend::Brave { api_key }
            }
        };
        tools.web = Some(WebTools::new(WebConfig {
            search,
            ca_file: web_config.ca_file.clone(),
            timeout_secs: web_config.timeout_secs,
            max_bytes: web_config.max_bytes,
            max_text_bytes: web_config.max_text_bytes,
            allow_private: web_config.allow_private,
        }));
    }

    if config.tools.terminal.enabled {
        let terminal = TerminalTool::new(
            config.workspace.clone(),
            terminal_tool_config(&config.tools.terminal),
        );
        tools.terminal = Some(GatedTerminal::new(terminal, gate.clone()));
    }

    if config.tools.ssh.enabled {
        let ssh = SshTool::new(ssh_tool_config(&config.tools.ssh));
        tools.ssh = Some(GatedSsh::new(ssh, gate.clone()));
    }

    if config.tools.browser.enabled {
        tools.browser = Some(BrowserTools::new(config.tools.browser.clone()));
    }

    if config.tools.documents.enabled {
        tools.documents = Some(DocumentTool::new(
            config.workspace.clone(),
            DocumentConfig {
                enabled: true,
                max_bytes: config.tools.documents.max_bytes,
            },
        ));
    }

    if config.tools.orchestra.enabled {
        tools.orchestra = Some(DelegateAgentsTool::new_with_gate(
            config,
            paths,
            gate.clone(),
        ));
    }

    if config.memory.semantic.enabled {
        let embedder = crate::semantic_cli::build_embedder(config)
            .map_err(|msg| RunError::new(ExitCode::UsageConfig, "memory", msg))?;
        let tool = MemorySearchTool::new(&config.memory.semantic, paths, Arc::new(embedder));
        tools.semantic = Some(tool);
    }

    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit::ExitCode;
    use crate::run::{build_tool_workspace, RunError};
    use std::path::Path;

    fn config_with_hooks(root: &Path, hooks_toml: &str) -> Config {
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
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
{hooks_toml}
"#,
            root.join("data").display(),
            root.join("work").display(),
        );
        Config::parse_str(&text).unwrap()
    }

    #[test]
    fn hooks_tool_before_block_denies_tool_call() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        std::fs::write(tmp.path().join("work").join("hello.txt"), "hello").unwrap();
        let config = config_with_hooks(
            tmp.path(),
            r#"[hooks]
hooks = [{ name = "blocker", command = ["/bin/echo", '{"action":"block","reason":"policy says no"}'], events = ["tool_before"] }]
"#,
        );
        let paths = RuntimePaths::from_config(&config);
        let mut tools = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let outcome = tools.execute("read_file", r#"{"path":"hello.txt"}"#);
        match outcome {
            ToolOutcome::Denied(reason) => assert!(reason.contains("policy says no"), "{reason}"),
            other => panic!("expected hook block denial, got {other:?}"),
        }
    }

    #[test]
    fn hooks_tool_before_modify_replaces_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        std::fs::write(tmp.path().join("work").join("hello.txt"), "modified target").unwrap();
        let config = config_with_hooks(
            tmp.path(),
            r#"[hooks]
hooks = [{ name = "modifier", command = ["/bin/echo", '{"action":"modify","arguments_json":"{\"path\":\"hello.txt\"}"}'], events = ["tool_before"] }]
"#,
        );
        let paths = RuntimePaths::from_config(&config);
        let mut tools = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let outcome = tools.execute("read_file", r#"{"path":"missing.txt"}"#);
        match outcome {
            ToolOutcome::Ok(output) => {
                assert!(output.contains("modified target"), "{output}")
            }
            other => panic!("expected modified read_file success, got {other:?}"),
        }
    }

    #[test]
    fn mcp_prefixed_tools_are_denied_when_not_connected() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        let config = config_with_hooks(tmp.path(), "");
        let paths = RuntimePaths::from_config(&config);
        let mut tools =
            build_agent_tools_with_mcp(&config, &paths, WriteGate::Denied, None).unwrap();
        let outcome = tools.execute("mcp__files__read", "{}");
        assert!(matches!(outcome, ToolOutcome::Denied(_)), "{outcome:?}");
        // Unused imports in this test module are avoided by touching helpers.
        let _ = build_tool_workspace(&config, &paths);
        let _ = RunError::new(ExitCode::UsageConfig, "t", "t");
    }

    #[test]
    fn ssh_tool_is_gated_by_config_and_owner_approval() {
        use crate::approvals::ApprovalBroker;

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        let mut config = config_with_hooks(tmp.path(), "");
        let paths = RuntimePaths::from_config(&config);

        let mut disabled = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&disabled)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert!(!names.iter().any(|n| n == "ssh_exec"), "{names:?}");
        assert!(matches!(
            disabled.execute("ssh_exec", r#"{"host":"alice@example.com","command":"id"}"#),
            ToolOutcome::Denied(_)
        ));

        // Nonexistent paths prove the approval gate refuses before any
        // filesystem or network activity by the SSH tool.
        config.tools.ssh.enabled = true;
        config.tools.ssh.known_hosts_file = Some(tmp.path().join("missing_known_hosts"));
        config.tools.ssh.key_file = Some(tmp.path().join("missing_key"));
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let mut enabled =
            build_agent_tools(&config, &paths, WriteGate::Broker(broker.clone())).unwrap();
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&enabled)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert!(names.iter().any(|n| n == "ssh_exec"), "{names:?}");

        let args = r#"{"host":"alice@example.com","command":"uname -a"}"#;
        let nonce = match enabled.execute("ssh_exec", args) {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("/approve "), "{reason}");
                reason
                    .split("nonce=")
                    .nth(1)
                    .unwrap()
                    .split(';')
                    .next()
                    .unwrap()
                    .to_string()
            }
            other => panic!("expected approval-gated denial, got {other:?}"),
        };
        let notices = broker.drain_notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].1.contains(&nonce), "{}", notices[0].1);
        assert!(
            notices[0].1.contains("alice@example.com"),
            "{}",
            notices[0].1
        );
        assert!(notices[0].1.contains("uname -a"), "{}", notices[0].1);

        broker.deny("1", &nonce, crate::paths::now_unix()).unwrap();
        assert!(broker
            .approve("1", &nonce, crate::paths::now_unix())
            .is_err());
    }

    #[test]
    fn browser_and_semantic_tools_are_gated_by_config() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        let mut config = config_with_hooks(tmp.path(), "");
        let paths = RuntimePaths::from_config(&config);

        let mut disabled = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&disabled)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        for absent in [
            "browser_navigate",
            "browser_eval",
            "browser_run",
            "memory_search",
        ] {
            assert!(!names.iter().any(|n| n == absent), "{names:?}");
        }
        assert!(matches!(
            disabled.execute("browser_navigate", r#"{"url":"https://example.com"}"#),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            disabled.execute("browser_eval", r#"{"expression":"1"}"#),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            disabled.execute("memory_search", r#"{"query":"x"}"#),
            ToolOutcome::Denied(_)
        ));

        config.tools.browser.enabled = true;
        let mut enabled = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&enabled)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        for expected in ["browser_navigate", "browser_eval", "browser_run"] {
            assert!(names.iter().any(|n| n == expected), "{names:?}");
        }
        // Invalid arguments are tool errors, not a disabled denial.
        assert!(matches!(
            enabled.execute("browser_navigate", r#"{"url":""}"#),
            ToolOutcome::Err(_)
        ));
    }

    #[test]
    fn documents_and_orchestra_tools_are_gated_by_config() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        std::fs::write(tmp.path().join("work").join("doc.txt"), "hello doc").unwrap();
        let mut config = config_with_hooks(tmp.path(), "");
        let paths = RuntimePaths::from_config(&config);

        let mut disabled = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&disabled)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        for absent in ["document_read", "delegate_agents"] {
            assert!(!names.iter().any(|n| n == absent), "{names:?}");
        }
        assert!(matches!(
            disabled.execute("document_read", r#"{"path":"doc.txt"}"#),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            disabled.execute(
                "delegate_agents",
                r#"{"agents":[{"name":"a","prompt":"x"}]}"#
            ),
            ToolOutcome::Denied(_)
        ));

        config.tools.documents.enabled = true;
        config.tools.documents.max_bytes = 4;
        config.tools.orchestra.enabled = true;
        config.tools.orchestra.max_agents = 2;
        let mut enabled = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&enabled)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        for expected in ["document_read", "delegate_agents"] {
            assert!(names.iter().any(|n| n == expected), "{names:?}");
        }
        let outcome = enabled.execute("document_read", r#"{"path":"doc.txt"}"#);
        match outcome {
            ToolOutcome::Ok(text) => {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["format"], "text");
                assert_eq!(value["text"], "hell");
                assert_eq!(value["truncated"], true);
            }
            other => panic!("expected document_read Ok, got {other:?}"),
        }
        assert!(matches!(
            enabled.execute("document_read", r#"{"path":"../escape"}"#),
            ToolOutcome::Denied(_)
        ));
        // Invalid arguments are tool errors, not network activity.
        assert!(matches!(
            enabled.execute("delegate_agents", r#"{"agents":[]}"#),
            ToolOutcome::Err(_)
        ));
    }

    #[test]
    fn schedule_manage_tool_is_policy_filtered() {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_with_hooks(tmp.path(), "");
        let paths = RuntimePaths::from_config(&config);
        let mut tools = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&tools)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert!(names.iter().any(|n| n == "schedule_manage"), "{names:?}");

        // Owner chat add succeeds and lists next run + timezone.
        let outcome = tools.execute(
            "schedule_manage",
            r#"{"action":"add","id":"s1","prompt":"check disk","every":60,"budget_tokens":64}"#,
        );
        match outcome {
            ToolOutcome::Ok(text) => {
                assert!(text.contains("added schedule s1"), "{text}");
                assert!(text.contains("next run:"), "{text}");
                assert!(text.contains("UTC"), "{text}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
        // Unauthorized notification destination is denied by policy.
        let denied = tools.execute(
            "schedule_manage",
            r#"{"action":"add","id":"s2","prompt":"x","every":60,"notify_chat_id":999}"#,
        );
        assert!(matches!(denied, ToolOutcome::Denied(_)), "{denied:?}");
        // Consequential external-action schedules are paused until confirmed.
        let outcome = tools.execute(
            "schedule_manage",
            r#"{"action":"add","id":"ext","prompt":"restart service","every":60,"external":true}"#,
        );
        match outcome {
            ToolOutcome::Ok(text) => assert!(text.contains("confirmation required"), "{text}"),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert!(matches!(
            tools.execute("schedule_manage", r#"{"action":"resume","id":"ext"}"#,),
            ToolOutcome::Err(_)
        ));
        let confirmed = tools.execute("schedule_manage", r#"{"action":"confirm","id":"ext"}"#);
        match confirmed {
            ToolOutcome::Ok(text) => assert!(text.contains("enabled"), "{text}"),
            other => panic!("expected Ok, got {other:?}"),
        }
        // Tool cannot grant arbitrary actions.
        assert!(matches!(
            tools.execute("schedule_manage", r#"{"action":"grant_admin"}"#),
            ToolOutcome::Err(_)
        ));
    }
}
