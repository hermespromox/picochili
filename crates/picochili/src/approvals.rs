//! Owner approval gate for side-effecting tools.
//!
//! Read-only tools pass straight through to the workspace. `write_file` and
//! `patch_file` are gated according to the active mode:
//!
//! * `Denied` (one-shot CLI without `--approve-writes`): return `Denied`.
//! * `AutoApprove` (one-shot CLI with `--approve-writes`): mint a single-use
//!   local approval bound to the validated arguments and execute the write.
//! * `Broker` (daemon/Telegram): register a pending approval nonce, notify the
//!   owner with a bounded description, and refuse to execute until the owner
//!   sends `/approve <nonce>` (or `/deny <nonce>`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec};
use pico_tools::approval::Approval;
use pico_tools::schema::{validate_raw_arguments, ToolName, ValidatedArgs};
use pico_tools::ssh::SshTool;
use pico_tools::terminal::TerminalTool;
use pico_tools::workspace::Workspace;

use crate::config::Config;
use crate::paths::{now_unix, RuntimePaths};

/// Lifetime of a pending write approval.
pub const APPROVAL_TTL_SECS: u64 = 300;
/// Upper bound on the approval description exposed to the owner.
pub const MAX_DESCRIPTION_BYTES: usize = 240;

/// How mutating tool calls are handled for one turn.
#[derive(Clone, Default)]
pub enum WriteGate {
    #[default]
    Denied,
    AutoApprove,
    Broker(Arc<ApprovalBroker>),
}

struct PendingWrite {
    action: PendingAction,
    summary: String,
}

enum PendingAction {
    Workspace {
        name: String,
        arguments: String,
        workspace_root: std::path::PathBuf,
    },
    Terminal {
        arguments: String,
        workspace_root: std::path::PathBuf,
    },
    Ssh {
        arguments: String,
    },
    Preset {
        arguments: String,
    },
}

struct ApprovalState {
    pending: pico_tools::PendingApprovals,
    writes: BTreeMap<String, PendingWrite>,
}

/// Shared approval broker between the turn worker and the Telegram handler.
pub struct ApprovalBroker {
    owner: String,
    chat_id: i64,
    config: Config,
    paths: RuntimePaths,
    state: Mutex<ApprovalState>,
    notices: Mutex<Vec<(i64, String)>>,
}

