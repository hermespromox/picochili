//! Durable JSON status snapshot written by the daemon and read by `status`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::{Config, ConfigError};
use crate::paths::{default_data_dir, now_unix, resolve_config_path};

pub const STATUS_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub version: u32,
    pub running: bool,
    pub pid: u32,
    /// Raw `/proc/<pid>/stat` start tick value to reject reused PIDs.
    #[serde(default)]
    pub process_start_ticks: Option<u64>,
    pub started_at: u64,
    pub updated_at: u64,
    pub config_path: String,
    pub data_dir: String,
    pub model_turns_enabled: bool,
    pub telegram_configured: bool,
    pub telegram_polling: bool,
    /// Optional chat channels configured alongside Telegram.
    #[serde(default)]
    pub channels: Vec<String>,
    pub hosts: Vec<String>,
    pub active_turn: bool,
    pub queued_turns: usize,
    pub queue_depth: usize,
    pub last_error: Option<String>,
    /// Active provider label `kind:model` (no secrets).
    #[serde(default)]
    pub active_provider: String,
    #[serde(default)]
    pub semantic_enabled: bool,
    #[serde(default)]
    pub voice_configured: bool,
    #[serde(default)]
    pub a2a_enabled: bool,
    #[serde(default)]
    pub browser_enabled: bool,
    #[serde(default)]
    pub webui_enabled: bool,
}

impl StatusSnapshot {
    pub fn new(config: &Config, config_path: &Path) -> Self {
        let now = now_unix();
        Self {
            version: STATUS_VERSION,
            running: true,
            pid: std::process::id(),
            process_start_ticks: crate::monitoring::process_start_ticks(
                Path::new("/proc"),
                std::process::id(),
            ),
            started_at: now,
            updated_at: now,
            config_path: config_path.display().to_string(),
            data_dir: config.data_dir.display().to_string(),
            model_turns_enabled: config.model_turns_enabled(),
            telegram_configured: config.telegram.token_file.is_file(),
            telegram_polling: false,
            channels: config
                .channels
                .enabled_names()
                .into_iter()
                .map(str::to_string)
                .collect(),
            hosts: config.hosts.iter().map(|h| h.alias.clone()).collect(),
            active_turn: false,
            queued_turns: 0,
            queue_depth: config.limits.queue_depth,
            last_error: None,
            active_provider: format!("{}:{}", config.provider.kind, config.provider.model),
            semantic_enabled: config.memory.semantic.enabled,
            voice_configured: config.voice.configured(),
            a2a_enabled: config.a2a.enabled,
            browser_enabled: config.tools.browser.enabled,
            webui_enabled: config.webui.enabled,
        }
    }
}

pub fn write_status(path: &Path, snapshot: &StatusSnapshot) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(snapshot).map_err(|e| e.to_string())?;
    pico_store::fsutil::atomic_write(path, &bytes).map_err(|e| e.to_string())
}

pub fn read_status(path: &Path) -> Result<Option<StatusSnapshot>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("invalid status snapshot {}: {e}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot read status {}: {err}", path.display())),
    }
}

#[derive(Debug)]
pub enum StatusError {
    Config(ConfigError),
    Storage(String),
}

