//! `/debug local` report: sanitized, bounded, never uploaded automatically.
//!
//! The report is assembled only from non-secret metadata (version, profile,
//! paths, limits, capability flags and status counters). Secret files are
//! never read. The final text passes through [`Redactor`] so accidental
//! credential-looking substrings (`token=`, `Bearer ...`, URL userinfo) are
//! scrubbed before display. Sharing it off-device is always an explicit user
//! action; there is no upload code path in this crate.

use std::path::Path;

use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::redact::Redactor;

/// Hard cap on the rendered local diagnostics report.
pub const MAX_DIAGNOSTICS_BYTES: usize = 16 * 1024;

/// Notice shown with every local report.
pub const LOCAL_NOTICE: &str =
    "LOCAL DIAGNOSTICS — review before sharing. Never uploaded automatically; no secrets or hidden reasoning included.";

/// Redact a diagnostics blob using the built-in secret patterns.
pub fn redact_diagnostics(text: &str) -> String {
    let redacted = Redactor::new().redact(text);
    if redacted.len() <= MAX_DIAGNOSTICS_BYTES {
        redacted
    } else {
        let mut end = MAX_DIAGNOSTICS_BYTES.saturating_sub(16);
        while end > 0 && !redacted.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}\n[truncated]", &redacted[..end])
    }
}

/// Build the local diagnostics report for `config` at `config_path`.
pub fn local_report(config: &Config, paths: &RuntimePaths, config_path: Option<&Path>) -> String {
    let status = crate::ops::status_snapshot(paths);
    let mut lines = vec![
        LOCAL_NOTICE.to_string(),
        format!("picochili: {}", env!("CARGO_PKG_VERSION")),
        format!("profile: build={}", crate::ops::build_profile()),
        format!("target: {}", crate::ops::target_label()),
        format!(
            "config_path: {}",
            config_path
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "(not provided)".to_string())
        ),
        format!("data_dir: {}", config.data_dir.display()),
        format!("workspace: {}", config.workspace.display()),
        format!(
            "provider: kind={} model={} base_url={}",
            config.provider.kind,
            config.provider.model,
            config.provider.base_url
        ),
        format!(
            "limits: active_turns={} queue_depth={} turn_timeout_secs={} max_calls={} storage_mib={}",
            config.limits.active_turns,
            config.limits.queue_depth,
            config.limits.turn_timeout_secs,
            config.limits.max_calls,
            config.limits.storage_mib
        ),
        format!(
            "daemon: {} active_turn={} queued={}",
            if status.is_some() {
                "status snapshot present"
            } else {
                "no status snapshot"
            },
            status.as_ref().is_some_and(|s| s.active_turn),
            status.as_ref().map(|s| s.queued_turns).unwrap_or(0)
        ),
        format!(
            "counts: sessions={} tasks={}",
            crate::ops::sessions(config, paths).len(),
            crate::ops::tasks(&config.data_dir).len()
        ),
    ];
    for line in crate::ops::capability_lines(config) {
        lines.push(line);
    }
    redact_diagnostics(&lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
    fn redact_diagnostics_scrubs_tokens_bearer_and_url_userinfo() {
        let text = "token=supersecret123\nAuthorization: Bearer abc.def.ghi\nhttps://user:pass@example.org/v1\napi_key='very-secret'\nkeep=ok";
        let out = redact_diagnostics(text);
        for leaked in ["supersecret123", "abc.def.ghi", "user:pass", "very-secret"] {
            assert!(!out.contains(leaked), "leaked {leaked}: {out}");
        }
        assert!(out.contains("keep=ok"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");
    }

    #[test]
    fn local_report_never_reads_or_prints_secret_file_contents() {
        let tmp = std::env::temp_dir().join(format!("picochili-diag-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let key = tmp.join("key");
        fs::write(&key, "AKIASECRETDIAGNOSTICTOKEN\n").unwrap();
        let text = BASE.replace(
            "key_file = \"/nonexistent/key\"",
            &format!("key_file = \"{}\"", key.display()),
        );
        let config = Config::parse_str(&text).unwrap();
        let paths = RuntimePaths::from_config(&config);
        let report = local_report(&config, &paths, Some(Path::new("/tmp/config.toml")));
        assert!(report.contains(LOCAL_NOTICE), "{report}");
        assert!(report.contains("profile: build="), "{report}");
        assert!(report.contains("capability.tui:"), "{report}");
        assert!(!report.contains("AKIASECRETDIAGNOSTICTOKEN"), "{report}");
        assert!(!report.contains("key_file"), "{report}");
        let _ = fs::remove_dir_all(&tmp);
    }
}
