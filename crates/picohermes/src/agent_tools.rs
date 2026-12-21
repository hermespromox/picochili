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
use pico_tools::memory::MemoryTool;
use pico_tools::skill::SkillTool;
use pico_tools::terminal::TerminalTool;
use pico_tools::web::{SearchBackend, WebConfig, WebTools};
use pico_tools::Workspace;

use crate::approvals::{GatedTerminal, GatedWorkspace, WriteGate};
use crate::config::{Config, TerminalToolsConfig, WebSearchKind};
use crate::exit::ExitCode;
use crate::memory_tool::MemoryToolBackend;
use crate::paths::RuntimePaths;
use crate::run::{build_tool_workspace, RunError};
use crate::skill_tool::SkillToolBackend;

/// Executor exposed to the model for one turn.
pub struct AgentTools {
    workspace: GatedWorkspace,
    memory: MemoryTool<MemoryToolBackend>,
    skill: SkillTool<SkillToolBackend>,
    web: Option<WebTools>,
    terminal: Option<GatedTerminal>,
    notices: Arc<Mutex<Vec<String>>>,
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
        let skill = SkillTool::new(SkillToolBackend::new(paths, notices.clone()));
        Self {
            workspace: GatedWorkspace::new(workspace, gate, owner),
            memory,
            skill,
            web: None,
            terminal: None,
            notices,
        }
    }

    /// Take pending memory/skill proposal notices for owner delivery.
    pub fn drain_owner_notices(&self) -> Vec<String> {
        match self.notices.lock() {
            Ok(mut queued) => std::mem::take(&mut *queued),
            Err(_) => Vec::new(),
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
        specs
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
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
            _ => self.workspace.execute(name, arguments_json),
        }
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

/// Build the gated workspace plus memory/skill tools for one turn.
pub fn build_agent_tools(
    config: &Config,
    paths: &RuntimePaths,
    gate: WriteGate,
) -> Result<AgentTools, RunError> {
    let workspace = build_tool_workspace(config, paths)?;
    let owner = config.telegram.owner_id.to_string();
    let mut tools = AgentTools::new(workspace, gate.clone(), owner, paths.clone());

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
        tools.terminal = Some(GatedTerminal::new(terminal, gate));
    }

    Ok(tools)
}
