//! OAuth device-code login/status/logout and provider token resolution.
//!
//! Tokens live in `TokenStore` at `data_dir/oauth/tokens.json` (0600). Token
//! values are never printed, logged or included in error messages.

use std::time::{Duration, Instant};

use pico_wire::oauth::{self, DeviceCode, OAuthProvider, OAuthTokens, TokenStore};
use pico_wire::{HttpClient, HttpError, HttpLimits};

use crate::config::Config;
use crate::paths::now_unix;

/// Maximum number of poll attempts used by tests/diagnostics.
pub const MAX_POLL_ATTEMPTS: u32 = 600;

/// Look up a built-in OAuth provider preset by name.
pub fn find_preset(name: &str) -> Option<OAuthProvider> {
    let key = name.trim().to_ascii_lowercase();
    oauth::presets()
        .into_iter()
        .find(|provider| provider.name.eq_ignore_ascii_case(&key))
}

/// Token store rooted under `data_dir/oauth/`.
pub fn token_store(config: &Config) -> TokenStore {
    TokenStore::new(config.oauth_token_store_path())
}

/// Minimal configuration used by `auth` when no config file exists; only the
/// `data_dir` (token store location) matters for auth commands.
pub fn default_config() -> Result<Config, String> {
    let data_dir = crate::paths::default_data_dir();
    let text = format!(
        r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "unused"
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
        data_dir.display(),
        data_dir.join("workspace").display(),
        data_dir.join("provider-key").display(),
        data_dir.join("telegram-token").display()
    );
    Config::parse_str(&text).map_err(|e| e.to_string())
}

/// Whether a stored token exists for `provider` (never exposes the token).
pub fn token_present(config: &Config, provider: &str) -> bool {
    matches!(token_store(config).load(provider), Ok(Some(_)))
}

/// Format the user-facing device authorization instructions.
pub fn format_login_prompt(code: &DeviceCode) -> Vec<String> {
    vec![
        format!("verification_uri: {}", code.verification_uri),
        format!("user_code: {}", code.user_code),
        format!(
            "waiting for authorization (expires in {}s, polling every {}s)",
            code.expires_in_secs, code.interval_secs
        ),
    ]
}

fn prompt_line(code: &DeviceCode) -> String {
    format!(
        "To authorize, open {} and enter code {}",
        code.verification_uri, code.user_code
    )
}

