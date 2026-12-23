//! Read-only operational views shared by the TUI and the optional Web UI.
//!
//! Every list is bounded and only reports sanitized metadata (ids, statuses,
//! counters). Nothing here loads secret files or returns raw model reasoning.

use std::path::Path;

use pico_store::tasks::{TaskStatus, TaskStore};

use crate::approvals::ApprovalBroker;
use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::status::read_status;

/// Build profile selected at compile time.
pub fn build_profile() -> &'static str {
    if cfg!(feature = "workstation") {
        "workstation"
    } else if cfg!(feature = "standard") {
        "standard"
    } else {
        "minimal"
    }
}

/// Compiled target label (execution is not proven by cross-compilation).
pub fn target_label() -> String {
    format!(
        "{}-{}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS,
        std::env::consts::FAMILY
    )
}

/// Runtime capabilities after applying configuration to compiled features.
pub fn runtime_capabilities(config: &Config) -> Vec<(&'static str, bool, String)> {
    let webui = config.webui.enabled;
    let mcp_servers = config
        .mcp
        .servers
        .iter()
        .filter(|server| server.enabled)
        .count();
    let channels = config.channels.enabled_names().len() + 1;
    vec![
        (
            "tui",
            cfg!(feature = "tui"),
            if cfg!(feature = "tui") {
                "compiled".to_string()
            } else {
                "not compiled in this build".to_string()
            },
        ),
        (
            "ssh",
            cfg!(feature = "ssh"),
            if cfg!(feature = "ssh") {
                "compiled".to_string()
            } else {
                "not compiled in this build".to_string()
            },
        ),
        ("mcp", true, format!("{mcp_servers} enabled server(s)")),
        (
            "webui",
            webui,
            if webui {
                format!(
                    "enabled bind={} path={}",
                    config.webui.bind, config.webui.path
                )
            } else {
                "disabled in config".to_string()
            },
        ),
        (
            "a2a",
            config.a2a.enabled,
            if config.a2a.enabled {
                format!("enabled bind={} path={}", config.a2a.bind, config.a2a.path)
            } else {
                "disabled in config".to_string()
            },
        ),
        (
            "browser",
            config.tools.browser.enabled,
            if config.tools.browser.enabled {
                "enabled (external CDP endpoint required)".to_string()
            } else {
                "disabled in config".to_string()
            },
        ),
        (
            "voice",
            config.voice.configured(),
            if config.voice.configured() {
                "configured".to_string()
            } else {
                "disabled in config".to_string()
            },
        ),
        (
            "semantic",
            config.memory.semantic.enabled,
            if config.memory.semantic.enabled {
                "enabled".to_string()
            } else {
                "disabled in config".to_string()
            },
        ),
        (
            "documents",
            config.tools.documents.enabled,
            if config.tools.documents.enabled {
                "enabled".to_string()
            } else {
                "disabled in config".to_string()
            },
        ),
        (
            "orchestra",
            config.tools.orchestra.enabled,
            if config.tools.orchestra.enabled {
                "enabled".to_string()
            } else {
                "disabled in config".to_string()
            },
        ),
        ("channels", true, format!("{channels} configured")),
    ]
}

/// Capability line format shared by doctor and diagnostics.
pub fn capability_lines(config: &Config) -> Vec<String> {
    runtime_capabilities(config)
        .into_iter()
        .map(|(name, enabled, detail)| {
            format!(
                "capability.{name}: {} ({detail})",
                if enabled { "enabled" } else { "disabled" }
            )
        })
        .collect()
}

/// Maximum rows returned per dashboard collection before pagination.
pub const MAX_OPS_ROWS: usize = 500;
/// Maximum bytes kept for a single dashboard summary field.
pub const MAX_SUMMARY_BYTES: usize = 160;

