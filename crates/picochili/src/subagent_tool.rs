//! Optional `delegate` tool backed by `pico_agent::subagent::SubAgentRunner`.
//!
//! The sub-agent runs on its own thread with a private current-thread Tokio
//! runtime so the synchronous [`pico_agent::ToolExecutor`] surface can drive
//! the async runner without blocking the parent runtime. Each child receives a
//! typed per-run toolset, an authorized provider/model override, an isolated
//! workspace/session/cwd and, for owner-approved engineering toolsets, approval
//! routing to the parent owner broker. Read-only remains the conservative
//! default; delegation tools are always denied by `FilteredToolExecutor` and
//! the parent's exposed tool set is intersected with the child allowlist.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use pico_agent::resources::Reservation;
use pico_agent::subagent::{
    is_delegation_tool_name, validate_relative_subdir, AgentToolset, ApprovalRoute,
    DelegationBudget, RunControl, SubAgentCheckpoint, SubAgentRunner, SubAgentSpec, SubAgentStop,
    DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES, MAX_SUBAGENT_TURNS,
};
use pico_agent::turn::bound_tool_output;
use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec};
use pico_store::fsutil::ensure_dir_700;
use serde_json::{json, Value};

use crate::adapters::{build_model_client_for, http_client_with_ca};
use crate::agent_tools::build_agent_tools;
use crate::approvals::WriteGate;
use crate::config::Config;
use crate::paths::RuntimePaths;

/// Default read-only workspace tools exposed to a delegated sub-agent.
pub const DEFAULT_READ_ONLY_TOOLS: [&str; 4] =
    ["read_file", "list_dir", "session_search", "status"];

/// Maximum bytes of delegated output returned to the parent model.
pub const MAX_DELEGATE_OUTPUT_BYTES: usize = 8192;
/// Default parent-workspace directory for isolated child workspaces.
pub const DEFAULT_CHILD_ROOT_SUBDIR: &str = ".picochili/agents";
/// Maximum bytes of a delegated task prompt.
pub const MAX_DELEGATE_TASK_BYTES: usize = pico_agent::context::MAX_USER_INPUT_BYTES;

const DELEGATE_SYSTEM_PROMPT: &str = "You are a delegated sub-agent working for PicoChili. \
Complete the assigned task using only the provided tools, stay within the requested software \
scope, stay within your confined workspace, do not attempt to delegate further, and finish \
with a concise summary of findings.";

static CHILD_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Tool specification for the `delegate` tool.
pub fn delegate_spec() -> ToolSpec {
    ToolSpec::new(
        "delegate",
        "Delegate a bounded task to a sub-agent with an authorized typed toolset and return its concise summary.",
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Optional sub-agent name"},
                "task": {"type": "string", "description": "Task for the sub-agent"},
                "toolset": {
                    "type": "string",
                    "enum": ["read_only", "research", "reviewer", "engineering"],
                    "description": "Typed per-run toolset (default read_only; owner config must authorize it)"
                },
                "model": {"type": "string", "description": "Optional authorized model override"},
                "provider": {"type": "string", "description": "Optional authorized provider identity"},
                "workspace_subdir": {"type": "string", "description": "Optional confined workspace subdirectory relative to the parent root"},
                "cwd": {"type": "string", "description": "Optional confined child working directory"},
                "session_id": {"type": "string", "description": "Optional isolated child session id"},
                "profile": {"type": "string", "description": "Optional named, versioned agent profile"}
            },
            "required": ["task"],
            "additionalProperties": false
        }),
    )
}

/// Parsed typed request for one delegated run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateRequest {
    pub name: String,
    pub task: String,
    pub toolset: AgentToolset,
    /// True when the caller explicitly provided a toolset (used to reject
    /// profile conflicts instead of silently widening).
    pub explicit_toolset: bool,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub workspace_subdir: Option<String>,
    pub cwd_subdir: Option<String>,
    pub session_id: Option<String>,
    pub profile: Option<String>,
}

impl Default for DelegateRequest {
    fn default() -> Self {
        Self {
            name: "subagent".to_string(),
            task: String::new(),
            toolset: AgentToolset::ReadOnly,
            explicit_toolset: false,
            model: None,
            provider: None,
            workspace_subdir: None,
            cwd_subdir: None,
            session_id: None,
            profile: None,
        }
    }
}

/// Resolve the typed toolset authorization for this owner configuration.
/// `read_only` is always the conservative baseline; every other toolset must be
/// explicitly authorized in `[tools.subagent] allowed_toolsets`.
pub fn authorize_toolset(config: &Config, toolset: AgentToolset) -> Result<(), String> {
    if toolset == AgentToolset::ReadOnly {
        return Ok(());
    }
    let authorized = config
        .tools
        .subagent
        .allowed_toolsets
        .iter()
        .filter_map(|entry| AgentToolset::parse(entry))
        .any(|allowed| allowed == toolset);
    if authorized {
        Ok(())
    } else {
        Err(format!(
            "toolset `{}` is not authorized by tools.subagent.allowed_toolsets",
            toolset.as_str()
        ))
    }
}

