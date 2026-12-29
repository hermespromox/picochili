//! Bounded one-shot turns for daemon HTTP surfaces (A2A and web UI).
//!
//! These turns use the same pipeline as `run` but force read-only workspace
//! tools: mutating workspace tools and the terminal are behind
//! `WriteGate::Denied`, and web/browser/subagent/MCP/hooks are disabled. Each
//! turn runs on a worker thread with its own current-thread runtime so the
//! synchronous `WebhookHandler`/`WebChatBackend` callers stay simple.

use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use crate::approvals::WriteGate;
use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::run::{execute_turn_streaming, TurnExtras};

/// Synchronous one-shot reply source shared by A2A and the web UI.
pub trait ReadOnlyTurnRunner: Send + Sync {
    fn run(&self, prompt: &str) -> Result<String, String>;
}

/// Default runner executing `execute_turn_streaming` on a dedicated thread.
pub struct DaemonTurnRunner {
    config: Config,
    paths: RuntimePaths,
    channel: String,
    timeout: Duration,
    refresh: Option<Arc<crate::semantic_refresh::SemanticRefresher>>,
}

impl DaemonTurnRunner {
    pub fn new(config: &Config, paths: &RuntimePaths, channel: &str, timeout_secs: u64) -> Self {
        Self {
            config: config.clone(),
            paths: paths.clone(),
            channel: channel.to_string(),
            timeout: Duration::from_secs(timeout_secs.max(1)),
            refresh: None,
        }
    }

    /// Share the daemon's single debounced semantic-memory refresher.
    pub fn with_refresh(
        mut self,
        refresh: Option<Arc<crate::semantic_refresh::SemanticRefresher>>,
    ) -> Self {
        self.refresh = refresh;
        self
    }
}

pub(crate) fn read_only_config(config: &Config) -> Config {
    let mut cfg = config.clone();
    cfg.tools.web.enabled = false;
    cfg.tools.terminal.enabled = false;
    cfg.tools.subagent.enabled = false;
    cfg.tools.browser.enabled = false;
    cfg.tools.orchestra.enabled = false;
    cfg.tools.presets.enabled = false;
    cfg.hooks.hooks.clear();
    cfg.mcp.servers.clear();
    cfg
}

impl ReadOnlyTurnRunner for DaemonTurnRunner {
    fn run(&self, prompt: &str) -> Result<String, String> {
        if prompt.trim().is_empty() {
            return Err("prompt must not be empty".to_string());
        }
        let config = read_only_config(&self.config);
        let paths = self.paths.clone();
        let channel = self.channel.clone();
        let timeout = self.timeout;
        let refresh = self.refresh.clone();
        let prompt = prompt.to_string();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| -> Result<String, String> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("turn runtime: {e}"))?;
                runtime.block_on(async move {
                    let mut on_event = |_event| {};
                    let turn = execute_turn_streaming(
                        &config,
                        &paths,
                        None,
                        &prompt,
                        None,
                        WriteGate::Denied,
                        TurnExtras {
                            attachments: None,
                            mcp: None,
                            preconnected_mcp: true,
                            channel,
                            refresh,
                            agent_runs: None,
                            step_hooks: None,
                            steering: None,
                            extra_system: None,
                        },
                        &mut on_event,
                    );
                    match tokio::time::timeout(timeout, turn).await {
                        Ok(Ok(report)) => Ok(report.final_text),
                        Ok(Err(err)) => Err(format!("{}: {}", err.kind, err.message)),
                        Err(_) => Err(format!("turn timed out after {}s", timeout.as_secs())),
                    }
                })
            })();
            let _ = tx.send(result);
        });
        rx.recv()
            .map_err(|_| "turn worker thread terminated unexpectedly".to_string())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_config_disables_side_effect_surfaces() {
        let tmp = tempfile::TempDir::new().unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/token"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[tools.web]
enabled = true
[tools.terminal]
enabled = true
allow_commands = ["echo"]
[tools.subagent]
enabled = true
[tools.browser]
enabled = true
[tools.orchestra]
enabled = true
"#,
            tmp.path().join("data").display(),
            tmp.path().join("work").display()
        );
        let config = Config::parse_str(&text).unwrap();
        let ro = read_only_config(&config);
        assert!(!ro.tools.web.enabled);
        assert!(!ro.tools.terminal.enabled);
        assert!(!ro.tools.subagent.enabled);
        assert!(!ro.tools.browser.enabled);
        assert!(!ro.tools.orchestra.enabled);
        assert!(config.tools.web.enabled);
        assert!(config.tools.orchestra.enabled);
    }
}