fn bound(text: &str, max_bytes: usize) -> String {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub id: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRow {
    pub id: String,
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    pub id: String,
    pub role: String,
    pub state: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsageView {
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityRow {
    pub name: String,
    pub enabled: bool,
    pub detail: String,
}

fn task_status_str(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Running => "running",
        TaskStatus::Paused => "paused",
        TaskStatus::Done => "done",
        TaskStatus::Failed => "failed",
        TaskStatus::Interrupted => "interrupted",
        TaskStatus::Blocked => "blocked",
    }
}

/// Bounded session list from the durable session store.
pub fn sessions(config: &Config, paths: &RuntimePaths) -> Vec<SessionRow> {
    let Ok(lines) = crate::sessions::list_sessions(config, paths) else {
        return Vec::new();
    };
    lines
        .into_iter()
        .filter(|line| line != "no sessions")
        .take(MAX_OPS_ROWS)
        .map(|line| {
            let mut parts = line.splitn(2, '\t');
            let id = parts.next().unwrap_or_default().to_string();
            let summary = parts.next().unwrap_or("").replace('\t', " ");
            SessionRow {
                id: bound(&id, MAX_SUMMARY_BYTES),
                summary: bound(&summary, MAX_SUMMARY_BYTES),
            }
        })
        .collect()
}

/// Bounded task board from the persistent task store.
pub fn tasks(data_dir: &Path) -> Vec<TaskRow> {
    let Ok(store) = TaskStore::new(crate::tasks_cli::tasks_dir(data_dir)) else {
        return Vec::new();
    };
    store
        .list()
        .into_iter()
        .take(MAX_OPS_ROWS)
        .map(|task| TaskRow {
            id: bound(&task.id, MAX_SUMMARY_BYTES),
            title: bound(&task.title, MAX_SUMMARY_BYTES),
            status: task_status_str(task.status).to_string(),
        })
        .collect()
}

/// Agent state board derived from the live status snapshot and config.
pub fn agents(
    config: &Config,
    status: Option<&crate::status::StatusSnapshot>,
    pending_approvals: usize,
) -> Vec<AgentRow> {
    let active = status.is_some_and(|s| s.active_turn);
    let queued = status.map(|s| s.queued_turns).unwrap_or(0);
    let main_state = if pending_approvals > 0 {
        "blocked (approval pending)"
    } else if active {
        "active"
    } else if queued > 0 {
        "queued"
    } else {
        "idle"
    };
    let provider = format!("{}:{}", config.provider.kind, config.provider.model);
    let mut rows = vec![AgentRow {
        id: "main".to_string(),
        role: "primary".to_string(),
        state: main_state.to_string(),
        detail: bound(
            &format!("provider={provider} queued={queued} pending_approvals={pending_approvals}"),
            MAX_SUMMARY_BYTES,
        ),
    }];
    rows.push(AgentRow {
        id: "subagent".to_string(),
        role: "delegate".to_string(),
        state: if config.tools.subagent.enabled {
            "available"
        } else {
            "disabled"
        }
        .to_string(),
        detail: format!("max_turns={}", config.tools.subagent.max_turns),
    });
    rows.push(AgentRow {
        id: "orchestra".to_string(),
        role: "delegate_agents".to_string(),
        state: if config.tools.orchestra.enabled {
            "available"
        } else {
            "disabled"
        }
        .to_string(),
        detail: format!(
            "max_agents={} mode={}",
            config.tools.orchestra.max_agents, config.tools.orchestra.mode
        ),
    });
    rows.push(AgentRow {
        id: "telegram".to_string(),
        role: "channel".to_string(),
        state: if status.is_some_and(|s| s.telegram_polling) {
            "running"
        } else if status.is_some() {
            "idle"
        } else {
            "not reported"
        }
        .to_string(),
        detail: format!("hosts={}", config.hosts.len()),
    });
    rows
}

/// Compact usage counters available without loading provider billing data.
pub fn usage(config: &Config, paths: &RuntimePaths) -> UsageView {
    let sessions = sessions(config, paths).len() as u64;
    let tasks = tasks(&config.data_dir).len() as u64;
    let status = read_status(&paths.data_dir.join("status.json"))
        .ok()
        .flatten();
    let detail = format!(
        "active_turn={} queued={} queue_depth={} sessions={} tasks={} (token usage is not persisted in this build)",
        status.as_ref().is_some_and(|s| s.active_turn),
        status.as_ref().map(|s| s.queued_turns).unwrap_or(0),
        status
            .as_ref()
            .map(|s| s.queue_depth)
            .unwrap_or(config.limits.queue_depth),
        sessions,
        tasks
    );
    UsageView {
        turns: sessions,
        input_tokens: 0,
        output_tokens: 0,
        detail: bound(&detail, 512),
    }
}

/// Capability board including disabled features and compiled target limits.
pub fn capabilities(config: &Config) -> Vec<CapabilityRow> {
    let mut rows: Vec<CapabilityRow> = runtime_capabilities(config)
        .into_iter()
        .map(|(name, enabled, detail)| CapabilityRow {
            name: name.to_string(),
            enabled,
            detail: bound(&detail, MAX_SUMMARY_BYTES),
        })
        .collect();
    rows.push(CapabilityRow {
        name: "build_profile".to_string(),
        enabled: true,
        detail: format!(
            "{} on {} (compiled target; cross-compilation is not execution proof)",
            build_profile(),
            target_label()
        ),
    });
    rows
}

/// Pending approval rows, bounded, from the shared approval broker.
pub fn approvals(broker: Option<&ApprovalBroker>) -> Vec<(String, String)> {
    broker
        .map(|broker| {
            broker
                .pending()
                .into_iter()
                .take(128)
                .map(|(id, summary)| (bound(&id, MAX_SUMMARY_BYTES), bound(&summary, 1024)))
                .collect()
        })
        .unwrap_or_default()
}

/// Read the current status snapshot next to `data_dir` (if any).
pub fn status_snapshot(paths: &RuntimePaths) -> Option<crate::status::StatusSnapshot> {
    read_status(&paths.data_dir.join("status.json"))
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.example.invalid/v1"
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
"#;

    #[test]
    fn capabilities_include_disabled_features_and_build_profile() {
        let config = Config::parse_str(BASE).unwrap();
        let rows = capabilities(&config);
        assert!(rows.iter().any(|r| r.name == "webui" && !r.enabled));
        assert!(rows
            .iter()
            .any(|r| r.name == "build_profile" && r.detail.contains("compiled target")));
    }

    #[test]
    fn agents_show_blocked_state_when_approvals_pending() {
        let config = Config::parse_str(BASE).unwrap();
        let rows = agents(&config, None, 2);
        let main = rows.iter().find(|r| r.id == "main").unwrap();
        assert!(main.state.contains("blocked"));
        assert!(main.detail.contains("pending_approvals=2"));
    }
}