/// Authorize an optional provider/model override against the configured parent
/// provider and the owner allowlists. Runs before any network, process or file
/// effect.
pub fn authorize_model_override(
    config: &Config,
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<(), String> {
    let configured = &config.provider;
    if let Some(provider) = provider {
        let provider = provider.trim();
        if provider.is_empty() || provider.len() > 128 || provider.contains('\0') {
            return Err(
                "provider override must be a non-empty identity (<= 128 bytes)".to_string(),
            );
        }
        let matches_kind = provider.eq_ignore_ascii_case(configured.kind.trim());
        let matches_preset = configured
            .preset
            .as_deref()
            .is_some_and(|preset| provider.eq_ignore_ascii_case(preset.trim()));
        if !matches_kind && !matches_preset {
            return Err(format!(
                "provider override `{provider}` is not the configured provider"
            ));
        }
        if !config.tools.subagent.allowed_providers.is_empty()
            && !config
                .tools
                .subagent
                .allowed_providers
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(provider))
        {
            return Err(format!(
                "provider override `{provider}` is not authorized by tools.subagent.allowed_providers"
            ));
        }
    }
    if let Some(model) = model {
        let model = model.trim();
        if model.is_empty() || model.len() > 128 || model.contains('\0') {
            return Err("model override must be a non-empty model id (<= 128 bytes)".to_string());
        }
        let same = model == configured.model.trim();
        let listed = config
            .tools
            .subagent
            .allowed_models
            .iter()
            .any(|allowed| allowed == model);
        if !same && !listed {
            return Err(format!(
                "model override `{model}` is not authorized by tools.subagent.allowed_models"
            ));
        }
    }
    Ok(())
}

/// Parse typed `delegate` arguments.
pub fn parse_delegate_request(arguments_json: &str) -> Result<DelegateRequest, String> {
    let value: Value = serde_json::from_str(arguments_json)
        .map_err(|e| format!("invalid delegate arguments JSON: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "delegate arguments must be a JSON object".to_string())?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "name"
                | "task"
                | "toolset"
                | "model"
                | "provider"
                | "workspace_subdir"
                | "cwd"
                | "session_id"
                | "profile"
        ) {
            return Err(format!("unknown field `{key}` for delegate"));
        }
    }
    let task = object
        .get("task")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|task| !task.is_empty())
        .ok_or_else(|| "delegate requires a non-empty `task` string".to_string())?;
    if task.len() > MAX_DELEGATE_TASK_BYTES {
        return Err("delegate `task` exceeds the user input limit".to_string());
    }
    let name = optional_string(object, "name")?
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "subagent".to_string());
    let toolset_value = optional_string(object, "toolset")?;
    let toolset = match &toolset_value {
        Some(value) => AgentToolset::parse(value)
            .ok_or_else(|| format!("unknown delegate toolset `{value}`"))?,
        None => AgentToolset::ReadOnly,
    };
    let mut request = DelegateRequest {
        name,
        task: task.to_string(),
        toolset,
        explicit_toolset: toolset_value.is_some(),
        model: optional_string(object, "model")?.map(|s| s.trim().to_string()),
        provider: optional_string(object, "provider")?.map(|s| s.trim().to_string()),
        workspace_subdir: optional_string(object, "workspace_subdir")?,
        cwd_subdir: optional_string(object, "cwd")?,
        session_id: optional_string(object, "session_id")?,
        profile: optional_string(object, "profile")?.map(|s| s.trim().to_string()),
    };
    if let Some(subdir) = &request.workspace_subdir {
        validate_relative_subdir("delegate `workspace_subdir`", subdir)?;
    }
    if let Some(cwd) = &request.cwd_subdir {
        validate_relative_subdir("delegate `cwd`", cwd)?;
    }
    if let Some(session) = &request.session_id {
        validate_session_id(session)?;
    }
    if request.model.as_deref().is_some_and(str::is_empty)
        || request.provider.as_deref().is_some_and(str::is_empty)
    {
        return Err("delegate `model`/`provider` must not be empty when provided".to_string());
    }
    request.model = request.model.filter(|v| !v.trim().is_empty());
    request.provider = request.provider.filter(|v| !v.trim().is_empty());
    Ok(request)
}

fn optional_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("delegate `{key}` must be a string")),
    }
}

/// Parse and validate the legacy `(name, task)` pair.
pub fn parse_delegate_args(arguments_json: &str) -> Result<(String, String), String> {
    let request = parse_delegate_request(arguments_json)?;
    Ok((request.name, request.task))
}

/// Validate a child session id.
pub fn validate_session_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 128 {
        return Err("delegate `session_id` must be 1..=128 characters".to_string());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err("delegate `session_id` contains unsafe characters".to_string());
    }
    Ok(())
}

fn allowed_tools_for_toolset(config: &Config, toolset: AgentToolset) -> Vec<String> {
    let requested: Vec<String> = toolset
        .tool_names()
        .iter()
        .map(|tool| (*tool).to_string())
        .collect();
    if config.tools.subagent.allowed_tools.is_empty() {
        return requested;
    }
    let configured: Vec<String> = config
        .tools
        .subagent
        .allowed_tools
        .iter()
        .filter(|tool| !is_delegation_tool_name(tool))
        .map(|tool| tool.to_ascii_lowercase())
        .collect();
    requested
        .into_iter()
        .filter(|tool| configured.iter().any(|allowed| allowed == tool))
        .collect()
}