impl ApprovalBroker {
    pub fn new(config: &Config, paths: &RuntimePaths) -> Self {
        Self {
            owner: config.telegram.owner_id.to_string(),
            chat_id: config.telegram.chat_id,
            config: config.clone(),
            paths: paths.clone(),
            state: Mutex::new(ApprovalState {
                pending: pico_tools::PendingApprovals::new(),
                writes: BTreeMap::new(),
            }),
            notices: Mutex::new(Vec::new()),
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Register a pending approval for a validated mutating tool call and
    /// queue an owner notice containing the nonce. `workspace_root` binds the
    /// exact confined directory (child workspaces never execute in the parent).
    fn request(
        &self,
        tool: ToolName,
        args: &ValidatedArgs,
        workspace_root: std::path::PathBuf,
    ) -> Result<String, String> {
        let description = describe_write(tool, args);
        self.enqueue(
            tool.as_str(),
            &args.digest_hex(),
            &description,
            PendingAction::Workspace {
                name: tool.as_str().to_string(),
                arguments: args.canonical_json(),
                workspace_root,
            },
        )
    }

    /// Register a pending approval for an approval-gated terminal call. The
    /// digest binds the canonical argument JSON; the raw command is shown in
    /// the owner notice (bounded) but never stored in approval state.
    fn request_terminal(
        &self,
        arguments_json: &str,
        command: &str,
        workspace_root: std::path::PathBuf,
    ) -> Result<String, String> {
        let digest = pico_tools::schema::sha256_hex(arguments_json.as_bytes());
        let description = format!("terminal command={}", truncate_utf8(command, 160));
        self.enqueue(
            "terminal",
            &digest,
            &description,
            PendingAction::Terminal {
                arguments: arguments_json.to_string(),
                workspace_root,
            },
        )
    }

    /// Register a pending approval for an approval-gated SSH call. The owner
    /// notice shows the full host and command (bounded), and the digest binds
    /// the canonical argument JSON.
    fn request_ssh(
        &self,
        arguments_json: &str,
        host: &str,
        command: &str,
    ) -> Result<String, String> {
        let digest = pico_tools::schema::sha256_hex(arguments_json.as_bytes());
        let description = bound_text(
            &format!("ssh host={host} command={command}"),
            MAX_DESCRIPTION_BYTES,
        );
        self.enqueue(
            "ssh_exec",
            &digest,
            &description,
            PendingAction::Ssh {
                arguments: arguments_json.to_string(),
            },
        )
    }

    /// Register a pending approval for an approval-gated configured preset.
    /// The model supplies only the preset name; argv comes from config.
    pub fn request_preset(&self, arguments_json: &str) -> Result<String, String> {
        let name = pico_tools::devtools::preset_name_from_args(arguments_json)?;
        let devtools = crate::agent_tools::build_devtools(&self.config);
        if !devtools.has_preset(&name) {
            return Err(format!("unknown command preset `{name}`"));
        }
        let digest = pico_tools::schema::sha256_hex(arguments_json.as_bytes());
        let description = format!("run_preset name={name}");
        self.enqueue(
            "run_preset",
            &digest,
            &description,
            PendingAction::Preset {
                arguments: arguments_json.to_string(),
            },
        )
    }

    fn enqueue(
        &self,
        operation: &str,
        args_digest: &str,
        description: &str,
        action: PendingAction,
    ) -> Result<String, String> {
        let summary = bound_text(description, MAX_DESCRIPTION_BYTES);
        let now = now_unix();
        let (nonce, text) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "approval state is unavailable".to_string())?;
            let expired = state.pending.poll_expired(now);
            for expired_nonce in expired {
                state.writes.remove(&expired_nonce);
            }
            let approval = Approval {
                operation: operation.to_string(),
                args_digest: args_digest.to_string(),
                owner: self.owner.clone(),
                expires_at_unix: now.saturating_add(APPROVAL_TTL_SECS),
                nonce: "01234567".to_string(),
            };
            let nonce = state
                .pending
                .request(approval)
                .map_err(|e| format!("approval request failed: {e}"))?;
            state.writes.insert(
                nonce.clone(),
                PendingWrite {
                    action,
                    summary: summary.clone(),
                },
            );
            let text = format!(
                "approval required: {description}\nreply /approve {nonce} to execute or /deny {nonce} to reject (expires in {APPROVAL_TTL_SECS}s)"
            );
            (nonce, text)
        };
        if let Ok(mut notices) = self.notices.lock() {
            notices.push((self.chat_id, text));
        }
        Ok(nonce)
    }

