//! Filesystem layout derived from the configured `data_dir`.
//!
//! Canonical paths:
//! * `data_dir/memories/{MEMORY.md,USER.md}` approved memory documents
//! * `data_dir/sessions/` segmented session store
//! * `data_dir/skills/` active skill root; versions in `data_dir/skill-state/`
//! * `data_dir/outbox.jsonl` durable alert/Telegram outbox
//! * `data_dir/imported/` isolated, inactive `import-hermes` landing area

use crate::config::Config;
use crate::exit::ExitCode;
use pico_store::fsutil::ensure_dir_700;
use pico_store::{StoreConfig, DEFAULT_MAX_SEGMENT_BYTES, DEFAULT_QUOTA_BYTES};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub data_dir: PathBuf,
    pub memory_dir: PathBuf,
    pub memory_md: PathBuf,
    pub user_md: PathBuf,
    pub sessions_dir: PathBuf,
    pub skills_dir: PathBuf,
    pub skill_state_dir: PathBuf,
    pub outbox_path: PathBuf,
    pub status_path: PathBuf,
    pub telegram_state_path: PathBuf,
    pub scheduler_state_path: PathBuf,
    pub schedules_path: PathBuf,
    pub workflows_dir: PathBuf,
    pub imported_dir: PathBuf,
    pub attachments_dir: PathBuf,
    pub oauth_dir: PathBuf,
}

impl RuntimePaths {
    pub fn from_config(config: &Config) -> Self {
        let data_dir = config.data_dir.clone();
        Self {
            memory_dir: data_dir.join("memories"),
            memory_md: data_dir.join("memories").join("MEMORY.md"),
            user_md: data_dir.join("memories").join("USER.md"),
            sessions_dir: data_dir.join("sessions"),
            skills_dir: data_dir.join("skills"),
            skill_state_dir: data_dir.join("skill-state"),
            outbox_path: data_dir.join("outbox.jsonl"),
            status_path: data_dir.join("status.json"),
            telegram_state_path: data_dir.join("telegram-state.json"),
            scheduler_state_path: data_dir.join("scheduler-state.json"),
            schedules_path: data_dir.join("user-schedules.json"),
            workflows_dir: data_dir.join("workflows"),
            imported_dir: data_dir.join("imported"),
            attachments_dir: data_dir.join("attachments"),
            oauth_dir: data_dir.join("oauth"),
            data_dir,
        }
    }

    pub fn ensure(&self) -> Result<(), pico_store::StoreError> {
        ensure_dir_700(&self.data_dir)?;
        Ok(())
    }

    pub fn monitor_state_path(&self, alias: &str) -> PathBuf {
        let safe: String = alias
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.data_dir.join(format!("monitor-{safe}.json"))
    }
}

pub fn store_config(config: &Config) -> StoreConfig {
    let quota_bytes = config.limits.storage_mib.saturating_mul(1024 * 1024).max(1);
    StoreConfig {
        quota_bytes,
        max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES.min(quota_bytes.max(1)),
        ..StoreConfig::default()
    }
}

pub fn default_store_config() -> StoreConfig {
    StoreConfig {
        quota_bytes: DEFAULT_QUOTA_BYTES,
        ..StoreConfig::default()
    }
}

pub fn default_config_path() -> PathBuf {
    if let Some(path) = crate::env_compat::var_os("PICOCHILI_CONFIG") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    PathBuf::from("/etc/picochili/config.toml")
}

pub fn resolve_config_path(explicit: Option<&Path>) -> PathBuf {
    explicit
        .map(Path::to_path_buf)
        .unwrap_or_else(default_config_path)
}

/// Fallback data directory used only by `status` when no config is readable.
pub fn default_data_dir() -> PathBuf {
    if let Some(path) = crate::env_compat::var_os("PICOCHILI_DATA_DIR") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    PathBuf::from("/var/lib/picochili")
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn validate_session_id(id: &str) -> Result<(), (ExitCode, &'static str, String)> {
    if id.is_empty() || id.len() > 128 {
        return Err((
            ExitCode::UsageConfig,
            "usage",
            "session id must be 1..=128 characters".to_string(),
        ));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err((
            ExitCode::UsageConfig,
            "usage",
            "session id contains unsafe characters".to_string(),
        ));
    }
    Ok(())
}

pub fn generate_session_id(prefix: &str) -> String {
    format!("{prefix}-{}-{}", now_unix(), std::process::id())
}

/// Read an optional secret/token file, trimming trailing whitespace.
pub fn read_secret_file(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot read {}: {err}", path.display())),
    }
}

/// Parse a Proxmox token file. Accepted forms: `id=secret`, two lines
/// (`id` then `secret`), or `id:secret`.
pub fn parse_proxmox_token(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((id, secret)) = trimmed.split_once('=') {
        let (id, secret) = (id.trim(), secret.trim());
        if !id.is_empty() && !secret.is_empty() {
            return Some((id.to_string(), secret.to_string()));
        }
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() >= 2 {
        return Some((lines[0].to_string(), lines[1].to_string()));
    }
    if let Some((id, secret)) = trimmed.split_once(':') {
        let (id, secret) = (id.trim(), secret.trim());
        if !id.is_empty() && !secret.is_empty() {
            return Some((id.to_string(), secret.to_string()));
        }
    }
    None
}