/// Resolve the default sub-agent specification (RO toolset) from config.
pub fn subagent_spec_from_config(config: &Config, name: &str) -> SubAgentSpec {
    let sub = &config.tools.subagent;
    let max_turns = sub.max_turns.clamp(1, MAX_SUBAGENT_TURNS);
    let max_calls = sub.max_total_tool_calls.max(1);
    let toolset = AgentToolset::ReadOnly;
    let allowed = allowed_tools_for_toolset(config, toolset);
    SubAgentSpec::new(name, DELEGATE_SYSTEM_PROMPT)
        .with_max_turns(max_turns)
        .with_max_tool_calls(max_calls)
        .with_toolset(toolset)
        .with_allowed_tools(allowed)
        .with_max_output_bytes(DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES)
}

/// Build a validated [`SubAgentSpec`] from a typed per-run request. All
/// authorization checks happen here, before any network/process/file effect.
pub fn subagent_spec_from_request(
    config: &Config,
    request: &DelegateRequest,
    profile_system_prompt: Option<&str>,
) -> Result<SubAgentSpec, String> {
    subagent_spec_from_resolved(config, request, profile_system_prompt, None)
}

/// Build a validated spec including optional resolved profile overrides. The
/// profile can only narrow the parent config limits and tool policy.
pub fn subagent_spec_from_resolved(
    config: &Config,
    request: &DelegateRequest,
    profile_system_prompt: Option<&str>,
    resolved: Option<&crate::agent_profiles::ResolvedProfile>,
) -> Result<SubAgentSpec, String> {
    authorize_toolset(config, request.toolset)?;
    authorize_model_override(
        config,
        request.provider.as_deref(),
        request.model.as_deref(),
    )?;
    if let Some(subdir) = &request.workspace_subdir {
        validate_relative_subdir("delegate `workspace_subdir`", subdir)?;
    }
    if let Some(cwd) = &request.cwd_subdir {
        validate_relative_subdir("delegate `cwd`", cwd)?;
    }
    if let Some(session) = &request.session_id {
        validate_session_id(session)?;
    }
    if let Some(namespace) = resolved.and_then(|r| r.memory_namespace.as_deref()) {
        validate_memory_namespace(namespace)?;
    }
    let max_turns = resolved
        .map(|run| run.max_turns)
        .unwrap_or(config.tools.subagent.max_turns)
        .min(config.tools.subagent.max_turns.clamp(1, MAX_SUBAGENT_TURNS))
        .max(1);
    let max_calls = resolved
        .map(|run| run.max_tool_calls)
        .unwrap_or(config.tools.subagent.max_total_tool_calls)
        .min(config.tools.subagent.max_total_tool_calls.max(1))
        .max(1);
    let max_output = resolved
        .map(|run| run.max_output_bytes)
        .unwrap_or(DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES)
        .min(DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES);
    let mut allowed = allowed_tools_for_toolset(config, request.toolset);
    if let Some(run) = resolved {
        if !run.allowed_tools.is_empty() {
            let restricted: Vec<String> = run
                .allowed_tools
                .iter()
                .map(|tool| tool.to_ascii_lowercase())
                .collect();
            allowed.retain(|tool| restricted.iter().any(|allowed| allowed == tool));
        }
    }
    let approval_route = if request.toolset.is_read_only() {
        ApprovalRoute::Denied
    } else {
        ApprovalRoute::Owner
    };
    let mut spec = SubAgentSpec::new(
        &request.name,
        resolved
            .map(|run| run.instructions.as_str())
            .or(profile_system_prompt)
            .unwrap_or(DELEGATE_SYSTEM_PROMPT),
    )
    .with_max_turns(max_turns)
    .with_max_tool_calls(max_calls)
    .with_toolset(request.toolset)
    .with_allowed_tools(allowed)
    .with_max_output_bytes(max_output)
    .with_model_override(request.provider.clone(), request.model.clone())
    .with_approval_route(approval_route);
    if let Some(subdir) = &request.workspace_subdir {
        spec = spec.with_workspace_subdir(subdir.clone());
    }
    if let Some(cwd) = &request.cwd_subdir {
        spec = spec.with_cwd_subdir(cwd.clone());
    }
    if let Some(session) = &request.session_id {
        spec = spec.with_session_id(session.clone());
    }
    if let Some(run) = resolved {
        if let Some(namespace) = &run.memory_namespace {
            spec = spec.with_memory_namespace(namespace.clone());
        }
        spec = spec.with_profile(run.name.clone());
    }
    Ok(spec)
}

/// Prepared, isolated child execution context.
#[derive(Clone)]
pub struct ChildContext {
    pub child_id: String,
    pub session_id: String,
    pub config: Config,
    pub paths: RuntimePaths,
    pub workspace_root: PathBuf,
    pub gate: WriteGate,
}

impl std::fmt::Debug for ChildContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildContext")
            .field("child_id", &self.child_id)
            .field("session_id", &self.session_id)
            .field("workspace_root", &self.workspace_root)
            .finish_non_exhaustive()
    }
}

fn safe_child_component(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= 24 {
            break;
        }
    }
    if out.is_empty() {
        out.push_str("subagent");
    }
    out
}