async fn run_device_login(provider: &OAuthProvider) -> Result<OAuthTokens, String> {
    let http = HttpClient::new(HttpLimits::default(), None)
        .map_err(|e| format!("cannot create HTTP client: {e}"))?;
    let code = oauth::start_device_flow(&http, provider)
        .await
        .map_err(|e| format!("device authorization failed: {e}"))?;
    println!("{}", prompt_line(&code));
    println!("verification_uri: {}", code.verification_uri);
    println!("user_code: {}", code.user_code);

    let deadline = Instant::now() + Duration::from_secs(code.expires_in_secs.max(1));
    let mut interval = code.interval_secs.max(1);
    let mut attempts = 0u32;
    loop {
        if Instant::now() >= deadline || attempts >= MAX_POLL_ATTEMPTS {
            return Err("device authorization timed out before it was approved".to_string());
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
        attempts += 1;
        match oauth::poll_token(&http, provider, &code).await {
            Ok(tokens) => return Ok(tokens),
            Err(HttpError::Transient(message)) => {
                if message.contains("slow_down") {
                    interval = interval.saturating_add(5).min(60);
                }
                continue;
            }
            Err(error) => return Err(format!("authorization failed: {error}")),
        }
    }
}

/// `picohermes auth login <provider>`.
pub fn login(config: &Config, provider_name: &str) -> Result<Vec<String>, String> {
    let provider = find_preset(provider_name)
        .ok_or_else(|| format!("unknown OAuth provider `{provider_name}`"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot create runtime: {e}"))?;
    let tokens = runtime.block_on(run_device_login(&provider))?;
    token_store(config)
        .save(&provider.name, &tokens)
        .map_err(|e| format!("cannot save OAuth token: {e}"))?;
    let expiry = tokens
        .expires_at_epoch_secs
        .map(|t| t.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    Ok(vec![format!(
        "oauth {}: authorized (token saved, expires_at={expiry})",
        provider.name
    )])
}

/// `picohermes auth status`.
pub fn status(config: &Config) -> Result<Vec<String>, String> {
    let store = token_store(config);
    let now = now_unix();
    let mut lines = Vec::new();
    for provider in oauth::presets() {
        match store.load(&provider.name) {
            Ok(Some(tokens)) => {
                let expired = oauth::is_expired(&tokens, now);
                lines.push(format!(
                    "oauth {}: present (expired={})",
                    provider.name, expired
                ));
            }
            Ok(None) => lines.push(format!("oauth {}: absent", provider.name)),
            Err(error) => lines.push(format!("oauth {}: error ({error})", provider.name)),
        }
    }
    if lines.is_empty() {
        lines.push("oauth: no providers".to_string());
    }
    Ok(lines)
}

/// `picohermes auth logout <provider>`.
pub fn logout(config: &Config, provider_name: &str) -> Result<Vec<String>, String> {
    let provider = find_preset(provider_name)
        .ok_or_else(|| format!("unknown OAuth provider `{provider_name}`"))?;
    token_store(config)
        .remove(&provider.name)
        .map_err(|e| format!("cannot remove OAuth token: {e}"))?;
    Ok(vec![format!("oauth {}: logged out", provider.name)])
}

/// Resolve a usable bearer key for `provider` and provider config, refreshing
/// an expired stored OAuth token when possible.
pub async fn resolve_provider_key(
    config: &Config,
    provider: &crate::config::ProviderConfig,
    http: &HttpClient,
) -> Result<Option<String>, String> {
    if crate::config::normalize_provider_kind(&provider.kind) != "xai-oauth" {
        match std::fs::read_to_string(&provider.key_file) {
            Ok(text) => {
                let key = text.trim().to_string();
                if key.is_empty() {
                    Err("provider key file is empty".to_string())
                } else {
                    Ok(Some(key))
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("cannot read provider key file: {err}")),
        }
    } else {
        let store = token_store(config);
        let tokens = store
            .load("xai-oauth")
            .map_err(|e| format!("cannot load OAuth token: {e}"))?
            .ok_or_else(|| {
                "not logged in: run `picohermes auth login xai-oauth` first".to_string()
            })?;
        let now = now_unix();
        if !oauth::is_expired(&tokens, now) {
            return Ok(Some(tokens.access_token));
        }
        let Some(refresh_token) = tokens.refresh_token.as_deref() else {
            return Err("stored OAuth token is expired and has no refresh token".to_string());
        };
        let preset = find_preset("xai-oauth")
            .ok_or_else(|| "xai-oauth preset is unavailable".to_string())?;
        let refreshed = oauth::refresh(http, &preset, refresh_token)
            .await
            .map_err(|e| format!("OAuth token refresh failed: {e}"))?;
        store
            .save("xai-oauth", &refreshed)
            .map_err(|e| format!("cannot save refreshed OAuth token: {e}"))?;
        Ok(Some(refreshed.access_token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn config_with_data_dir(data_dir: &std::path::Path) -> Config {
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "xai-oauth"
base_url = "preset"
model = "grok-test"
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
            data_dir.display(),
            data_dir.join("work").display(),
            data_dir.join("unused-key").display(),
            data_dir.join("unused-token").display()
        );
        Config::parse_str(&text).unwrap()
    }

    #[test]
    fn preset_lookup_is_case_insensitive_and_rejects_unknown() {
        assert_eq!(find_preset("xai-oauth").unwrap().name, "xai-oauth");
        assert_eq!(find_preset(" XAI-OAUTH ").unwrap().name, "xai-oauth");
        assert!(find_preset("nope").is_none());
    }

    #[test]
    fn login_prompt_includes_uri_and_user_code_but_no_device_code() {
        let code = DeviceCode {
            device_code: "secret-device-code".to_string(),
            user_code: "ABCD-EFGH".to_string(),
            verification_uri: "https://verify.example/device".to_string(),
            interval_secs: 5,
            expires_in_secs: 900,
        };
        let text = format_login_prompt(&code).join("\n");
        assert!(text.contains("https://verify.example/device"));
        assert!(text.contains("ABCD-EFGH"));
        assert!(!text.contains("secret-device-code"));
    }

    #[test]
    fn token_store_lives_under_data_dir_oauth_and_status_hides_secret() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_data_dir(dir.path());
        assert_eq!(
            config.oauth_token_store_path(),
            dir.path().join("oauth").join("tokens.json")
        );
        assert!(!token_present(&config, "xai-oauth"));
        let absent = status(&config).unwrap().join("\n");
        assert!(absent.contains("oauth xai-oauth: absent"), "{absent}");

        token_store(&config)
            .save(
                "xai-oauth",
                &OAuthTokens {
                    access_token: "super-secret-access".to_string(),
                    refresh_token: Some("super-secret-refresh".to_string()),
                    expires_at_epoch_secs: Some(now_unix() + 3600),
                    token_type: "Bearer".to_string(),
                },
            )
            .unwrap();
        assert!(token_present(&config, "xai-oauth"));
        let present = status(&config).unwrap().join("\n");
        assert!(
            present.contains("oauth xai-oauth: present (expired=false)"),
            "{present}"
        );
        assert!(!present.contains("super-secret"));

        let lines = logout(&config, "xai-oauth").unwrap();
        assert!(lines.join("\n").contains("logged out"));
        assert!(!token_present(&config, "xai-oauth"));
        assert!(logout(&config, "nope").is_err());
    }

    #[test]
    fn xai_oauth_provider_resolves_preset_base_url_and_uses_token_store() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_data_dir(dir.path());
        assert_eq!(
            config.provider.effective_base_url().unwrap(),
            "https://api.x.ai/v1"
        );
        // Without a stored token model turns are disabled even though key_file is absent.
        assert!(!config.model_turns_enabled());
        token_store(&config)
            .save(
                "xai-oauth",
                &OAuthTokens {
                    access_token: "token".to_string(),
                    refresh_token: None,
                    expires_at_epoch_secs: None,
                    token_type: "Bearer".to_string(),
                },
            )
            .unwrap();
        assert!(config.model_turns_enabled());
    }
}
