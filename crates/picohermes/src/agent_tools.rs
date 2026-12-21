//! Combined model tool executor: workspace tools behind [`WriteGate`] plus the
//! `memory` and `skill` tools. Memory/skill tools are not workspace file writes,
//! so they bypass the write gate, but proposals queue owner notices.

use std::sync::{Arc, Mutex};

use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec};
use pico_tools::memory::MemoryTool;
use pico_tools::skill::SkillTool;
use pico_tools::Workspace;

use crate::approvals::{GatedWorkspace, WriteGate};
use crate::config::Config;
use crate::memory_tool::MemoryToolBackend;
use crate::paths::RuntimePaths;
use crate::run::{build_tool_workspace, RunError};
use crate::skill_tool::SkillToolBackend;

/// Executor exposed to the model for one turn.
pub struct AgentTools {
    workspace: GatedWorkspace,
    memory: MemoryTool<MemoryToolBackend>,
    skill: SkillTool<SkillToolBackend>,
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
        specs
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        match name {
            "memory" => self.memory.execute(name, arguments_json),
            "skill" => self.skill.execute(name, arguments_json),
            _ => self.workspace.execute(name, arguments_json),
        }
    }
}

/// Build the gated workspace plus memory/skill tools for one turn.
pub fn build_agent_tools(
    config: &Config,
    paths: &RuntimePaths,
    gate: WriteGate,
) -> Result<AgentTools, RunError> {
    let workspace = build_tool_workspace(config, paths)?;
    let owner = config.telegram.owner_id.to_string();
    Ok(AgentTools::new(workspace, gate, owner, paths.clone()))
}
