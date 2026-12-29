//! `picochili tui` subcommand: a `pico_tui::ChatBackend` over the existing
//! one-shot streaming turn pipeline (context + SSE stream + AgentTools +
//! approvals + hooks + MCP).
//!
//! `TuiApp` handles `/help`, `/clear`, `/new`, `/status` and `/quit` locally.
//! `/approve <id>` and `/deny <id>` are routed to `ChatBackend::submit_command`
//! and resolved against the same [`ApprovalBroker`] used by the daemon and
//! Telegram. Mutating tool calls queue pending approvals and are reported to
//! the transcript via `BackendEvent::ApprovalRequest`.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use pico_agent::StreamEvent;
use pico_tui::{
    BackendEvent, ChatBackend, DashboardAgent, DashboardApproval, DashboardCapability,
    DashboardSession, DashboardSnapshot, DashboardTask, DashboardUsage,
};

use crate::approvals::{ApprovalBroker, WriteGate};
use crate::config::Config;
use crate::mcp::McpRuntime;
use crate::paths::{generate_session_id, validate_session_id, RuntimePaths};
use crate::run::{execute_turn_streaming, TurnExtras};
use crate::semantic_refresh::SemanticRefresher;

/// Title shown in the TUI header.
pub const TUI_TITLE: &str = "PicoChili TUI";
/// Bound on approval summaries surfaced as TUI events.
pub const MAX_APPROVAL_SUMMARY_BYTES: usize = 1024;

/// Chat backend driving one-shot turns for the TUI.
pub struct TuiBackend {
    config: Config,
    paths: RuntimePaths,
    session: Option<String>,
    mcp: Option<McpRuntime>,
    broker: Arc<ApprovalBroker>,
    refresh: Option<Arc<SemanticRefresher>>,
    agent_runs: Arc<crate::agent_runs::AgentRunManager>,
    runtime: tokio::runtime::Runtime,
}

impl TuiBackend {
    /// Construct the backend; `session` may be an existing session id.
    pub fn new(
        config: Config,
        paths: RuntimePaths,
        session: Option<String>,
        mcp: Option<McpRuntime>,
    ) -> Result<Self, String> {
        if let Some(id) = &session {
            validate_session_id(id).map_err(|(_, _, message)| message)?;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("cannot create runtime: {e}"))?;
        let broker = Arc::new(ApprovalBroker::new(&config, &paths));
        let refresh = SemanticRefresher::from_config(&config, &paths).map(Arc::new);
        let agent_runs = Arc::new(crate::agent_runs::AgentRunManager::open(&config, &paths)?);
        Ok(Self {
            config,
            paths,
            session,
            mcp,
            broker,
            refresh,
            agent_runs,
            runtime,
        })
    }

    fn handle_resume(&mut self, prompt: &str, on_event: &mut dyn FnMut(BackendEvent)) -> bool {
        let trimmed = prompt.trim();
        let Some(rest) = trimmed.strip_prefix("/resume") else {
            return false;
        };
        let id = rest.trim();
        if id.is_empty() {
            on_event(BackendEvent::Error(
                "usage: /resume <session-id>".to_string(),
            ));
            return true;
        }
        match validate_session_id(id) {
            Ok(()) => {
                self.session = Some(id.to_string());
                on_event(BackendEvent::Done {
                    text: format!("resumed session {id}"),
                });
            }
            Err((_, _, message)) => on_event(BackendEvent::Error(message)),
        }
        true
    }
}

fn tool_summary(arguments_fragment: &str) -> String {
    let trimmed = arguments_fragment.trim();
    if trimmed.is_empty() {
        "…".to_string()
    } else if trimmed.len() <= 80 {
        trimmed.to_string()
    } else {
        let mut end = 80;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &trimmed[..end])
    }
}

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

/// Parse an exact `/approve <id>` or `/deny <id>` command.
fn parse_approval_command(command: &str) -> Result<(bool, &str), String> {
    let mut parts = command.split_whitespace();
    let verb = parts.next().unwrap_or("");
    let id = parts.next().unwrap_or("");
    if parts.next().is_some() || id.is_empty() {
        return Err("usage: /approve <id> or /deny <id>".to_string());
    }
    match verb.to_ascii_lowercase().as_str() {
        "/approve" => Ok((true, id)),
        "/deny" => Ok((false, id)),
        _ => Err("usage: /approve <id> or /deny <id>".to_string()),
    }
}