    /// Approve a pending nonce and execute its stored write or terminal
    /// command. Returns the confirmation text for the owner.
    pub fn approve(&self, owner: &str, nonce: &str, now: u64) -> Result<String, String> {
        let (write, approval) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "approval state is unavailable".to_string())?;
            let approval = state
                .pending
                .approve(owner, nonce, now)
                .map_err(|e| e.to_string())?;
            let write = state
                .writes
                .remove(nonce)
                .ok_or_else(|| "approval request details are unavailable".to_string())?;
            (write, approval)
        };
        let (operation, outcome) = match write.action {
            PendingAction::Workspace {
                name,
                arguments,
                workspace_root,
            } => {
                let mut scoped = self.config.clone();
                scoped.workspace = workspace_root;
                let mut workspace = crate::run::build_tool_workspace(&scoped, &self.paths)
                    .map_err(|e| format!("workspace unavailable: {}", e.message))?;
                workspace.queue_approval(approval);
                (name.clone(), workspace.execute(&name, &arguments))
            }
            PendingAction::Terminal {
                arguments,
                workspace_root,
            } => {
                if approval.operation != "terminal" {
                    return Err("approval is for a different operation".to_string());
                }
                let tool_config =
                    crate::agent_tools::terminal_tool_config(&self.config.tools.terminal);
                let mut terminal =
                    pico_tools::terminal::TerminalTool::new(workspace_root, tool_config);
                let outcome = terminal.execute("terminal", &arguments);
                ("terminal".to_string(), outcome)
            }
            PendingAction::Ssh { arguments } => {
                if approval.operation != "ssh_exec" {
                    return Err("approval is for a different operation".to_string());
                }
                let tool_config = crate::agent_tools::ssh_tool_config(&self.config.tools.ssh);
                let mut ssh = SshTool::new(tool_config);
                let outcome = ssh.execute("ssh_exec", &arguments);
                ("ssh_exec".to_string(), outcome)
            }
            PendingAction::Preset { arguments } => {
                if approval.operation != "run_preset" {
                    return Err("approval is for a different operation".to_string());
                }
                let mut devtools = crate::agent_tools::build_devtools(&self.config);
                let outcome = devtools.execute("run_preset", &arguments);
                ("run_preset".to_string(), outcome)
            }
        };
        let rendered = match outcome {
            ToolOutcome::Ok(output) => format!("executed: {}", bound_text(&output, 512)),
            ToolOutcome::Err(message) => format!("failed: {}", bound_text(&message, 512)),
            ToolOutcome::Denied(reason) => format!("denied: {}", bound_text(&reason, 512)),
        };
        Ok(format!(
            "approval {nonce} approved for {operation}; {rendered}"
        ))
    }

    /// Deny a pending nonce without executing anything.
    pub fn deny(&self, owner: &str, nonce: &str, now: u64) -> Result<String, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "approval state is unavailable".to_string())?;
        let expired = state.pending.poll_expired(now);
        for expired_nonce in expired {
            state.writes.remove(&expired_nonce);
        }
        state
            .pending
            .deny(owner, nonce)
            .map_err(|e| e.to_string())?;
        state.writes.remove(nonce);
        Ok(format!("approval {nonce} denied; no write was executed"))
    }

    /// Take all queued owner notices (chat_id, text).
    pub fn drain_notices(&self) -> Vec<(i64, String)> {
        match self.notices.lock() {
            Ok(mut notices) => std::mem::take(&mut *notices),
            Err(_) => Vec::new(),
        }
    }

    /// Pending approvals as `(nonce, bounded summary)`; expired entries are
    /// pruned first. Summaries never contain secrets.
    pub fn pending(&self) -> Vec<(String, String)> {
        let now = now_unix();
        let Ok(mut state) = self.state.lock() else {
            return Vec::new();
        };
        let expired = state.pending.poll_expired(now);
        for expired_nonce in expired {
            state.writes.remove(&expired_nonce);
        }
        state
            .writes
            .iter()
            .map(|(nonce, pending)| (nonce.clone(), pending.summary.clone()))
            .collect()
    }

    /// Approve or deny a pending id on behalf of the configured owner.
    pub fn decide(&self, id: &str, approve: bool) -> Result<String, String> {
        let now = now_unix();
        if approve {
            self.approve(&self.owner, id, now)
        } else {
            self.deny(&self.owner, id, now)
        }
    }

    /// Bounded `/tools list` / `/tools show <name>` diagnostic report.
    pub fn tools_report(&self, show: Option<&str>) -> String {
        let text = match crate::agent_tools::tool_report_lines(&self.config, &self.paths, show) {
            Ok(lines) => lines.join("\n"),
            Err(err) => format!("tools unavailable: {}", err.message),
        };
        bound_text(&text, 16 * 1024)
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn bound_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= 1 {
        return String::new();
    }
    let mut out = truncate_utf8(text, max_bytes - 1).to_string();
    out.push('…');
    out
}

fn describe_write(tool: ToolName, args: &ValidatedArgs) -> String {
    let description = match args {
        ValidatedArgs::WriteFile(a) => format!(
            "write_file path={} content={}B",
            truncate_utf8(&a.path, 120),
            a.content.len()
        ),
        ValidatedArgs::PatchFile(a) => format!(
            "patch_file path={} old={}B new={}B",
            truncate_utf8(&a.path, 120),
            a.old.len(),
            a.new.len()
        ),
        _ => tool.as_str().to_string(),
    };
    bound_text(&description, MAX_DESCRIPTION_BYTES)
}