/// Create `rel` under `parent_root` without following symlinks; returns the
/// canonical confined directory. Existing symlink components fail closed.
fn confined_dir(parent_root: &Path, rel: &str, label: &str) -> Result<PathBuf, String> {
    validate_relative_subdir(label, rel)?;
    let canonical_parent = std::fs::canonicalize(parent_root).map_err(|err| {
        format!(
            "cannot canonicalize parent workspace {}: {err}",
            parent_root.display()
        )
    })?;
    let mut current = canonical_parent.clone();
    for component in Path::new(rel.trim()).components() {
        let Component::Normal(part) = component else {
            return Err(format!("{label} must contain only normal path components"));
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "{label} refuses symlink path component {}",
                        current.display()
                    ));
                }
                if !meta.is_dir() {
                    return Err(format!(
                        "{label} path component {} is not a directory",
                        current.display()
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current).map_err(|e| {
                    format!(
                        "cannot create {} component {}: {e}",
                        label,
                        current.display()
                    )
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ =
                        std::fs::set_permissions(&current, std::fs::Permissions::from_mode(0o700));
                }
            }
            Err(err) => {
                return Err(format!(
                    "cannot inspect {} component {}: {err}",
                    label,
                    current.display()
                ));
            }
        }
    }
    let canonical = std::fs::canonicalize(&current)
        .map_err(|e| format!("cannot canonicalize {label} {}: {e}", current.display()))?;
    if !canonical.starts_with(&canonical_parent) {
        return Err(format!(
            "{label} {} escapes the parent workspace",
            canonical.display()
        ));
    }
    ensure_dir_700(&canonical)
        .map_err(|e| format!("cannot secure {label} {}: {e}", canonical.display()))?;
    Ok(canonical)
}

/// Build the isolated workspace/session/cwd configuration for one child.
/// Applies the read-only default gate and routes engineering approvals to the
/// owner only when explicitly authorized. No file effect happens before the
/// authorization checks in [`subagent_spec_from_request`].
pub fn prepare_child_context(
    config: &Config,
    paths: &RuntimePaths,
    name: &str,
    spec: &SubAgentSpec,
    parent_gate: &WriteGate,
) -> Result<ChildContext, String> {
    authorize_toolset(config, spec.toolset)?;
    authorize_model_override(config, spec.provider.as_deref(), spec.model.as_deref())?;
    std::fs::create_dir_all(&config.workspace).map_err(|err| {
        format!(
            "cannot create parent workspace {}: {err}",
            config.workspace.display()
        )
    })?;
    let seq = CHILD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let child_id = format!(
        "{}-{}-{}",
        safe_child_component(name),
        std::process::id(),
        seq
    );
    let session_id = spec.session_id.clone().unwrap_or_else(|| child_id.clone());

    let workspace_subdir = match &spec.workspace_subdir {
        Some(subdir) => subdir.clone(),
        None => {
            let root_subdir = config
                .tools
                .subagent
                .child_root_subdir
                .as_deref()
                .unwrap_or(DEFAULT_CHILD_ROOT_SUBDIR);
            validate_relative_subdir("tools.subagent.child_root_subdir", root_subdir)?;
            format!("{}/{}", root_subdir.trim().trim_end_matches('/'), child_id)
        }
    };
    let child_workspace = confined_dir(&config.workspace, &workspace_subdir, "child workspace")?;
    if let Some(cwd) = &spec.cwd_subdir {
        confined_dir(&child_workspace, cwd, "child cwd")?;
    }

    let mut child_config = config.clone();
    child_config.workspace = child_workspace.clone();
    child_config.data_dir = paths.data_dir.join("agents").join(&child_id).join("data");
    child_config.tools.subagent.enabled = false;
    child_config.tools.orchestra.enabled = false;
    child_config.tools.terminal.cwd_subdir = spec.cwd_subdir.clone();
    if !(config.tools.subagent.allow_mcp && spec.toolset == AgentToolset::Engineering) {
        child_config.mcp.servers.clear();
    }
    if let Some(model) = &spec.model {
        child_config.provider.model = model.clone();
    }
    ensure_dir_700(&child_config.data_dir).map_err(|err| {
        format!(
            "cannot create isolated child data dir {}: {err}",
            child_config.data_dir.display()
        )
    })?;
    let mut child_paths = RuntimePaths::from_config(&child_config);
    if let Some(namespace) = &spec.memory_namespace {
        validate_memory_namespace(namespace)?;
        let memory_dir = paths.data_dir.join("agent-memory").join(namespace);
        ensure_dir_700(&memory_dir).map_err(|err| {
            format!(
                "cannot create memory namespace {}: {err}",
                memory_dir.display()
            )
        })?;
        child_paths.memory_dir = memory_dir.clone();
        child_paths.memory_md = memory_dir.join("MEMORY.md");
        child_paths.user_md = memory_dir.join("USER.md");
    }

    let gate = if spec.toolset.is_read_only() || spec.approval_route != ApprovalRoute::Owner {
        WriteGate::Denied
    } else {
        parent_gate.clone()
    };
    Ok(ChildContext {
        child_id,
        session_id,
        config: child_config,
        paths: child_paths,
        workspace_root: child_workspace,
        gate,
    })
}

/// Validate a private per-profile memory namespace.
pub fn validate_memory_namespace(namespace: &str) -> Result<(), String> {
    if namespace.is_empty() || namespace.len() > 32 {
        return Err("memory namespace must be 1..=32 characters".to_string());
    }
    if !namespace
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err("memory namespace must match [a-z0-9_-]{1,32}".to_string());
    }
    Ok(())
}

