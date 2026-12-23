//! Unified typed tool metadata: grouping, capability detection, locality,
//! policy diagnostics and declarative pipeline validation.
//!
//! This module is deliberately lightweight: it only holds static metadata
//! (no clients, no interpreters and no persistent state). Runtime builders in
//! `picochili` combine it with the tools actually configured for a turn so the
//! model only sees available tools and `/tools` can explain why a tool is
//! unavailable or disabled.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::policy::Capability;

/// Logical group used for listing and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGroup {
    Workspace,
    Memory,
    Skill,
    Web,
    Terminal,
    Ssh,
    Browser,
    Documents,
    Orchestration,
    Mcp,
    Pipeline,
    Git,
    Commands,
    External,
}

impl ToolGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolGroup::Workspace => "workspace",
            ToolGroup::Memory => "memory",
            ToolGroup::Skill => "skill",
            ToolGroup::Web => "web",
            ToolGroup::Terminal => "terminal",
            ToolGroup::Ssh => "ssh",
            ToolGroup::Browser => "browser",
            ToolGroup::Documents => "documents",
            ToolGroup::Orchestration => "orchestration",
            ToolGroup::Mcp => "mcp",
            ToolGroup::Pipeline => "pipeline",
            ToolGroup::Git => "git",
            ToolGroup::Commands => "commands",
            ToolGroup::External => "external",
        }
    }
}

/// Where a tool executes. Off-device tools run outside the local process and
/// therefore cross a trust boundary that is reported separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolLocality {
    Local,
    OffDevice,
}

impl ToolLocality {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolLocality::Local => "local",
            ToolLocality::OffDevice => "off_device",
        }
    }
}

/// Static metadata for one tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolMeta {
    pub name: String,
    pub group: ToolGroup,
    pub description: String,
    pub locality: ToolLocality,
    /// Declared workspace capability, when the tool maps to a typed capability.
    pub capability: Option<Capability>,
    pub mutating: bool,
    pub requires_approval: bool,
    /// Top-level argument field names accepted by the tool.
    pub arg_fields: Vec<&'static str>,
}

impl ToolMeta {
    fn native(
        name: &str,
        group: ToolGroup,
        description: &str,
        capability: Option<Capability>,
        mutating: bool,
        requires_approval: bool,
        arg_fields: &[&'static str],
    ) -> Self {
        Self {
            name: name.to_string(),
            group,
            description: description.to_string(),
            locality: ToolLocality::Local,
            capability,
            mutating,
            requires_approval,
            arg_fields: arg_fields.to_vec(),
        }
    }
}

/// Availability of a tool for the current configuration/policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    Available,
    Unavailable(String),
}

impl fmt::Display for ToolStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolStatus::Available => f.write_str("available"),
            ToolStatus::Unavailable(reason) => write!(f, "unavailable: {reason}"),
        }
    }
}

/// One diagnostic row combining metadata with availability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDiagnostic {
    pub meta: ToolMeta,
    pub status: ToolStatus,
}