impl ChatBackend for TuiBackend {
    fn submit(&mut self, prompt: &str, on_event: &mut dyn FnMut(BackendEvent)) {
        if self.handle_resume(prompt, on_event) {
            return;
        }
        let session = match self.session.clone() {
            Some(id) => id,
            None => {
                let id = generate_session_id("tui");
                self.session = Some(id.clone());
                id
            }
        };
        let mut seen_tools: HashSet<usize> = HashSet::new();
        let mut seen_text = false;
        let mut callback = |event: StreamEvent| match event {
            StreamEvent::TextDelta(delta) => {
                if !delta.is_empty() {
                    seen_text = true;
                    on_event(BackendEvent::Delta(delta));
                }
            }
            StreamEvent::ToolCallDelta {
                index,
                name: Some(name),
                arguments_fragment,
                ..
            } => {
                if seen_tools.insert(index) {
                    on_event(BackendEvent::ToolCall {
                        name,
                        summary: tool_summary(&arguments_fragment),
                    });
                }
            }
            StreamEvent::ToolCallDelta { .. } => {}
            _ => {}
        };
        let extras = TurnExtras {
            attachments: None,
            mcp: self.mcp.clone(),
            preconnected_mcp: true,
            channel: "tui".to_string(),
            refresh: self.refresh.clone(),
            agent_runs: Some(Arc::clone(&self.agent_runs)),
            step_hooks: None,
            steering: None,
            extra_system: None,
        };
        let result = self.runtime.block_on(execute_turn_streaming(
            &self.config,
            &self.paths,
            Some(&session),
            prompt,
            None,
            WriteGate::Broker(self.broker.clone()),
            extras,
            &mut callback,
        ));
        // Surface pending approvals queued by the turn and clear notices so
        // they do not accumulate in memory.
        let pending = self.broker.pending();
        let _ = self.broker.drain_notices();
        for (id, summary) in pending {
            on_event(BackendEvent::ApprovalRequest {
                id,
                summary: bound_utf8(&summary, MAX_APPROVAL_SUMMARY_BYTES),
            });
        }
        match result {
            Ok(report) => {
                let text = if report.final_text.is_empty() && !seen_text {
                    String::new()
                } else {
                    report.final_text
                };
                on_event(BackendEvent::Done { text });
            }
            Err(error) => {
                if let Some(text) = error.final_text.clone() {
                    if !text.is_empty() {
                        on_event(BackendEvent::Done { text });
                    }
                }
                on_event(BackendEvent::Error(error.message));
            }
        }
    }

    fn submit_command(&mut self, command: &str) -> Result<String, String> {
        if command.split_whitespace().next().is_some_and(|first| {
            first.eq_ignore_ascii_case("/agents")
                || first.to_ascii_lowercase().starts_with("/agents@")
        }) {
            return match pico_gateway::parse_command(command) {
                Some(pico_gateway::Command::Agents(cmd)) => {
                    let owner = self.config.telegram.owner_id.to_string();
                    let session = self
                        .session
                        .clone()
                        .unwrap_or_else(|| "default".to_string());
                    Ok(crate::agent_runs::handle_agents_command_text(
                        &self.agent_runs,
                        &owner,
                        &session,
                        &cmd,
                    ))
                }
                _ => Err("usage: /agents [list|show|stop|steer|resume]".to_string()),
            };
        }
        let trimmed = command.trim();
        if trimmed.to_ascii_lowercase().starts_with("/update") {
            let mut parts = trimmed.split_whitespace();
            let _ = parts.next();
            let arg = parts.next().unwrap_or("");
            if parts.next().is_some() {
                return Err("usage: /update [check|apply]".to_string());
            }
            return match arg.to_ascii_lowercase().as_str() {
                "--check" | "check" => Ok(crate::update::check_summary_for_chat()),
                "" | "apply" | "--apply" => Ok(crate::update::apply_summary_for_chat()),
                _ => Err("usage: /update [check|apply]".to_string()),
            };
        }
        let (approve, id) = parse_approval_command(command)?;
        self.broker.decide(id, approve)
    }