static AUTO_NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn auto_nonce(now: u64) -> String {
    format!(
        "auto-{now}-{}",
        AUTO_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Workspace wrapper that gates mutating tools before execution.
pub struct GatedWorkspace {
    inner: Workspace,
    gate: WriteGate,
    owner: String,
}

impl GatedWorkspace {
    pub fn new(inner: Workspace, gate: WriteGate, owner: impl Into<String>) -> Self {
        Self {
            inner,
            gate,
            owner: owner.into(),
        }
    }

    /// Effective workspace policy (read-only diagnostic access).
    pub fn policy(&self) -> &pico_tools::policy::Policy {
        self.inner.policy()
    }
}

/// Validate terminal arguments before queuing an approval and produce the
/// canonical JSON bound by the approval digest.
fn validate_terminal_arguments(arguments_json: &str) -> Result<(String, String), String> {
    if arguments_json.len() > pico_tools::schema::MAX_ARGS_BYTES {
        return Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            arguments_json.len(),
            pico_tools::schema::MAX_ARGS_BYTES
        ));
    }
    let value: serde_json::Value = serde_json::from_str(arguments_json)
        .map_err(|err| format!("invalid terminal arguments: {err}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "terminal arguments must be a JSON object".to_string())?;
    for key in object.keys() {
        if key != "command" && key != "cwd" {
            return Err(format!("unknown field `{key}` for tool `terminal`"));
        }
    }
    let command = object
        .get("command")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "invalid terminal arguments: missing `command`".to_string())?;
    if command.trim().is_empty() {
        return Err("terminal command is empty".to_string());
    }
    let cwd = match object.get("cwd") {
        None => None,
        Some(serde_json::Value::String(cwd)) => Some(cwd.as_str()),
        Some(_) => return Err("invalid terminal arguments: `cwd` must be a string".to_string()),
    };
    let mut canonical = serde_json::Map::new();
    canonical.insert(
        "command".to_string(),
        serde_json::Value::String(command.to_string()),
    );
    if let Some(cwd) = cwd {
        canonical.insert(
            "cwd".to_string(),
            serde_json::Value::String(cwd.to_string()),
        );
    }
    let canonical_json = serde_json::Value::Object(canonical).to_string();
    Ok((canonical_json, command.to_string()))
}

/// Wrapper that puts the sandboxed terminal tool behind the same approval gate
/// as mutating workspace tools: pending under `Broker`, denied without an
/// explicit approval, and executed only when `AutoApprove` is selected.
pub struct GatedTerminal {
    inner: TerminalTool,
    gate: WriteGate,
}

impl GatedTerminal {
    pub fn new(inner: TerminalTool, gate: WriteGate) -> Self {
        Self { inner, gate }
    }
}

impl ToolExecutor for GatedTerminal {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if name != "terminal" {
            return self.inner.execute(name, arguments_json);
        }
        match &self.gate {
            WriteGate::Denied => ToolOutcome::Denied(
                "terminal is a privileged tool and requires owner approval; rerun `picochili run` with --approve-writes to allow approved commands"
                    .to_string(),
            ),
            WriteGate::AutoApprove => self.inner.execute(name, arguments_json),
            WriteGate::Broker(broker) => {
                let (canonical, command) = match validate_terminal_arguments(arguments_json) {
                    Ok(parsed) => parsed,
                    Err(err) => return ToolOutcome::Err(err),
                };
                match broker.request_terminal(&canonical, &command, self.inner.root().to_path_buf()) {
                    Ok(nonce) => ToolOutcome::Denied(format!(
                        "owner approval required for terminal: nonce={nonce}; the owner has been notified and the command will not execute until /approve {nonce} is received"
                    )),
                    Err(err) => ToolOutcome::Denied(format!("approval request failed: {err}")),
                }
            }
        }
    }
}