/// Static builtin metadata for every native tool PicoChili can expose.
pub fn builtin_metadata() -> Vec<ToolMeta> {
    use ToolGroup::*;
    vec![
        ToolMeta::native(
            "read_file",
            Workspace,
            "Read a UTF-8 text file inside the workspace, bounded by 16 KiB.",
            Some(Capability::Read),
            false,
            false,
            &["path", "offset", "max_bytes"],
        ),
        ToolMeta::native(
            "list_dir",
            Workspace,
            "List entries of a workspace directory, capped in count.",
            Some(Capability::List),
            false,
            false,
            &["path", "limit"],
        ),
        ToolMeta::native(
            "session_search",
            Workspace,
            "Search stored session history for keywords.",
            Some(Capability::Search),
            false,
            false,
            &["query", "limit"],
        ),
        ToolMeta::native(
            "status",
            Workspace,
            "Report local agent health and resource status.",
            Some(Capability::Status),
            false,
            false,
            &[],
        ),
        ToolMeta::native(
            "write_file",
            Workspace,
            "Create or overwrite a workspace file after a preimage check and local approval.",
            Some(Capability::Write),
            true,
            true,
            &["path", "content", "preimage_sha256"],
        ),
        ToolMeta::native(
            "patch_file",
            Workspace,
            "Replace one exact occurrence in a workspace file after a preimage check and local approval.",
            Some(Capability::Write),
            true,
            true,
            &["path", "old", "new", "preimage_sha256"],
        ),
        ToolMeta::native(
            "content_search",
            Workspace,
            "Search file contents inside the workspace with bounded file and output limits.",
            Some(Capability::Search),
            false,
            false,
            &["query", "path", "case_sensitive", "max_hits"],
        ),
        ToolMeta::native(
            "memory",
            Memory,
            "Read or propose updates to approved memory documents.",
            None,
            false,
            false,
            &["action", "target", "content", "old", "new"],
        ),
        ToolMeta::native(
            "memory_search",
            Memory,
            "Search the optional semantic memory index.",
            None,
            false,
            false,
            &["query", "top_k"],
        ),
        ToolMeta::native(
            "skill",
            Skill,
            "List, read or propose skills from the active skill catalog.",
            None,
            false,
            false,
            &["action", "name", "body", "page", "page_size"],
        ),
        ToolMeta::native(
            "web_fetch",
            Web,
            "Fetch a bounded web page over HTTPS.",
            None,
            false,
            false,
            &["url", "max_bytes"],
        ),
        ToolMeta::native(
            "web_search",
            Web,
            "Run a bounded web search through the configured backend.",
            None,
            false,
            false,
            &["query", "limit"],
        ),
        ToolMeta::native(
            "terminal",
            Terminal,
            "Run an allowlisted command without a shell inside the workspace, with a timeout and bounded output.",
            None,
            true,
            true,
            &["command", "cwd"],
        ),
        ToolMeta::native(
            "ssh_exec",
            Ssh,
            "Execute one command on a remote host over verified SSH.",
            None,
            true,
            true,
            &["host", "command"],
        ),
        ToolMeta::native(
            "browser_navigate",
            Browser,
            "Navigate the loopback browser to a URL and return bounded text.",
            None,
            false,
            false,
            &["url"],
        ),
        ToolMeta::native(
            "browser_eval",
            Browser,
            "Evaluate a bounded expression in the loopback browser.",
            None,
            false,
            false,
            &["expression"],
        ),
        ToolMeta::native(
            "browser_run",
            Browser,
            "Run a bounded declarative browser automation script.",
            None,
            false,
            false,
            &["steps"],
        ),
        ToolMeta::native(
            "document_read",
            Documents,
            "Extract bounded text from a workspace document.",
            None,
            false,
            false,
            &["path"],
        ),
        ToolMeta::native(
            "delegate",
            Orchestration,
            "Delegate a bounded read-only research task to a sub-agent and return its concise summary.",
            None,
            false,
            false,
            &["name", "task"],
        ),
        ToolMeta::native(
            "delegate_agents",
            Orchestration,
            "Run multiple bounded read-only sub-agents and aggregate their summaries.",
            None,
            false,
            false,
            &["agents"],
        ),
        ToolMeta::native(
            "git_status",
            Git,
            "Show bounded git status for the configured workspace repository.",
            None,
            false,
            false,
            &["path"],
        ),
        ToolMeta::native(
            "git_diff",
            Git,
            "Show a bounded git diff for the configured workspace repository.",
            None,
            false,
            false,
            &["path", "staged"],
        ),
        ToolMeta::native(
            "run_preset",
            Commands,
            "Run a configured build or test command preset without a shell.",
            None,
            true,
            true,
            &["name"],
        ),
        ToolMeta::native(
            "pipeline",
            Pipeline,
            "Run a declarative bounded tool pipeline configured by the owner.",
            None,
            false,
            false,
            &["name", "input"],
        ),
        ToolMeta {
            name: "external_runner".to_string(),
            group: External,
            description: "Optional isolated off-device execution runner (diagnostic entry).".to_string(),
            locality: ToolLocality::OffDevice,
            capability: None,
            mutating: false,
            requires_approval: true,
            arg_fields: vec!["name", "input"],
        },
    ]
}

/// Look up builtin metadata by exact tool name.
pub fn builtin_meta(name: &str) -> Option<ToolMeta> {
    builtin_metadata()
        .into_iter()
        .find(|meta| meta.name == name)
}

/// Whether a configured tool name is known. MCP-prefixed names are accepted
/// when they use a safe `mcp__server__tool` shape.
pub fn is_known_tool_name(name: &str) -> bool {
    if builtin_meta(name).is_some() {
        return true;
    }
    is_safe_mcp_name(name)
}

/// Validate the shape of a dynamic `mcp__server__tool` name.
pub fn is_safe_mcp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("mcp__") else {
        return false;
    };
    if rest.len() > 128 || !rest.contains("__") {
        return false;
    }
    rest.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !rest.starts_with('_')
        && !rest.ends_with('_')
}

/// Whether a tool name is safe for a pipeline step: no whitespace, no control
/// characters, bounded and known.
pub fn is_safe_step_tool(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && is_known_tool_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_metadata_covers_workspace_tools_and_is_unique() {
        let metas = builtin_metadata();
        let mut names: Vec<_> = metas.iter().map(|m| m.name.clone()).collect();
        let total = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), total, "duplicate metadata names");
        for expected in [
            "read_file",
            "list_dir",
            "session_search",
            "status",
            "write_file",
            "patch_file",
            "terminal",
            "pipeline",
            "git_status",
            "run_preset",
        ] {
            assert!(builtin_meta(expected).is_some(), "missing {expected}");
        }
        assert!(builtin_meta("write_file").unwrap().requires_approval);
        assert_eq!(
            builtin_meta("external_runner").unwrap().locality,
            ToolLocality::OffDevice
        );
    }

    #[test]
    fn mcp_name_shape_is_validated() {
        assert!(is_known_tool_name("mcp__files__read_file"));
        assert!(is_known_tool_name("mcp__my_server__do_thing"));
        assert!(!is_known_tool_name("mcp__files"));
        assert!(!is_known_tool_name("mcp__a__b c"));
        assert!(!is_known_tool_name("mcp_____x"));
        assert!(!is_known_tool_name("__import__"));
        assert!(!is_known_tool_name(""));
    }
}
