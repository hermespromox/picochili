//! Build/runtime capability profiles.
//!
//! Three documented presets share one pure-Rust binary layout:
//! `minimal` (core CLI/daemon/doctor), `standard` (adds TUI + native SSH) and
//! `workstation` (all currently splittable capabilities). Features that are
//! still compiled into the umbrella crate (MCP, extensions, channels, browser,
//! voice, A2A) are reported honestly as `compiled` and cannot yet be removed
//! with a Cargo flag.

use crate::config::Config;

/// Build profile selected at compile time (delegates to [`crate::ops`]).
pub fn build_profile() -> &'static str {
    crate::ops::build_profile()
}

/// Target triple-ish label reported by doctor/diagnostics.
pub fn target_label() -> String {
    crate::ops::target_label()
}

/// Runtime capabilities after applying configuration to compiled features.
pub fn runtime_capabilities(config: &Config) -> Vec<(&'static str, bool, String)> {
    crate::ops::runtime_capabilities(config)
}

/// Doctor capability lines (no secrets).
pub fn doctor_lines(config: &Config) -> Vec<String> {
    let mut lines = vec![
        format!(
            "profile: build={} runtime={}",
            build_profile(),
            config.profile.preset.as_str()
        ),
        format!(
            "target: {} (compiled; execution not proven by cross-compilation)",
            target_label()
        ),
    ];
    lines.extend(crate::ops::capability_lines(config));
    lines.push(
        "limitations: MCP/extensions/channels/browser/voice/A2A are compiled in this umbrella build; only TUI and SSH can be removed via Cargo features. Physical board execution is not certified by this report."
            .to_string(),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProfilePreset;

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
    fn build_profile_is_one_of_documented_names() {
        assert!(matches!(
            build_profile(),
            "minimal" | "standard" | "workstation"
        ));
        assert!(!target_label().is_empty());
    }

    #[test]
    fn runtime_profile_defaults_to_standard_and_parses_all_presets() {
        let default = Config::parse_str(BASE).unwrap();
        assert_eq!(default.profile.preset, ProfilePreset::Standard);

        for (text, expected) in [
            ("minimal", ProfilePreset::Minimal),
            ("standard", ProfilePreset::Standard),
            ("workstation", ProfilePreset::Workstation),
        ] {
            let with = format!("{BASE}\n[profile]\npreset = \"{text}\"\n");
            let config = Config::parse_str(&with).unwrap();
            assert_eq!(config.profile.preset, expected);
            assert_eq!(config.profile.preset.as_str(), text);
            assert_eq!(ProfilePreset::parse(text), Some(expected));
        }
        assert_eq!(ProfilePreset::parse("unknown"), None);
        let bad = format!("{BASE}\n[profile]\npreset = \"huge\"\n");
        assert!(Config::parse_str(&bad).is_err());
    }

    #[test]
    fn doctor_lines_report_capabilities_and_limitations_without_secrets() {
        let config = Config::parse_str(BASE).unwrap();
        let joined = doctor_lines(&config).join("\n");
        assert!(joined.contains("profile: build="), "{joined}");
        assert!(joined.contains("runtime=standard"), "{joined}");
        assert!(joined.contains("capability.tui:"), "{joined}");
        assert!(joined.contains("capability.webui: disabled"), "{joined}");
        assert!(joined.contains("limitations:"), "{joined}");
        assert!(!joined.contains("/nonexistent/key"), "{joined}");
    }
}