/// Validate SSH arguments before queuing an approval and produce the
/// canonical JSON bound by the approval digest.
fn validate_ssh_arguments(arguments_json: &str) -> Result<(String, String, String), String> {
    if arguments_json.len() > pico_tools::schema::MAX_ARGS_BYTES {
        return Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            arguments_json.len(),
            pico_tools::schema::MAX_ARGS_BYTES
        ));
    }
    let value: serde_json::Value = serde_json::from_str(arguments_json)
        .map_err(|err| format!("invalid ssh_exec arguments: {err}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "ssh_exec arguments must be a JSON object".to_string())?;
    for key in object.keys() {
        if key != "host" && key != "command" {
            return Err(format!("unknown field `{key}` for tool `ssh_exec`"));
        }
    }
    let host = object
        .get("host")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "invalid ssh_exec arguments: missing `host`".to_string())?;
    let command = object
        .get("command")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "invalid ssh_exec arguments: missing `command`".to_string())?;
    if let Err(err) = pico_tools::ssh::parse_host_spec(host) {
        return Err(format!("invalid ssh_exec host: {err}"));
    }
    if command.trim().is_empty() {
        return Err("ssh_exec command is empty".to_string());
    }
    if command.len() > pico_tools::ssh::MAX_COMMAND_BYTES {
        return Err(format!(
            "ssh_exec command exceeds {} bytes",
            pico_tools::ssh::MAX_COMMAND_BYTES
        ));
    }
    let mut canonical = serde_json::Map::new();
    canonical.insert(
        "host".to_string(),
        serde_json::Value::String(host.to_string()),
    );
    canonical.insert(
        "command".to_string(),
        serde_json::Value::String(command.to_string()),
    );
    let canonical_json = serde_json::Value::Object(canonical).to_string();
    Ok((canonical_json, host.to_string(), command.to_string()))
}

/// Wrapper that puts the native SSH tool behind the same owner approval gate
/// as the terminal tool: pending under `Broker`, denied without an explicit
/// approval, and executed only when `AutoApprove` is selected.
pub struct GatedSsh {
    inner: SshTool,
    gate: WriteGate,
}

impl GatedSsh {
    pub fn new(inner: SshTool, gate: WriteGate) -> Self {
        Self { inner, gate }
    }
}

impl ToolExecutor for GatedSsh {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if name != "ssh_exec" {
            return self.inner.execute(name, arguments_json);
        }
        match &self.gate {
            WriteGate::Denied => ToolOutcome::Denied(
                "ssh_exec is a privileged tool and requires owner approval; rerun `picochili run` with --approve-writes to allow approved commands"
                    .to_string(),
            ),
            WriteGate::AutoApprove => self.inner.execute(name, arguments_json),
            WriteGate::Broker(broker) => {
                let (canonical, host, command) = match validate_ssh_arguments(arguments_json) {
                    Ok(parsed) => parsed,
                    Err(err) => return ToolOutcome::Err(err),
                };
                match broker.request_ssh(&canonical, &host, &command) {
                    Ok(nonce) => ToolOutcome::Denied(format!(
                        "owner approval required for ssh_exec: nonce={nonce}; the owner has been notified and the command will not execute until /approve {nonce} is received"
                    )),
                    Err(err) => ToolOutcome::Denied(format!("approval request failed: {err}")),
                }
            }
        }
    }
}

