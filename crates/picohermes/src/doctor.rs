//! Doctor report helpers for provider-specific lines.
//!
//! The generic `doctor` report lives in `cli.rs`; this module holds the
//! Bedrock-specific line so it can be unit-tested without touching CLI
//! dispatch. Values are never printed: only the credential source label.

use crate::config::{normalize_provider_kind, Config};

/// Return the Bedrock doctor line when `provider.kind` is `bedrock`:
/// `provider: bedrock region=... model=... creds=env|file|missing`.
pub fn bedrock_doctor_line(config: &Config) -> Option<String> {
    if normalize_provider_kind(&config.provider.kind) != "bedrock" {
        return None;
    }
    Some(format!(
        "provider: bedrock region={} model={} creds={}",
        config.provider.effective_region(),
        config.provider.effective_model_id(),
        config.provider.bedrock_credentials_source()
    ))
}

/// Provider-specific doctor lines (currently only Bedrock).
pub fn provider_doctor_lines(config: &Config) -> Vec<String> {
    bedrock_doctor_line(config).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::fs;
    use std::path::PathBuf;

    const BASE_BEDROCK: &str = r#"
schema_version = 1
data_dir = "/var/lib/picohermes"
workspace = "/srv/picohermes/work"

[providers.bedrock]
region = "eu-west-1"
model_id = "amazon.nova-lite-v1:0"

[telegram]
token_file = "/etc/picohermes/secrets/telegram"
owner_id = 123456789
chat_id = 123456789
"#;

    fn temp_creds(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "picohermes-doctor-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::write(&path, "AKIADOCTOR\nsecret-doctor-value\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    #[test]
    fn bedrock_doctor_line_reports_region_model_and_credential_source_without_values() {
        // Ensure the env source is absent for deterministic file/missing checks.
        let saved = [
            std::env::var("AWS_ACCESS_KEY_ID").ok(),
            std::env::var("AWS_SECRET_ACCESS_KEY").ok(),
            std::env::var("AWS_SESSION_TOKEN").ok(),
        ];
        for name in [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
        ] {
            std::env::remove_var(name);
        }

        let config = Config::parse_str(BASE_BEDROCK).unwrap();
        assert_eq!(
            bedrock_doctor_line(&config).as_deref(),
            Some("provider: bedrock region=eu-west-1 model=amazon.nova-lite-v1:0 creds=missing")
        );

        let key_file = temp_creds("key");
        let with_file = BASE_BEDROCK.replace(
            "model_id = \"amazon.nova-lite-v1:0\"",
            &format!(
                "model_id = \"amazon.nova-lite-v1:0\"\nkey_file = \"{}\"",
                key_file.display()
            ),
        );
        let config = Config::parse_str(&with_file).unwrap();
        let line = bedrock_doctor_line(&config).unwrap();
        assert!(line.contains("creds=file"), "{line}");
        assert!(!line.contains("AKIADOCTOR"), "{line}");
        assert!(!line.contains("secret-doctor-value"), "{line}");

        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIAENV");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-env-value");
        let config = Config::parse_str(&with_file).unwrap();
        let line = bedrock_doctor_line(&config).unwrap();
        assert!(line.contains("creds=env"), "{line}");
        assert!(!line.contains("AKIAENV"), "{line}");
        assert!(!line.contains("secret-env-value"), "{line}");

        let _ = fs::remove_file(&key_file);
        for (name, value) in [
            ("AWS_ACCESS_KEY_ID", saved[0].clone()),
            ("AWS_SECRET_ACCESS_KEY", saved[1].clone()),
            ("AWS_SESSION_TOKEN", saved[2].clone()),
        ] {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn bedrock_doctor_line_absent_for_other_providers() {
        let text = r#"
schema_version = 1
data_dir = "/var/lib/picohermes"
workspace = "/srv/picohermes/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.example.invalid/v1"
model = "replace-with-tested-model"
key_file = "/etc/picohermes/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/etc/picohermes/secrets/telegram"
owner_id = 123456789
chat_id = 123456789
"#;
        let config = Config::parse_str(text).unwrap();
        assert_eq!(bedrock_doctor_line(&config), None);
        assert!(provider_doctor_lines(&config).is_empty());
    }
}
