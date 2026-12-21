//! `picohermes tui` subcommand: a `pico_tui::ChatBackend` over the existing
//! one-shot streaming turn pipeline (context + SSE stream + AgentTools +
//! approvals + hooks + MCP).
//!
//! Commands: `pico_tui::TuiApp` handles `/help`, `/clear`, `/new`, `/status`
//! and `/quit` locally. `/approve` and `/deny` are emitted by `TuiApp` as
//! `TuiAction::Command`, which `pico_tui::run` currently reports as unhandled,
//! so this backend cannot receive them; mutating tools stay denied in the TUI
//! (same as one-shot `run` without `--approve-writes`).

use std::collections::HashSet;
use std::time::Duration;

use pico_agent::StreamEvent;
use pico_tui::{BackendEvent, ChatBackend};

use crate::approvals::WriteGate;
use crate::config::Config;
use crate::mcp::McpRuntime;
use crate::paths::{generate_session_id, validate_session_id, RuntimePaths};
use crate::run::{execute_turn_streaming, TurnExtras};

/// Title shown in the TUI header.
pub const TUI_TITLE: &str = "PicoHermes TUI";

/// Chat backend driving one-shot turns for the TUI.
pub struct TuiBackend {
    config: Config,
    paths: RuntimePaths,
    session: Option<String>,
    mcp: Option<McpRuntime>,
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
        Ok(Self {
            config,
            paths,
            session,
            mcp,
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
        };
        let result = self.runtime.block_on(execute_turn_streaming(
            &self.config,
            &self.paths,
            Some(&session),
            prompt,
            None,
            WriteGate::Denied,
            extras,
            &mut callback,
        ));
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
    fn tool_summary_is_bounded() {
        assert_eq!(tool_summary("  "), "…");
        assert_eq!(tool_summary("{\"a\":1}"), "{\"a\":1}");
        let long = "x".repeat(200);
        let summary = tool_summary(&long);
        assert!(summary.ends_with('…'));
        assert!(summary.len() <= 84);
    }
}