impl ToolExecutor for GatedWorkspace {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        let Some(tool) = ToolName::parse(name) else {
            return self.inner.execute(name, arguments_json);
        };
        if !tool.is_mutating() {
            return self.inner.execute(name, arguments_json);
        }
        match &self.gate {
            WriteGate::Denied => ToolOutcome::Denied(format!(
                "{name} is a write tool and requires owner approval; rerun `picochili run` with --approve-writes to allow writes within the workspace"
            )),
            WriteGate::AutoApprove => {
                let args = match validate_raw_arguments(tool, arguments_json) {
                    Ok(args) => args,
                    Err(err) => return ToolOutcome::Err(err.to_string()),
                };
                let now = now_unix();
                let approval = Approval::for_call(
                    name,
                    &args,
                    &self.owner,
                    now,
                    APPROVAL_TTL_SECS,
                    auto_nonce(now),
                );
                self.inner.queue_approval(approval);
                self.inner.execute(name, arguments_json)
            }
            WriteGate::Broker(broker) => {
                let args = match validate_raw_arguments(tool, arguments_json) {
                    Ok(args) => args,
                    Err(err) => return ToolOutcome::Err(err.to_string()),
                };
                match broker.request(tool, &args, self.inner.root().to_path_buf()) {
                    Ok(nonce) => ToolOutcome::Denied(format!(
                        "owner approval required for {name}: nonce={nonce}; the owner has been notified and the write will not execute until /approve {nonce} is received"
                    )),
                    Err(err) => ToolOutcome::Denied(format!("approval request failed: {err}")),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::paths::RuntimePaths;
    use pico_agent::ToolExecutor;
    use pico_tools::schema::validate_raw_arguments;
    use tempfile::TempDir;

    fn test_setup() -> (TempDir, Config, RuntimePaths) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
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
            data.display(),
            work.display(),
            key.display(),
            token.display()
        );
        let config = Config::parse_str(&text).unwrap();
        let paths = RuntimePaths::from_config(&config);
        (tmp, config, paths)
    }

    fn write_request(path: &str, content: &str) -> (ToolName, ValidatedArgs, String) {
        let args = serde_json::json!({"path": path, "content": content}).to_string();
        let validated = validate_raw_arguments(ToolName::WriteFile, &args).unwrap();
        (ToolName::WriteFile, validated, args)
    }

    #[test]
    fn deny_path_does_not_write_file() {
        let (tmp, config, paths) = test_setup();
        let broker = ApprovalBroker::new(&config, &paths);
        let (tool, args, _) = write_request("a.txt", "secret body\n");
        let nonce = broker
            .request(tool, &args, config.workspace.clone())
            .unwrap();
        let notices = broker.drain_notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].1.contains(&nonce));
        assert!(!notices[0].1.contains("secret body"));