    fn dashboard(&mut self) -> DashboardSnapshot {
        let status = crate::ops::status_snapshot(&self.paths);
        let pending = crate::ops::approvals(Some(&self.broker));
        let usage = crate::ops::usage(&self.config, &self.paths);
        DashboardSnapshot {
            sessions: crate::ops::sessions(&self.config, &self.paths)
                .into_iter()
                .map(|row| DashboardSession {
                    id: row.id,
                    summary: row.summary,
                })
                .collect(),
            tasks: crate::ops::tasks(&self.config.data_dir)
                .into_iter()
                .map(|row| DashboardTask {
                    id: row.id,
                    title: row.title,
                    status: row.status,
                })
                .collect(),
            agents: crate::ops::agents(&self.config, status.as_ref(), pending.len())
                .into_iter()
                .map(|row| DashboardAgent {
                    id: row.id,
                    role: row.role,
                    state: row.state,
                    detail: row.detail,
                })
                .collect(),
            approvals: pending
                .into_iter()
                .map(|(id, summary)| DashboardApproval { id, summary })
                .collect(),
            usage: DashboardUsage {
                turns: usage.turns,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                detail: usage.detail,
            },
            capabilities: crate::ops::capabilities(&self.config)
                .into_iter()
                .map(|row| DashboardCapability {
                    name: row.name,
                    enabled: row.enabled,
                    detail: row.detail,
                })
                .collect(),
        }
    }

    fn diagnostics(&mut self, scope: &str) -> Result<String, String> {
        if scope != "local" {
            return Err("only local diagnostics are supported; nothing is uploaded".to_string());
        }
        let config_path = crate::paths::resolve_config_path(None);
        Ok(crate::diagnostics::local_report(
            &self.config,
            &self.paths,
            Some(&config_path),
        ))
    }
}

/// Run the interactive TUI until the user quits.
pub fn run(config: Config, paths: RuntimePaths, session: Option<String>) -> Result<(), String> {
    if let Some(id) = &session {
        validate_session_id(id).map_err(|(_, _, message)| message)?;
    }
    let mcp = McpRuntime::connect(&config);
    if let Some(runtime) = &mcp {
        for error in runtime.errors() {
            eprintln!("notice: {error}");
        }
    }
    let backend = TuiBackend::new(config, paths, session, mcp)?;
    pico_tui::run(backend, TUI_TITLE).map_err(|e| format!("tui failed: {e}"))
}

/// Helper used by tests to construct a backend promptly.
pub fn backend_for_test(
    config: Config,
    paths: RuntimePaths,
    session: Option<String>,
) -> Result<TuiBackend, String> {
    TuiBackend::new(config, paths, session, None)
}