pub(crate) struct WorkerOutcome {
    pub(crate) summary: String,
    pub(crate) turns: u32,
    pub(crate) tool_calls: u32,
    pub(crate) stopped: SubAgentStop,
    pub(crate) child_id: String,
    pub(crate) session_id: String,
}

/// Real durable-registry backend: runs one sub-agent job through the existing
/// sub-agent/turn pipeline with an isolated child context and configured bounds.
pub struct RealAgentRunBackend {
    config: Config,
    paths: RuntimePaths,
}

impl RealAgentRunBackend {
    pub fn new(config: Config, paths: RuntimePaths) -> Self {
        Self { config, paths }
    }
}

impl crate::agent_runs::AgentRunBackend for RealAgentRunBackend {
    fn run(&self, job: crate::agent_runs::AgentRunJob) -> crate::agent_runs::AgentRunOutcome {
        let crate::agent_runs::AgentRunJob {
            name,
            task,
            spec,
            cancel,
            steer,
            resume,
            timeout_secs,
            progress,
            on_checkpoint,
            on_steer_applied,
            ..
        } = job;
        let max_calls = self.config.tools.subagent.max_total_tool_calls.max(1);
        let context = match prepare_child_context(
            &self.config,
            &self.paths,
            &name,
            &spec,
            &WriteGate::Denied,
        ) {
            Ok(context) => context,
            Err(message) => {
                return crate::agent_runs::AgentRunOutcome {
                    status: crate::agent_runs::AgentRunStatus::Failed,
                    summary: String::new(),
                    turns: 0,
                    tool_calls: 0,
                    last_tool: None,
                    terminal_reason: Some(message),
                }
            }
        };
        let control = RunControl {
            cancel,
            steer,
            deadline: None,
            resume,
        };
        let mut on_checkpoint_hook = |checkpoint: &SubAgentCheckpoint| {
            progress(crate::agent_runs::AgentProgress {
                turns: checkpoint.turns,
                tool_calls: checkpoint.tool_calls,
                last_tool: checkpoint.last_tool.clone(),
                blocked: false,
            });
            on_checkpoint(checkpoint.clone());
        };
        let mut on_steer_hook = |seq: u64| on_steer_applied(seq);
        match run_subagent_controlled(
            &context,
            &spec,
            &task,
            max_calls,
            control,
            Some(timeout_secs),
            None,
            &mut on_checkpoint_hook,
            &mut on_steer_hook,
        ) {
            Ok(outcome) => crate::agent_runs::AgentRunOutcome::from_subagent(
                pico_agent::subagent::SubAgentResult {
                    name,
                    summary: outcome.summary,
                    turns: outcome.turns,
                    tool_calls: outcome.tool_calls,
                    stopped: outcome.stopped,
                },
            ),
            Err(message) => crate::agent_runs::AgentRunOutcome {
                status: crate::agent_runs::AgentRunStatus::Failed,
                summary: String::new(),
                turns: 0,
                tool_calls: 0,
                last_tool: None,
                terminal_reason: Some(message),
            },
        }
    }
}

/// Run a sub-agent task synchronously through the existing sub-agent/turn
/// pipeline, returning the bounded formatted summary.
pub(crate) fn execute_subagent(
    config: &Config,
    paths: &RuntimePaths,
    name: &str,
    task: &str,
    spec: &SubAgentSpec,
    gate: &WriteGate,
    reservation: Option<Arc<Mutex<Reservation>>>,
) -> Result<String, String> {
    let max_calls = config.tools.subagent.max_total_tool_calls.max(1);
    let spec = spec.clone();
    let context = prepare_child_context(config, paths, name, &spec, gate)?;

    let (tx, rx) = mpsc::sync_channel::<Result<WorkerOutcome, String>>(1);
    let thread_name = format!("picochili-subagent-{name}");
    let task = task.to_string();
    let spawned = std::thread::Builder::new()
        .name(thread_name.chars().take(32).collect())
        .spawn(move || {
            let outcome = run_worker(&context, &spec, &task, max_calls, reservation);
            let _ = tx.send(outcome);
        });
    if let Err(err) = spawned {
        return Err(format!("cannot spawn sub-agent thread: {err}"));
    }
    let outcome = match rx.recv() {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(message)) => return Err(message),
        Err(_) => return Err("sub-agent thread exited unexpectedly".to_string()),
    };
    if let SubAgentStop::Error(message) = &outcome.stopped {
        return Err(format!("sub-agent failed: {message}"));
    }
    let mut text = outcome.summary.clone();
    if !matches!(outcome.stopped, SubAgentStop::Completed) {
        text.push_str(&format!("\n[stopped: {}]", outcome.stopped));
    }
    text.push_str(&format!(
        "\n[turns={} tool_calls={} agent={} session={} child={}]",
        outcome.turns, outcome.tool_calls, name, outcome.session_id, outcome.child_id
    ));
    Ok(bound_tool_output(&text, MAX_DELEGATE_OUTPUT_BYTES))
}

/// Run the `delegate` tool synchronously with the conservative denied gate.
pub fn run_delegate(config: &Config, paths: &RuntimePaths, arguments_json: &str) -> ToolOutcome {
    run_delegate_with_gate(config, paths, arguments_json, &WriteGate::Denied)
}