        // Owner mismatch is rejected and leaves the request pending.
        assert!(broker
            .deny("999", &nonce, now_unix())
            .unwrap_err()
            .contains("owner"));
        broker.deny("42", &nonce, now_unix()).unwrap();
        assert!(!tmp.path().join("work/a.txt").exists());
    }

    #[test]
    fn approve_path_writes_and_confirms() {
        let (tmp, config, paths) = test_setup();
        let broker = ApprovalBroker::new(&config, &paths);
        let (tool, args, _) = write_request("b.txt", "approved body\n");
        let nonce = broker
            .request(tool, &args, config.workspace.clone())
            .unwrap();
        let _ = broker.drain_notices();
        let confirmation = broker.approve("42", &nonce, now_unix()).unwrap();
        assert!(confirmation.contains(&nonce));
        assert!(confirmation.contains("executed"));
        let written = std::fs::read_to_string(tmp.path().join("work/b.txt")).unwrap();
        assert_eq!(written, "approved body\n");
        // Nonce is single-use.
        assert!(broker.approve("42", &nonce, now_unix()).is_err());
    }

    #[test]
    fn expired_approval_is_rejected_without_writing() {
        let (tmp, config, paths) = test_setup();
        let broker = ApprovalBroker::new(&config, &paths);
        let (tool, args, _) = write_request("c.txt", "late\n");
        let nonce = broker
            .request(tool, &args, config.workspace.clone())
            .unwrap();
        let _ = broker.drain_notices();
        let err = broker
            .approve("42", &nonce, now_unix() + APPROVAL_TTL_SECS + 1)
            .unwrap_err();
        assert!(err.contains("expired"), "{err}");
        assert!(!tmp.path().join("work/c.txt").exists());
    }

    #[test]
    fn gated_workspace_denies_without_flag_and_auto_approves_with_flag() {
        let (tmp, config, paths) = test_setup();
        let workspace = crate::run::build_tool_workspace(&config, &paths).unwrap();
        let mut denied = GatedWorkspace::new(workspace, WriteGate::Denied, "42");
        let outcome = denied.execute(
            "write_file",
            &serde_json::json!({"path": "d.txt", "content": "no"}).to_string(),
        );
        assert!(matches!(outcome, ToolOutcome::Denied(_)));
        assert!(!tmp.path().join("work/d.txt").exists());

        let workspace = crate::run::build_tool_workspace(&config, &paths).unwrap();
        let mut auto = GatedWorkspace::new(workspace, WriteGate::AutoApprove, "42");
        let outcome = auto.execute(
            "write_file",
            &serde_json::json!({"path": "e.txt", "content": "yes"}).to_string(),
        );
        assert!(matches!(outcome, ToolOutcome::Ok(_)), "{outcome:?}");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("work/e.txt")).unwrap(),
            "yes"
        );
    }

    #[test]
    fn gated_workspace_broker_denies_and_queues_pending_nonce() {
        let (_tmp, config, paths) = test_setup();
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let workspace = crate::run::build_tool_workspace(&config, &paths).unwrap();
        let mut gated = GatedWorkspace::new(workspace, WriteGate::Broker(broker.clone()), "42");
        let outcome = gated.execute(
            "write_file",
            &serde_json::json!({"path": "f.txt", "content": "later"}).to_string(),
        );
        match outcome {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("nonce="), "{reason}");
                assert!(reason.contains("/approve "), "{reason}");
            }
            other => panic!("expected Denied, got {other:?}"),
        }
        let notices = broker.drain_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, 77);
        assert!(notices[0].1.contains("/approve "));
    }

    fn terminal_setup() -> (TempDir, Config, RuntimePaths) {
        let (tmp, mut config, paths) = test_setup();
        config.tools.terminal.enabled = true;
        config.tools.terminal.allow_commands = vec!["touch".to_string()];
        (tmp, config, paths)
    }

    fn terminal_tool(config: &Config) -> TerminalTool {
        TerminalTool::new(
            config.workspace.clone(),
            crate::agent_tools::terminal_tool_config(&config.tools.terminal),
        )
    }

    fn denied_nonce(outcome: ToolOutcome) -> String {
        match outcome {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("/approve "), "{reason}");
                let nonce = reason
                    .split("nonce=")
                    .nth(1)
                    .expect("denied reason carries nonce")
                    .split(';')
                    .next()
                    .unwrap()
                    .to_string();
                assert!(!nonce.is_empty());
                nonce
            }
            other => panic!("expected Denied, got {other:?}"),
        }
    }

    #[test]
    fn gated_terminal_broker_requires_nonce_then_approve_executes() {
        let (tmp, config, paths) = terminal_setup();
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let mut gated =
            GatedTerminal::new(terminal_tool(&config), WriteGate::Broker(broker.clone()));
        let args = serde_json::json!({"command": "touch approved.txt"}).to_string();

        let nonce = denied_nonce(gated.execute("terminal", &args));
        assert!(!tmp.path().join("work/approved.txt").exists());
        let notices = broker.drain_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, 77);
        assert!(notices[0].1.contains(&nonce), "{}", notices[0].1);
        assert!(notices[0].1.contains("touch approved.txt"));

        let confirmation = broker.approve("42", &nonce, now_unix()).unwrap();
        assert!(confirmation.contains(&nonce));
        assert!(confirmation.contains("executed"), "{confirmation}");
        assert!(tmp.path().join("work/approved.txt").exists());

        // Approval is single-use.
        assert!(broker.approve("42", &nonce, now_unix()).is_err());
    }

    #[test]
    fn gated_terminal_broker_deny_refuses_without_executing() {
        let (tmp, config, paths) = terminal_setup();
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let mut gated =
            GatedTerminal::new(terminal_tool(&config), WriteGate::Broker(broker.clone()));
        let args = serde_json::json!({"command": "touch denied.txt"}).to_string();

        let nonce = denied_nonce(gated.execute("terminal", &args));
        let _ = broker.drain_notices();
        let reply = broker.deny("42", &nonce, now_unix()).unwrap();
        assert!(reply.contains(&nonce));
        assert!(!tmp.path().join("work/denied.txt").exists());
        assert!(broker.approve("42", &nonce, now_unix()).is_err());
    }

    #[test]
    fn gated_terminal_denied_and_auto_approve_gates() {
        let (tmp, config, _paths) = terminal_setup();

        let mut denied = GatedTerminal::new(terminal_tool(&config), WriteGate::Denied);
        let outcome = denied.execute(
            "terminal",
            &serde_json::json!({"command": "touch gate-denied.txt"}).to_string(),
        );
        match outcome {
            ToolOutcome::Denied(reason) => assert!(reason.contains("owner approval"), "{reason}"),
            other => panic!("expected Denied, got {other:?}"),
        }
        assert!(!tmp.path().join("work/gate-denied.txt").exists());

        let mut auto = GatedTerminal::new(terminal_tool(&config), WriteGate::AutoApprove);
        let outcome = auto.execute(
            "terminal",
            &serde_json::json!({"command": "touch gate-auto.txt"}).to_string(),
        );
        assert!(matches!(outcome, ToolOutcome::Ok(_)), "{outcome:?}");
        assert!(tmp.path().join("work/gate-auto.txt").exists());
    }

    fn ssh_setup() -> (TempDir, Config, RuntimePaths) {
        let (tmp, mut config, paths) = test_setup();
        config.tools.ssh.enabled = true;
        config.tools.ssh.known_hosts_file = Some(tmp.path().join("known_hosts"));
        config.tools.ssh.key_file = Some(tmp.path().join("id_ed25519"));
        std::fs::write(
            tmp.path().join("known_hosts"),
            "other.example ssh-ed25519 AAAA\n",
        )
        .unwrap();
        (tmp, config, paths)
    }

    fn ssh_tool(config: &Config) -> SshTool {
        SshTool::new(crate::agent_tools::ssh_tool_config(&config.tools.ssh))
    }

    #[test]
    fn gated_ssh_broker_deny_refuses_without_connecting() {
        let (_tmp, config, paths) = ssh_setup();
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let mut gated = GatedSsh::new(ssh_tool(&config), WriteGate::Broker(broker.clone()));
        let args =
            serde_json::json!({"host": "alice@example.com", "command": "uname -a"}).to_string();

        let nonce = denied_nonce(gated.execute("ssh_exec", &args));
        let notices = broker.drain_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, 77);
        assert!(
            notices[0]
                .1
                .contains("ssh host=alice@example.com command=uname -a"),
            "{}",
            notices[0].1
        );
        assert!(notices[0].1.contains(&nonce), "{}", notices[0].1);

        let reply = broker.deny("42", &nonce, now_unix()).unwrap();
        assert!(reply.contains(&nonce));
        assert!(broker.approve("42", &nonce, now_unix()).is_err());
    }

    #[test]
    fn gated_ssh_approve_dispatches_to_ssh_tool_without_network() {
        let (_tmp, config, paths) = ssh_setup();
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let mut gated = GatedSsh::new(ssh_tool(&config), WriteGate::Broker(broker.clone()));
        let args =
            serde_json::json!({"host": "alice@example.com", "command": "uname -a"}).to_string();
        let nonce = denied_nonce(gated.execute("ssh_exec", &args));
        let _ = broker.drain_notices();

        // Approving runs the tool, which refuses the unknown host before any
        // TCP connection.
        let confirmation = broker.approve("42", &nonce, now_unix()).unwrap();
        assert!(confirmation.contains("ssh_exec"), "{confirmation}");
        assert!(confirmation.contains("denied:"), "{confirmation}");
        assert!(
            confirmation.contains("not present in known_hosts"),
            "{confirmation}"
        );
    }

    #[test]
    fn gated_ssh_denied_and_auto_approve_gates() {
        let (_tmp, config, _paths) = ssh_setup();
        let args =
            serde_json::json!({"host": "alice@example.com", "command": "uname -a"}).to_string();

        let mut denied = GatedSsh::new(ssh_tool(&config), WriteGate::Denied);
        match denied.execute("ssh_exec", &args) {
            ToolOutcome::Denied(reason) => assert!(reason.contains("owner approval"), "{reason}"),
            other => panic!("expected Denied, got {other:?}"),
        }

        let mut auto = GatedSsh::new(ssh_tool(&config), WriteGate::AutoApprove);
        match auto.execute("ssh_exec", &args) {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("not present in known_hosts"), "{reason}")
            }
            other => panic!("expected unknown-host denial, got {other:?}"),
        }
    }
}
