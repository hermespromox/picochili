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
use pico_tools::schema::{sha256_hex, validate_raw_arguments, ToolName, ValidatedArgs};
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
    args_digest: String,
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

/// Keyboard-bearing approval notice ready to be delivered to Telegram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalNotice {
    pub chat_id: i64,
    pub text: String,
    pub buttons: Vec<Vec<(String, String)>>,
    pub nonce: String,
    pub action_digest: String,
}

/// Shared approval broker between the turn worker and the Telegram handler.
pub struct ApprovalBroker {
    owner: String,
    chat_id: i64,
    config: Config,
    paths: RuntimePaths,
    state: Mutex<ApprovalState>,
    notices: Mutex<Vec<(i64, String)>>,
    keyboard_notices: Mutex<Vec<ApprovalNotice>>,
    callbacks: Mutex<pico_gateway::PendingCallbacks>,
    session: Mutex<String>,
    notifier: Mutex<Option<tokio::sync::mpsc::Sender<ApprovalNotice>>>,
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
            keyboard_notices: Mutex::new(Vec::new()),
            callbacks: Mutex::new(pico_gateway::PendingCallbacks::new()),
            session: Mutex::new("telegram".to_string()),
            notifier: Mutex::new(None),
        }
    }

    /// Install a bounded async sink for immediate keyboard notice delivery.
    /// When the sink is full or closed, notices fall back to the drain queues.
    pub fn set_notifier(&self, tx: tokio::sync::mpsc::Sender<ApprovalNotice>) {
        if let Ok(mut guard) = self.notifier.lock() {
            *guard = Some(tx);
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Bind newly created approval buttons to the currently active session.
    pub fn set_session(&self, session: &str) {
        if let Ok(mut guard) = self.session.lock() {
            *guard = session.to_string();
        }
    }

    fn current_session(&self) -> String {
        self.session
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "telegram".to_string())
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
        let session = self.current_session();
        let (nonce, text, notice) = {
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
            let ApprovalState { pending, writes } = &mut *state;
            let nonce = pending
                .request(approval)
                .map_err(|e| format!("approval request failed: {e}"))?;
            // The pending queue evicts its oldest entry at capacity; keep the
            // write/action map bounded to exactly the queue so an evicted
            // approval cannot linger (or be listed by /pending) forever.
            writes.retain(|nonce, _| pending.contains(nonce));
            writes.insert(
                nonce.clone(),
                PendingWrite {
                    action,
                    summary: summary.clone(),
                    args_digest: args_digest.to_string(),
                },
            );
            let text = format!(
                "approval required: {description}\nreply /approve {nonce} to execute or /deny {nonce} to reject (expires in {APPROVAL_TTL_SECS}s)"
            );
            let (approve_id, deny_id) = {
                let mut callbacks = self
                    .callbacks
                    .lock()
                    .map_err(|_| "callback state is unavailable".to_string())?;
                let approve_id = callbacks.register(
                    &self.owner,
                    self.chat_id,
                    &session,
                    args_digest,
                    pico_gateway::CallbackAction::Approve {
                        nonce: nonce.clone(),
                    },
                    now,
                );
                let deny_id = callbacks.register(
                    &self.owner,
                    self.chat_id,
                    &session,
                    args_digest,
                    pico_gateway::CallbackAction::Deny {
                        nonce: nonce.clone(),
                    },
                    now,
                );
                (approve_id, deny_id)
            };
            let notice = ApprovalNotice {
                chat_id: self.chat_id,
                text: text.clone(),
                buttons: vec![vec![
                    (
                        "Approve".to_string(),
                        pico_gateway::telegram::approve_callback_data(&approve_id),
                    ),
                    (
                        "Deny".to_string(),
                        pico_gateway::telegram::deny_callback_data(&deny_id),
                    ),
                ]],
                nonce: nonce.clone(),
                action_digest: args_digest.to_string(),
            };
            (nonce, text, notice)
        };
        let notifier = self.notifier.lock().ok().and_then(|guard| guard.clone());
        if let Some(tx) = notifier {
            if tx.try_send(notice.clone()).is_ok() {
                return Ok(nonce);
            }
        }
        if let Ok(mut notices) = self.notices.lock() {
            notices.push((self.chat_id, text));
        }
        if let Ok(mut keyboard) = self.keyboard_notices.lock() {
            keyboard.push(notice);
        }
        Ok(nonce)
    }

    /// Resolve an inline keyboard approval/deny callback bound to owner, chat,
    /// session, action digest, TTL and one-shot consumption.
    pub fn resolve_callback(
        &self,
        owner: &str,
        chat_id: i64,
        session: &str,
        callback_id: &str,
        now: u64,
    ) -> Result<String, String> {
        self.resolve_callback_checked(owner, chat_id, session, callback_id, now, None)
    }

    /// Resolve a callback whose visible label (`ap:`/`dn:`) must match the
    /// stored action kind; a mismatch fails closed without consuming it.
    pub fn resolve_callback_checked(
        &self,
        owner: &str,
        chat_id: i64,
        session: &str,
        callback_id: &str,
        now: u64,
        expect_approve: Option<bool>,
    ) -> Result<String, String> {
        let resolved = {
            let mut callbacks = self
                .callbacks
                .lock()
                .map_err(|_| "callback state is unavailable".to_string())?;
            callbacks
                .resolve_checked(callback_id, owner, chat_id, session, now, expect_approve)
                .map_err(|e| e.to_string())?
        };
        match resolved.action {
            pico_gateway::CallbackAction::Approve { nonce } => {
                if expect_approve == Some(false) {
                    return Err("callback label does not match the stored action".to_string());
                }
                self.verify_binding(&nonce, &resolved.action_digest)?;
                self.approve(owner, &nonce, now)
            }
            pico_gateway::CallbackAction::Deny { nonce } => {
                if expect_approve == Some(true) {
                    return Err("callback label does not match the stored action".to_string());
                }
                self.verify_binding(&nonce, &resolved.action_digest)?;
                self.deny(owner, &nonce, now)
            }
            pico_gateway::CallbackAction::Clarification { .. } => {
                Err("callback is not an approval action".to_string())
            }
        }
    }

    fn verify_binding(&self, nonce: &str, digest: &str) -> Result<(), String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "approval state is unavailable".to_string())?;
        let write = state
            .writes
            .get(nonce)
            .ok_or_else(|| "approval request details are unavailable".to_string())?;
        if write.args_digest != digest {
            return Err("approval does not match the bound action".to_string());
        }
        Ok(())
    }

    /// Take queued keyboard notices (with inline buttons), if any.
    pub fn drain_keyboard_notices(&self) -> Vec<ApprovalNotice> {
        match self.keyboard_notices.lock() {
            Ok(mut notices) => std::mem::take(&mut *notices),
            Err(_) => Vec::new(),
        }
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
        {
            let ApprovalState { pending, writes } = &mut *state;
            writes.retain(|nonce, _| pending.contains(nonce));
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

    /// Scope status metrics after the caller has identified the owner/session.
    pub fn set_status<F>(&mut self, status: F)
    where
        F: Fn() -> String + 'static,
    {
        self.inner.set_status(status);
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

/// Maximum pending clarification questions retained at once.
pub const MAX_PENDING_CLARIFICATIONS: usize = 32;
/// Lifetime of a pending clarification question (seconds).
pub const CLARIFICATION_TTL_SECS: u64 = 300;
/// Maximum question text length accepted (bytes).
pub const MAX_CLARIFICATION_QUESTION_BYTES: usize = 512;
/// Maximum number of selectable choices per clarification.
pub const MAX_CLARIFICATION_CHOICES: usize = 8;
/// Maximum free-form typed clarification answer length (bytes).
pub const MAX_CLARIFICATION_ANSWER_BYTES: usize = 512;

/// Ready-to-send clarification prompt with inline choice buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClarificationPrompt {
    pub question_id: String,
    pub text: String,
    pub buttons: Vec<Vec<(String, String)>>,
}

#[derive(Clone)]
struct PendingClarification {
    owner: String,
    chat_id: i64,
    session: String,
    question: String,
    choices: Vec<String>,
    action_digest: String,
    expires_at_unix: u64,
}

/// Bounded clarification broker: questions pause at a checkpoint and resume
/// when answered by an inline choice callback or typed text fallback. One-shot
/// and bound to owner + chat + session + question digest; expiry fails closed.
pub struct ClarificationBroker {
    pending: Mutex<BTreeMap<String, PendingClarification>>,
    callbacks: Mutex<pico_gateway::PendingCallbacks>,
    counter: Mutex<u64>,
}

impl Default for ClarificationBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ClarificationBroker {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(BTreeMap::new()),
            callbacks: Mutex::new(pico_gateway::PendingCallbacks::new()),
            counter: Mutex::new(0),
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().map(|p| p.len()).unwrap_or(0)
    }

    /// Register a clarification question and its choice buttons.
    pub fn ask(
        &self,
        owner: &str,
        chat_id: i64,
        session: &str,
        question: &str,
        choices: &[String],
        now: u64,
    ) -> Result<ClarificationPrompt, String> {
        let question = question.trim();
        if question.is_empty() || question.len() > MAX_CLARIFICATION_QUESTION_BYTES {
            return Err("clarification question is empty or too long".to_string());
        }
        if choices.is_empty() || choices.len() > MAX_CLARIFICATION_CHOICES {
            return Err(format!(
                "clarification requires 1..={MAX_CLARIFICATION_CHOICES} choices"
            ));
        }
        let mut clean = Vec::with_capacity(choices.len());
        for choice in choices {
            let trimmed = choice.trim();
            if trimmed.is_empty() || trimmed.len() > 64 || trimmed.contains('\n') {
                return Err("clarification choice is empty or malformed".to_string());
            }
            clean.push(trimmed.to_string());
        }
        let action_digest = sha256_hex(format!("{question}\0{}", clean.join("\0")).as_bytes());
        let mut counter = self
            .counter
            .lock()
            .map_err(|_| "clarification state is unavailable".to_string())?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| "clarification state is unavailable".to_string())?;
        pending.retain(|_, entry| now < entry.expires_at_unix);
        if pending.len() >= MAX_PENDING_CLARIFICATIONS {
            if let Some(first) = pending.keys().next().cloned() {
                pending.remove(&first);
            }
        }
        let question_id = loop {
            let seq = *counter;
            *counter = counter.wrapping_add(1);
            let id = format!("q{seq:x}");
            if !pending.contains_key(&id) {
                break id;
            }
        };
        let expires_at_unix = now.saturating_add(CLARIFICATION_TTL_SECS);
        let mut callbacks = self
            .callbacks
            .lock()
            .map_err(|_| "callback state is unavailable".to_string())?;
        let mut buttons = Vec::with_capacity(clean.len());
        for (index, choice) in clean.iter().enumerate() {
            let callback_id = callbacks.register(
                owner,
                chat_id,
                session,
                &action_digest,
                pico_gateway::CallbackAction::Clarification {
                    question_id: question_id.clone(),
                    choice: index,
                },
                now,
            );
            let label = if choice.chars().count() > 32 {
                let mut short: String = choice.chars().take(31).collect();
                short.push('…');
                short
            } else {
                choice.clone()
            };
            buttons.push(vec![(
                format!("{}. {label}", index + 1),
                pico_gateway::telegram::clarification_callback_data(&callback_id, index),
            )]);
        }
        let mut text = format!("clarification required: {question}");
        for (index, choice) in clean.iter().enumerate() {
            text.push_str(&format!("\n{}. {choice}", index + 1));
        }
        text.push_str("\nTap a choice or reply with the number/text.");
        pending.insert(
            question_id.clone(),
            PendingClarification {
                owner: owner.to_string(),
                chat_id,
                session: session.to_string(),
                question: question.to_string(),
                choices: clean,
                action_digest,
                expires_at_unix,
            },
        );
        Ok(ClarificationPrompt {
            question_id,
            text,
            buttons,
        })
    }

    /// Resolve an inline choice callback. Fails closed on wrong binding,
    /// expiry, replay or an unknown question.
    pub fn resolve_callback(
        &self,
        owner: &str,
        chat_id: i64,
        session: &str,
        callback_id: &str,
        now: u64,
    ) -> Result<String, String> {
        let resolved = {
            let mut callbacks = self
                .callbacks
                .lock()
                .map_err(|_| "callback state is unavailable".to_string())?;
            callbacks
                .resolve(callback_id, owner, chat_id, session, now)
                .map_err(|e| e.to_string())?
        };
        let (question_id, choice) = match resolved.action {
            pico_gateway::CallbackAction::Clarification {
                question_id,
                choice,
            } => (question_id, choice),
            _ => return Err("callback is not a clarification action".to_string()),
        };
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| "clarification state is unavailable".to_string())?;
        let Some(entry) = pending.get(&question_id) else {
            return Err("clarification is no longer pending".to_string());
        };
        if entry.owner != owner
            || entry.chat_id != chat_id
            || entry.session != session
            || entry.action_digest != resolved.action_digest
        {
            return Err("clarification is not bound to this chat".to_string());
        }
        if now >= entry.expires_at_unix {
            pending.remove(&question_id);
            return Err("clarification has expired".to_string());
        }
        let Some(answer) = entry.choices.get(choice).cloned() else {
            return Err("clarification choice is out of range".to_string());
        };
        pending.remove(&question_id);
        Ok(format!("clarification answer: {answer}"))
    }

    /// Resolve a pending clarification from typed owner text (fallback when
    /// inline buttons are unavailable). Returns `None` when no question is
    /// pending for this session.
    pub fn resolve_typed(
        &self,
        owner: &str,
        chat_id: i64,
        session: &str,
        text: &str,
        now: u64,
    ) -> Option<Result<String, String>> {
        let mut pending = self.pending.lock().ok()?;
        let key = pending
            .iter()
            .find(|(_, entry)| {
                entry.owner == owner && entry.chat_id == chat_id && entry.session == session
            })
            .map(|(id, _)| id.clone())?;
        let expired = pending
            .get(&key)
            .is_some_and(|entry| now >= entry.expires_at_unix);
        if expired {
            pending.remove(&key);
            return Some(Err("clarification has expired".to_string()));
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Some(Err("clarification answer is empty".to_string()));
        }
        if trimmed.len() > MAX_CLARIFICATION_ANSWER_BYTES {
            return Some(Err("clarification answer is too long".to_string()));
        }
        let entry = pending.get(&key)?.clone();
        let answer = if let Ok(index) = trimmed.parse::<usize>() {
            if index >= 1 && index <= entry.choices.len() {
                entry.choices[index - 1].clone()
            } else {
                trimmed.to_string()
            }
        } else if let Some(choice) = entry
            .choices
            .iter()
            .find(|choice| choice.eq_ignore_ascii_case(trimmed))
        {
            choice.clone()
        } else {
            trimmed.to_string()
        };
        pending.remove(&key);
        Some(Ok(format!("clarification answer: {answer}")))
    }

    /// Pending question text for a session, for diagnostics/tests.
    pub fn pending_question(&self, session: &str) -> Option<String> {
        let pending = self.pending.lock().ok()?;
        pending
            .values()
            .find(|entry| entry.session == session)
            .map(|entry| entry.question.clone())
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
    fn evicted_pending_approvals_do_not_linger_in_the_write_map() {
        let (_tmp, config, paths) = test_setup();
        let broker = ApprovalBroker::new(&config, &paths);
        let mut nonces = Vec::new();
        for i in 0..(pico_tools::pending::PENDING_CAPACITY + 1) {
            let (tool, args, _) = write_request(&format!("f{i}.txt"), &format!("body {i}"));
            nonces.push(
                broker
                    .request(tool, &args, config.workspace.clone())
                    .unwrap(),
            );
        }
        let listed = broker.pending();
        assert_eq!(listed.len(), pico_tools::pending::PENDING_CAPACITY);
        let first = &nonces[0];
        assert!(listed.iter().all(|(nonce, _)| nonce != first));
        assert!(broker
            .approve("42", first, now_unix())
            .unwrap_err()
            .contains("unknown"));
        // Further churn stays bounded rather than growing the map.
        for i in 0..pico_tools::pending::PENDING_CAPACITY {
            let (tool, args, _) = write_request(&format!("g{i}.txt"), "more");
            broker
                .request(tool, &args, config.workspace.clone())
                .unwrap();
        }
        assert_eq!(
            broker.pending().len(),
            pico_tools::pending::PENDING_CAPACITY
        );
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
    fn gated_shell_terminal_requires_nonce_then_approve_executes() {
        let (tmp, mut config, paths) = terminal_setup();
        config.tools.terminal.allow_commands.clear();
        config.tools.terminal.shell = true;
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let mut gated =
            GatedTerminal::new(terminal_tool(&config), WriteGate::Broker(broker.clone()));
        let args = serde_json::json!({"command": "printf shell > shell-approved.txt"}).to_string();

        let nonce = denied_nonce(gated.execute("terminal", &args));
        assert!(!tmp.path().join("work/shell-approved.txt").exists());
        let notices = broker.drain_notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].1.contains("printf shell > shell-approved.txt"));

        let confirmation = broker.approve("42", &nonce, now_unix()).unwrap();
        assert!(confirmation.contains("executed"), "{confirmation}");
        assert!(tmp.path().join("work/shell-approved.txt").exists());
        assert!(broker.approve("42", &nonce, now_unix()).is_err());
    }

    #[test]
    fn gated_shell_terminal_denied_without_approval_gate() {
        let (_tmp, mut config, _paths) = terminal_setup();
        config.tools.terminal.allow_commands.clear();
        config.tools.terminal.shell = true;
        let mut gated = GatedTerminal::new(terminal_tool(&config), WriteGate::Denied);
        let args = serde_json::json!({"command": "echo nope"}).to_string();
        assert!(gated.execute("terminal", &args).is_denied());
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

    fn approval_button_callback(notice: &ApprovalNotice, approve: bool) -> String {
        let row = &notice.buttons[0];
        row.iter()
            .find(|(label, _)| label == if approve { "Approve" } else { "Deny" })
            .expect("button")
            .1
            .clone()
    }

    fn callback_id(data: &str) -> String {
        match pico_gateway::parse_callback_data(data) {
            pico_gateway::CallbackData::Approve { id }
            | pico_gateway::CallbackData::Deny { id }
            | pico_gateway::CallbackData::Clarification { id, .. } => id,
            pico_gateway::CallbackData::Invalid => panic!("invalid callback data {data}"),
        }
    }

    #[test]
    fn callback_label_mismatch_fails_closed_without_consuming() {
        let (tmp, config, paths) = test_setup();
        let broker = ApprovalBroker::new(&config, &paths);
        let (tool, args, _) = write_request("mismatch.txt", "should not be written\n");
        let nonce = broker
            .request(tool, &args, config.workspace.clone())
            .unwrap();
        let notice = broker.drain_keyboard_notices().pop().expect("notice");
        let approve_id = callback_id(&approval_button_callback(&notice, true));
        let deny_id = callback_id(&approval_button_callback(&notice, false));
        let now = now_unix();
        let err = broker
            .resolve_callback_checked("42", 77, "telegram", &approve_id, now, Some(false))
            .unwrap_err();
        assert!(err.contains("does not match"), "{err}");
        assert!(broker
            .resolve_callback_checked("42", 77, "telegram", &deny_id, now, Some(true))
            .unwrap_err()
            .contains("does not match"));
        assert!(!tmp.path().join("work/mismatch.txt").exists());
        // Genuine button still works after the rejected mismatches.
        let confirmed = broker
            .resolve_callback_checked("42", 77, "telegram", &approve_id, now, Some(true))
            .unwrap();
        assert!(confirmed.contains(&nonce));
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("work/mismatch.txt")).unwrap(),
            "should not be written\n"
        );
    }

    #[test]
    fn keyboard_approval_callback_executes_once_and_fails_closed() {
        let (tmp, config, paths) = test_setup();
        let broker = ApprovalBroker::new(&config, &paths);
        let (tool, args, _) = write_request("cb.txt", "approved via button\n");
        let nonce = broker
            .request(tool, &args, config.workspace.clone())
            .unwrap();
        let notice = broker.drain_keyboard_notices().pop().expect("notice");
        assert_eq!(notice.nonce, nonce);
        let approve_data = approval_button_callback(&notice, true);
        let deny_data = approval_button_callback(&notice, false);
        assert!(
            !approve_data.contains(&nonce),
            "callback data must not expose the raw nonce"
        );
        let approve_id = callback_id(&approve_data);
        let _ = broker.drain_notices();

        let now = now_unix();
        // Wrong owner, chat and session all fail closed without consuming.
        assert!(broker
            .resolve_callback("999", 77, "telegram", &approve_id, now)
            .is_err());
        assert!(broker
            .resolve_callback("42", 88, "telegram", &approve_id, now)
            .is_err());
        assert!(broker
            .resolve_callback("42", 77, "other-session", &approve_id, now)
            .is_err());
        assert!(!tmp.path().join("work/cb.txt").exists());

        // Authorized approval executes exactly once.
        let confirmation = broker
            .resolve_callback("42", 77, "telegram", &approve_id, now)
            .unwrap();
        assert!(confirmation.contains("approved"), "{confirmation}");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("work/cb.txt")).unwrap(),
            "approved via button\n"
        );
        // Replay fails closed.
        assert!(broker
            .resolve_callback("42", 77, "telegram", &approve_id, now)
            .is_err());
        // Deny button for the same already-consumed approval also fails.
        let deny_id = callback_id(&deny_data);
        assert!(broker
            .resolve_callback("42", 77, "telegram", &deny_id, now)
            .is_err());

        // Deny path does not write.
        let (tool, args, _) = write_request("cb-deny.txt", "never\n");
        let _ = broker
            .request(tool, &args, config.workspace.clone())
            .unwrap();
        let notice = broker.drain_keyboard_notices().pop().expect("notice");
        let deny_id = callback_id(&approval_button_callback(&notice, false));
        let reply = broker
            .resolve_callback("42", 77, "telegram", &deny_id, now)
            .unwrap();
        assert!(reply.contains("denied"), "{reply}");
        assert!(!tmp.path().join("work/cb-deny.txt").exists());
    }

    #[test]
    fn expired_keyboard_approval_callback_fails_closed() {
        let (tmp, config, paths) = test_setup();
        let broker = ApprovalBroker::new(&config, &paths);
        let (tool, args, _) = write_request("late-cb.txt", "late\n");
        let _ = broker
            .request(tool, &args, config.workspace.clone())
            .unwrap();
        let notice = broker.drain_keyboard_notices().pop().expect("notice");
        let approve_id = callback_id(&approval_button_callback(&notice, true));
        let now = now_unix();
        let err = broker
            .resolve_callback(
                "42",
                77,
                "telegram",
                &approve_id,
                now + APPROVAL_TTL_SECS + 1,
            )
            .unwrap_err();
        assert!(err.contains("expired"), "{err}");
        assert!(!tmp.path().join("work/late-cb.txt").exists());
    }

    #[test]
    fn clarification_callback_and_typed_fallback_are_one_shot() {
        let broker = ClarificationBroker::new();
        let choices = vec!["Yes".to_string(), "No".to_string()];
        let prompt = broker
            .ask("42", 77, "telegram", "Proceed?", &choices, 100)
            .unwrap();
        assert_eq!(broker.pending_count(), 1);
        assert_eq!(prompt.buttons.len(), 2);
        let data = &prompt.buttons[1][0].1;
        let id = callback_id(data);
        assert_eq!(
            broker.resolve_callback("42", 77, "telegram", &id, 101),
            Ok("clarification answer: No".to_string())
        );
        // Replay fails closed.
        assert!(broker
            .resolve_callback("42", 77, "telegram", &id, 102)
            .is_err());
        assert_eq!(broker.pending_count(), 0);

        // Typed fallback by number and free text.
        let _ = broker
            .ask("42", 77, "telegram", "Proceed?", &choices, 100)
            .unwrap();
        assert_eq!(
            broker.resolve_typed("42", 77, "telegram", "2", 101),
            Some(Ok("clarification answer: No".to_string()))
        );
        assert_eq!(broker.resolve_typed("42", 77, "telegram", "2", 102), None);
        let _ = broker
            .ask("42", 77, "telegram", "Name?", &choices, 100)
            .unwrap();
        assert_eq!(
            broker.resolve_typed("42", 77, "telegram", "custom answer", 101),
            Some(Ok("clarification answer: custom answer".to_string()))
        );

        // Wrong session never sees the pending question.
        let _ = broker
            .ask("42", 77, "telegram", "Proceed?", &choices, 100)
            .unwrap();
        assert_eq!(
            broker.resolve_typed("42", 77, "other-session", "Yes", 101),
            None
        );
    }

    #[test]
    fn expired_clarification_fails_closed() {
        let broker = ClarificationBroker::new();
        let choices = vec!["Yes".to_string()];
        let prompt = broker
            .ask("42", 77, "telegram", "Proceed?", &choices, 100)
            .unwrap();
        let id = callback_id(&prompt.buttons[0][0].1);
        let err = broker
            .resolve_callback("42", 77, "telegram", &id, 100 + CLARIFICATION_TTL_SECS)
            .unwrap_err();
        assert!(err.contains("expired"), "{err}");
        let _ = broker
            .ask("42", 77, "telegram", "Proceed?", &choices, 100)
            .unwrap();
        assert!(matches!(
            broker.resolve_typed("42", 77, "telegram", "1", 100 + CLARIFICATION_TTL_SECS),
            Some(Err(_))
        ));
    }
}