pub fn status_lines(
    explicit_config: Option<&Path>,
    json_output: bool,
) -> Result<Vec<String>, StatusError> {
    let (config_path, data_dir, provider_label) = match explicit_config {
        Some(path) => {
            let config = Config::load(path).map_err(StatusError::Config)?;
            let label = format!("{}:{}", config.provider.kind, config.provider.model);
            (path.to_path_buf(), config.data_dir, Some(label))
        }
        None => {
            let path = resolve_config_path(None);
            if path.exists() {
                let config = Config::load(&path).map_err(StatusError::Config)?;
                let label = format!("{}:{}", config.provider.kind, config.provider.model);
                (path, config.data_dir, Some(label))
            } else {
                (path, default_data_dir(), None)
            }
        }
    };
    let status_path: PathBuf = data_dir.join("status.json");
    let snapshot = read_status(&status_path).map_err(StatusError::Storage)?;
    let (effective_running, stale_pid) = match &snapshot {
        Some(snap) => {
            let same_process = snap.process_start_ticks.is_some_and(|expected| {
                crate::monitoring::process_start_ticks(Path::new("/proc"), snap.pid)
                    == Some(expected)
            });
            let alive = snap.running && same_process;
            (alive, snap.running && !alive)
        }
        None => (false, false),
    };
    let resource_metrics = if effective_running {
        snapshot.as_ref().map(|snap| {
            let metrics = crate::monitoring::collect_from_proc(Path::new("/proc"), snap.pid);
            crate::monitoring::report_json(
                &metrics,
                Some(now_unix().saturating_sub(snap.started_at)),
                crate::monitoring::active_subagents(&data_dir),
                crate::monitoring::tracked_usage(&data_dir),
            )
        })
    } else {
        None
    };
    let state_label = if effective_running {
        "running"
    } else if snapshot
        .as_ref()
        .is_some_and(|s| s.running && s.process_start_ticks.is_none())
    {
        "daemon_unverified (legacy snapshot without process identity)"
    } else if stale_pid {
        "daemon_not_running (stale pid)"
    } else {
        "daemon_not_running"
    };
    if json_output {
        let mut value = snapshot
            .as_ref()
            .map(|s| serde_json::to_value(s).unwrap_or_else(|_| json!({})))
            .unwrap_or_else(|| json!({}));
        value["ok"] = json!(true);
        value["running"] = json!(effective_running);
        value["state"] = json!(state_label);
        value["status_path"] = json!(status_path.display().to_string());
        value["resource_metrics"] = json!(resource_metrics);
        if let Some(label) = &provider_label {
            if value
                .get("active_provider")
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty)
            {
                value["active_provider"] = json!(label);
            }
        }
        return Ok(vec![value.to_string()]);
    }
    let mut lines = vec![format!("state: {state_label}")];
    if let Some(metrics) = resource_metrics.as_ref() {
        let metric = |key: &str| {
            metrics
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .map_or_else(|| "unavailable".to_string(), |v| v.to_string())
        };
        lines.push(format!(
            "process: rss={} KiB peak={} KiB system_available={} KiB cpu={} ms uptime={} s active_subagents={}",
            metric("ram_rss_kib"),
            metric("ram_peak_kib"),
            metric("system_mem_available_kib"),
            metric("cpu_time_ms"),
            metric("uptime_seconds"),
            metric("active_subagents")
        ));
    }
    if let Some(label) = &provider_label {
        lines.push(format!("provider: {label}"));
    }
    match snapshot {
        Some(snap) => {
            lines.push(format!("pid: {}", snap.pid));
            lines.push(format!("config: {}", snap.config_path));
            lines.push(format!("data_dir: {}", snap.data_dir));
            lines.push(format!(
                "model_turns: {}",
                if snap.model_turns_enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ));
            lines.push(format!(
                "telegram: configured={} polling={}",
                snap.telegram_configured, snap.telegram_polling
            ));
            if !snap.channels.is_empty() {
                lines.push(format!("channels: {}", snap.channels.join(", ")));
            }
            lines.push(format!("hosts: {}", snap.hosts.join(", ")));
            lines.push(format!(
                "semantic: {}",
                if snap.semantic_enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ));
            lines.push(format!(
                "voice: {}",
                if snap.voice_configured {
                    "configured"
                } else {
                    "disabled"
                }
            ));
            lines.push(format!(
                "a2a: {}",
                if snap.a2a_enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ));
            lines.push(format!(
                "tools.browser: {}",
                if snap.browser_enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ));
            lines.push(format!(
                "webui: {}",
                if snap.webui_enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ));
            if !snap.active_provider.is_empty() {
                lines.push(format!("active_provider: {}", snap.active_provider));
            }
            lines.push(format!(
                "turns: active={} queued={}/{}",
                snap.active_turn, snap.queued_turns, snap.queue_depth
            ));
            if let Some(err) = &snap.last_error {
                lines.push(format!("last_error: {err}"));
            }
        }
        None => {
            lines.push(format!("config: {}", config_path.display()));
            lines.push(format!("data_dir: {}", data_dir.display()));
            lines.push("daemon has not written a status snapshot".to_string());
        }
    }
    Ok(lines)
}