/// Run the `delegate` tool synchronously, routing privileged toolsets through
/// the parent write gate.
pub fn run_delegate_with_gate(
    config: &Config,
    paths: &RuntimePaths,
    arguments_json: &str,
    gate: &WriteGate,
) -> ToolOutcome {
    let parsed = match parse_delegate_request(arguments_json) {
        Ok(parsed) => parsed,
        Err(message) => return ToolOutcome::Err(message),
    };
    let (request, resolved, store) = if parsed.profile.is_some() {
        let store = match crate::agent_profiles::ProfileStore::new(&paths.data_dir) {
            Ok(store) => store,
            Err(message) => return ToolOutcome::Denied(message),
        };
        let (request, run) = match store.apply_to_request(config, &parsed) {
            Ok(resolved) => resolved,
            Err(message) => return ToolOutcome::Denied(message),
        };
        (request, run, Some(store))
    } else {
        (parsed, None, None)
    };
    let spec = match subagent_spec_from_resolved(config, &request, None, resolved.as_ref()) {
        Ok(spec) => spec,
        Err(message) => return ToolOutcome::Denied(message),
    };
    let outcome = execute_subagent(
        config,
        paths,
        &request.name,
        &request.task,
        &spec,
        gate,
        None,
    );
    let task_ref = crate::agent_profiles::new_task_ref("delegate");
    let result_ref = crate::agent_profiles::result_reference(&task_ref, &request.name);
    if let (Some(store), Some(profile)) = (&store, request.profile.as_deref()) {
        let status = if outcome.is_ok() {
            "completed"
        } else {
            "failed"
        };
        let _ = store.record_link(
            profile,
            &task_ref,
            request.session_id.as_deref().unwrap_or("isolated"),
            &result_ref,
            status,
        );
    }
    match outcome {
        Ok(mut text) => {
            text.push_str(&format!("\n[result_ref={result_ref}]"));
            ToolOutcome::Ok(bound_tool_output(&text, MAX_DELEGATE_OUTPUT_BYTES))
        }
        Err(message) => ToolOutcome::Err(message),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    context: &ChildContext,
    spec: &SubAgentSpec,
    task: &str,
    max_calls: u32,
    reservation: Option<Arc<Mutex<Reservation>>>,
) -> Result<WorkerOutcome, String> {
    let mut on_checkpoint = |_checkpoint: &SubAgentCheckpoint| {};
    let mut on_steer = |_seq: u64| {};
    run_subagent_controlled(
        context,
        spec,
        task,
        max_calls,
        RunControl::new(pico_agent::CancelToken::new()),
        None,
        reservation,
        &mut on_checkpoint,
        &mut on_steer,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_subagent_controlled(
    context: &ChildContext,
    spec: &SubAgentSpec,
    task: &str,
    max_calls: u32,
    mut control: RunControl,
    timeout_secs: Option<u64>,
    reservation: Option<Arc<Mutex<Reservation>>>,
    on_checkpoint: &mut dyn FnMut(&SubAgentCheckpoint),
    on_steer: &mut dyn FnMut(u64),
) -> Result<WorkerOutcome, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot create sub-agent runtime: {e}"))?;
    let http = http_client_with_ca(context.config.provider.ca_file.as_deref())?;
    let model = runtime.block_on(build_model_client_for(&context.config, &http, None))?;
    let mut tools = build_agent_tools(&context.config, &context.paths, context.gate.clone())
        .map_err(|e| format!("cannot build sub-agent tools: {}", e.message))?;
    // A fresh bounded budget is created for every run, including continuations.
    let max_turns = spec.max_turns.clamp(1, MAX_SUBAGENT_TURNS);
    let budget = Arc::new(Mutex::new(DelegationBudget::new(max_turns, max_calls)));
    let mut runner = SubAgentRunner::new(budget);
    if let Some(reservation) = reservation {
        runner = runner.with_reservation(reservation);
    }
    let result = runtime.block_on(async move {
        if let Some(secs) = timeout_secs {
            control.deadline =
                Some(tokio::time::Instant::now() + std::time::Duration::from_secs(secs.max(1)));
        }
        runner
            .run_controlled(
                spec,
                task,
                model.as_ref(),
                &mut tools as &mut dyn ToolExecutor,
                &control,
                on_checkpoint,
                on_steer,
                &mut |_| {},
            )
            .await
    });
    Ok(WorkerOutcome {
        summary: result.summary,
        turns: result.turns,
        tool_calls: result.tool_calls,
        stopped: result.stopped,
        child_id: context.child_id.clone(),
        session_id: context.session_id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::ApprovalBroker;
    use std::path::Path;

    fn base_config(_extra: &str) -> Config {
        let _ = _extra;
        Config::parse_str(
            r#"schema_version = 1
data_dir = "/tmp/picochili-subagent-data"
workspace = "/tmp/picochili-subagent-work"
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
"#,
        )
        .unwrap()
    }

    fn config_with_dir(root: &Path, extra: &str) -> Config {
        Config::parse_str(&format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
preset = "openrouter"
base_url = "https://llm.internalhost.net/v1"
model = "parent-model"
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
{extra}
"#,
            root.join("data").display(),
            root.join("work").display()
        ))
        .unwrap()
    }

    #[test]
    fn delegate_spec_requires_task_and_is_not_exposed_by_default() {
        let config = base_config("");
        assert!(!config.tools.subagent.enabled);
        let spec = delegate_spec();
        assert_eq!(spec.name, "delegate");
        assert_eq!(spec.parameters["required"], json!(["task"]));
        let sub = subagent_spec_from_config(&config, "worker");
        assert_eq!(sub.max_turns, 4);
        assert_eq!(sub.allowed_tools, DEFAULT_READ_ONLY_TOOLS);
        assert_eq!(sub.max_output_bytes, MAX_DELEGATE_OUTPUT_BYTES);
        assert_eq!(sub.toolset, AgentToolset::ReadOnly);
        assert_eq!(sub.approval_route, ApprovalRoute::Denied);
    }

    #[test]
    fn subagent_config_clamps_turns_and_filters_delegation_tools() {
        let _ = base_config("");
        let config = Config::parse_str(
            r#"schema_version = 1
data_dir = "/tmp/d"
workspace = "/tmp/w"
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
[tools.subagent]
enabled = true
max_turns = 99
max_total_tool_calls = 7
allowed_tools = ["read_file", "delegate", "spawn_subagent", "status"]
"#,
        )
        .unwrap();
        let spec = subagent_spec_from_config(&config, "worker");
        assert_eq!(spec.max_turns, MAX_SUBAGENT_TURNS);
        assert_eq!(
            spec.allowed_tools,
            vec!["read_file".to_string(), "status".to_string()]
        );
    }

    #[test]
    fn delegate_arguments_require_non_empty_task() {
        assert!(parse_delegate_args(r#"{"task":"do it"}"#).is_ok());
        assert_eq!(
            parse_delegate_args(r#"{"task":" do it ","name":"n"}"#).unwrap(),
            ("n".to_string(), "do it".to_string())
        );
        assert!(parse_delegate_args("{}").is_err());
        assert!(parse_delegate_args(r#"{"task":"  "}"#).is_err());
        assert!(parse_delegate_args("not json").is_err());
        assert!(parse_delegate_args("[]").is_err());
    }

    #[test]
    fn typed_toolset_authorization_is_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_with_dir(
            tmp.path(),
            r#"[tools.subagent]
enabled = true
allowed_toolsets = ["research", "reviewer"]
allowed_models = ["child-model"]
"#,
        );
        assert!(authorize_toolset(&config, AgentToolset::ReadOnly).is_ok());
        assert!(authorize_toolset(&config, AgentToolset::Research).is_ok());
        assert!(authorize_toolset(&config, AgentToolset::Reviewer).is_ok());
        let denied = authorize_toolset(&config, AgentToolset::Engineering).unwrap_err();
        assert!(denied.contains("engineering"), "{denied}");

        let request = parse_delegate_request(
            r#"{"task":"edit","toolset":"engineering","model":"child-model"}"#,
        )
        .unwrap();
        let err = subagent_spec_from_request(&config, &request, None).unwrap_err();
        assert!(err.contains("engineering"), "{err}");
        assert!(!tmp.path().join("work").exists());
    }

    #[test]
    fn model_and_provider_overrides_require_authorization() {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_with_dir(
            tmp.path(),
            r#"[tools.subagent]
enabled = true
allowed_toolsets = ["research", "engineering"]
allowed_models = ["child-model"]
allowed_providers = ["openrouter"]
"#,
        );
        assert!(authorize_model_override(&config, None, None).is_ok());
        assert!(authorize_model_override(&config, Some("openrouter"), Some("child-model")).is_ok());
        // Same configured model is always permitted.
        assert!(authorize_model_override(&config, None, Some("parent-model")).is_ok());
        let unauthorized_model =
            authorize_model_override(&config, None, Some("other-model")).unwrap_err();
        assert!(
            unauthorized_model.contains("allowed_models"),
            "{unauthorized_model}"
        );
        let unauthorized_provider =
            authorize_model_override(&config, Some("evil"), None).unwrap_err();
        assert!(
            unauthorized_provider.contains("not the configured provider"),
            "{unauthorized_provider}"
        );
        let request =
            parse_delegate_request(r#"{"task":"x","toolset":"research","model":"other-model"}"#)
                .unwrap();
        let err = subagent_spec_from_request(&config, &request, None).unwrap_err();
        assert!(err.contains("allowed_models"), "{err}");
    }

    #[test]
    fn research_child_receives_enabled_web_tools_only() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        let config = config_with_dir(
            tmp.path(),
            r#"[tools.subagent]
enabled = true
allowed_toolsets = ["research"]
allowed_models = ["child-model"]
[tools.web]
enabled = true
"#,
        );
        let request = parse_delegate_request(
            r#"{"task":"search","toolset":"research","model":"child-model"}"#,
        )
        .unwrap();
        let spec = subagent_spec_from_request(&config, &request, None).unwrap();
        assert_eq!(spec.toolset, AgentToolset::Research);
        assert_eq!(spec.model.as_deref(), Some("child-model"));
        assert!(spec.allowed_tools.contains(&"web_fetch".to_string()));
        assert!(!spec.allowed_tools.contains(&"write_file".to_string()));

        let paths = RuntimePaths::from_config(&config);
        let context =
            prepare_child_context(&config, &paths, "research", &spec, &WriteGate::Denied).unwrap();
        assert_eq!(context.config.provider.model, "child-model");
        // Child has its own workspace/data directory under the parent root.
        assert!(context
            .workspace_root
            .starts_with(std::fs::canonicalize(&config.workspace).unwrap()));
        assert_ne!(context.config.data_dir, config.data_dir);
        assert!(context.paths.sessions_dir.starts_with(&config.data_dir));
        // MCP servers are cleared for research unless explicitly allowed.
        assert!(context.config.mcp.servers.is_empty());
        assert!(matches!(context.gate, WriteGate::Denied));
        let mut tools =
            build_agent_tools(&context.config, &context.paths, context.gate.clone()).unwrap();
        let allowed = spec.effective_allowed_tools();
        assert!(!allowed.contains(&"write_file".to_string()));
        let filtered = pico_agent::subagent::FilteredToolExecutor::new(&mut tools, &allowed);
        let names: Vec<String> = pico_agent::ToolExecutor::specs(&filtered)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert!(names.contains(&"web_fetch".to_string()), "{names:?}");
        assert!(!names.contains(&"write_file".to_string()), "{names:?}");
    }

    #[test]
    fn reviewer_is_confined_to_child_workspace_and_symlinks_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::write(work.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        let config = config_with_dir(
            tmp.path(),
            r#"[tools.subagent]
enabled = true
allowed_toolsets = ["reviewer"]
"#,
        );
        let request = parse_delegate_request(
            r#"{"task":"review","toolset":"reviewer","workspace_subdir":"src"}"#,
        )
        .unwrap();
        let spec = subagent_spec_from_request(&config, &request, None).unwrap();
        let paths = RuntimePaths::from_config(&config);
        let context =
            prepare_child_context(&config, &paths, "reviewer", &spec, &WriteGate::Denied).unwrap();
        let mut tools =
            build_agent_tools(&context.config, &context.paths, context.gate.clone()).unwrap();
        let outcome = tools.execute("read_file", r#"{"path":"lib.rs"}"#);
        assert!(matches!(outcome, ToolOutcome::Ok(_)), "{outcome:?}");
        let escape = tools.execute("read_file", r#"{"path":"../secret.txt"}"#);
        assert!(matches!(escape, ToolOutcome::Denied(_)), "{escape:?}");
        // A symlink inside the parent workspace cannot be used as a child root.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("outside"), work.join("link")).unwrap();
            std::fs::create_dir_all(tmp.path().join("outside")).unwrap();
        }
        let linked = parse_delegate_request(
            r#"{"task":"review","toolset":"reviewer","workspace_subdir":"link"}"#,
        )
        .unwrap();
        let linked_spec = subagent_spec_from_request(&config, &linked, None).unwrap();
        let err = prepare_child_context(
            &config,
            &paths,
            "reviewer",
            &linked_spec,
            &WriteGate::Denied,
        )
        .unwrap_err();
        assert!(err.contains("symlink"), "{err}");
    }

    #[test]
    fn engineering_writes_require_owner_approval_and_stay_confined() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let config = config_with_dir(
            tmp.path(),
            r#"[tools.subagent]
enabled = true
allowed_toolsets = ["engineering"]
"#,
        );
        let request = parse_delegate_request(
            r#"{"task":"write","toolset":"engineering","workspace_subdir":"scoped"}"#,
        )
        .unwrap();
        let spec = subagent_spec_from_request(&config, &request, None).unwrap();
        assert_eq!(spec.approval_route, ApprovalRoute::Owner);
        let paths = RuntimePaths::from_config(&config);
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let gate = WriteGate::Broker(broker.clone());
        let context = prepare_child_context(&config, &paths, "eng", &spec, &gate).unwrap();
        assert!(matches!(context.gate, WriteGate::Broker(_)));

        let mut tools =
            build_agent_tools(&context.config, &context.paths, context.gate.clone()).unwrap();
        let outcome = tools.execute(
            "write_file",
            r#"{"path":"new.txt","content":"scoped write"}"#,
        );
        let ToolOutcome::Denied(reason) = outcome else {
            panic!("expected approval denial, got {outcome:?}");
        };
        let nonce = reason
            .split("nonce=")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert!(!context.workspace_root.join("new.txt").exists());
        assert!(!work.join("scoped/new.txt").exists());
        let notices = broker.drain_notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].1.contains(&nonce));
        assert!(notices[0].1.contains("new.txt"));

        let confirm = broker
            .approve("1", &nonce, crate::paths::now_unix())
            .unwrap();
        assert!(confirm.contains("executed"), "{confirm}");
        assert_eq!(
            std::fs::read_to_string(context.workspace_root.join("new.txt")).unwrap(),
            "scoped write"
        );
        assert!(!work.join("new.txt").exists());
    }

    #[test]
    fn read_only_child_never_gets_write_approval_route() {
        let tmp = tempfile::tempdir().unwrap();
        let config = config_with_dir(
            tmp.path(),
            r#"[tools.subagent]
enabled = true
allowed_toolsets = ["research"]
"#,
        );
        let paths = RuntimePaths::from_config(&config);
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let gate = WriteGate::Broker(broker.clone());
        let spec = subagent_spec_from_config(&config, "ro");
        let context = prepare_child_context(&config, &paths, "ro", &spec, &gate).unwrap();
        assert!(matches!(context.gate, WriteGate::Denied));
        let mut tools =
            build_agent_tools(&context.config, &context.paths, context.gate.clone()).unwrap();
        assert!(matches!(
            tools.execute("write_file", r#"{"path":"x","content":"y"}"#),
            ToolOutcome::Denied(_)
        ));
        assert!(broker.drain_notices().is_empty());
    }
}