/// Unused duration constant kept for future `/cancel` support.
pub const TUI_POLL: Duration = Duration::from_millis(50);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::GatedTerminal;
    use pico_agent::ToolExecutor;
    use pico_tools::terminal::{TerminalConfig, TerminalTool};

    fn temp_config() -> (tempfile::TempDir, Config, RuntimePaths) {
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
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
            dir.path().join("data").display(),
            dir.path().join("work").display(),
            dir.path().join("missing-key").display(),
            dir.path().join("missing-token").display()
        );
        let config = Config::parse_str(&text).unwrap();
        let paths = RuntimePaths::from_config(&config);
        (dir, config, paths)
    }

    fn queue_pending(backend: &TuiBackend) -> String {
        let terminal = TerminalTool::new(
            backend.config.workspace.clone(),
            TerminalConfig {
                enabled: true,
                allow_commands: vec!["echo".to_string()],
                timeout_secs: 5,
                max_output_bytes: 1024,
                cwd_subdir: None,
                shell: false,
            },
        );
        let mut gated = GatedTerminal::new(terminal, WriteGate::Broker(backend.broker.clone()));
        gated.execute("terminal", r#"{"command":"echo hi"}"#);
        backend
            .broker
            .pending()
            .first()
            .map(|(id, _)| id.clone())
            .unwrap()
    }

    #[test]
    fn submit_reports_model_disabled_as_error_event() {
        let (_dir, config, paths) = temp_config();
        let mut backend = backend_for_test(config, paths, Some("tui-test".to_string())).unwrap();
        let mut events = Vec::new();
        backend.submit("hello", &mut |event| events.push(event));
        assert!(events
            .iter()
            .any(|e| matches!(e, BackendEvent::Error(msg) if msg.contains("disabled"))));
    }

    #[test]
    fn resume_command_validates_and_sets_session() {
        let (_dir, config, paths) = temp_config();
        let mut backend = backend_for_test(config, paths, None).unwrap();
        let mut events = Vec::new();
        backend.submit("/resume session-2", &mut |event| events.push(event));
        assert_eq!(backend.session.as_deref(), Some("session-2"));
        assert!(events
            .iter()
            .any(|e| matches!(e, BackendEvent::Done { text } if text.contains("session-2"))));

        let mut events = Vec::new();
        backend.submit("/resume bad/id", &mut |event| events.push(event));
        assert!(events.iter().any(|e| matches!(e, BackendEvent::Error(_))));
        assert_eq!(backend.session.as_deref(), Some("session-2"));
    }

    #[test]
    fn submit_command_routes_approve_and_deny_to_broker() {
        let (_dir, config, paths) = temp_config();
        let mut backend = backend_for_test(config, paths, None).unwrap();
        let approve_id = queue_pending(&backend);
        let result = backend
            .submit_command(&format!("/approve {approve_id}"))
            .unwrap();
        assert!(result.contains("approved"), "{result}");
        assert!(backend.broker.pending().is_empty());
        // Single-use: approving again fails.
        assert!(backend
            .submit_command(&format!("/approve {approve_id}"))
            .is_err());

        let deny_id = queue_pending(&backend);
        let result = backend.submit_command(&format!("/deny {deny_id}")).unwrap();
        assert!(result.contains("denied"), "{result}");
        assert!(backend.broker.pending().is_empty());

        assert!(backend.submit_command("/approve").is_err());
        assert!(backend.submit_command("/approve a b").is_err());
        assert!(backend.submit_command("/deny unknown").is_err());
    }

    #[test]
    fn tool_summary_is_bounded() {
        assert_eq!(tool_summary("  "), "…");
        assert_eq!(tool_summary("{\"a\":1}"), "{\"a\":1}");
        let long = "x".repeat(200);
        let summary = tool_summary(&long);
        assert!(summary.ends_with('…'));
        assert!(summary.len() <= 84);
    }

    #[test]
    fn agents_command_lists_and_shows_scoped_child_runs() {
        let (_dir, config, paths) = temp_config();
        let mut backend =
            backend_for_test(config.clone(), paths, Some("tui-test".to_string())).unwrap();
        let now = crate::paths::now_unix();
        let record = crate::agent_runs::AgentRunRecord {
            id: "run-tui-1".to_string(),
            parent_id: None,
            session: "tui-test".to_string(),
            owner: config.telegram.owner_id.to_string(),
            name: "researcher".to_string(),
            task_brief: "read the docs".to_string(),
            status: crate::agent_runs::AgentRunStatus::Completed,
            created_at: now,
            started_at: Some(now),
            updated_at: now,
            finished_at: Some(now),
            turns: 2,
            tool_calls: 3,
            last_tool: Some("read_file".to_string()),
            terminal_reason: None,
            result_ref: Some("results/run-tui-1.txt".to_string()),
            result_bytes: 42,
            attempts: 1,
            request_id: None,
            pending_steer: Vec::new(),
            last_steer_seq: 0,
            checkpoint_ref: None,
            resumed: 0,
            spec: None,
        };
        backend.agent_runs.store().put(&record).unwrap();

        let list = backend.submit_command("/agents list").unwrap();
        assert!(list.contains("run-tui-1"), "{list}");
        assert!(list.contains("status=completed"), "{list}");
        let show = backend.submit_command("/agents show run-tui-1").unwrap();
        assert!(show.contains("name: researcher"), "{show}");
        assert!(show.contains("task: read the docs"), "{show}");
        assert!(show.contains("result_ref: results/run-tui-1.txt"), "{show}");
        assert!(!show.contains("transcript:"), "{show}");
        let help = backend.submit_command("/agents help").unwrap();
        assert!(help.contains("/agents"), "{help}");
        assert!(help.contains("list"), "{help}");

        // Other session sees no agents and cannot show the run.
        backend.session = Some("other-session".to_string());
        assert_eq!(
            backend.submit_command("/agents list").unwrap(),
            "no child agents in this session"
        );
        assert!(backend
            .submit_command("/agents show run-tui-1")
            .unwrap()
            .contains("agents error"));
    }
}
