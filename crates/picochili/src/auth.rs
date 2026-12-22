//! OAuth device-code login/status/logout and provider token resolution.
//!
//! Tokens live in `TokenStore` at `data_dir/oauth/tokens.json` (0600). Token
//! values are never printed, logged or included in error messages.

use std::time::{Duration, Instant};

use pico_wire::oauth::{
    self, AuthCode, AuthCodeFlow, DeviceCode, OAuthProvider, OAuthTokens, TokenStore,
};
use pico_wire::{HttpClient, HttpError, HttpLimits};

use crate::config::{is_codex_provider, Config, CODEX_TOKEN_KEY};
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

/// Look up a built-in authorization-code + PKCE preset by name.
pub fn find_auth_code_preset(name: &str) -> Option<AuthCodeFlow> {
    let key = name.trim().to_ascii_lowercase();
    oauth::auth_code_presets()
        .into_iter()
        .find(|flow| flow.name.eq_ignore_ascii_case(&key))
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

/// `picochili auth login <provider>`.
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

/// Derive a loopback bind address from the flow's redirect URI.
pub fn callback_bind_addr(flow: &AuthCodeFlow) -> String {
    let rest = flow
        .redirect_uri
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(&flow.redirect_uri);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => (host, port),
        _ => (authority, "1455"),
    };
    match host {
        "localhost" | "127.0.0.1" | "" => format!("127.0.0.1:{port}"),
        "[::1]" | "::1" => format!("[::1]:{port}"),
        other => format!("{other}:{port}"),
    }
}

/// Extract the query string from a pasted callback URL/query.
pub fn manual_callback_query(input: &str) -> &str {
    let trimmed = input.trim();
    let after_query = trimmed
        .split_once('?')
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    after_query.split('#').next().unwrap_or(after_query)
}

/// Authorization-code + PKCE login with injectable I/O and HTTP client.
///
/// The URL (including PKCE challenge/state) is emitted, then either the
/// loopback listener waits for the redirect or `--manual` reads a pasted
/// callback URL/query. The authorization code is exchanged, the token is saved
/// in the 0600 `TokenStore`, and only the expiry is printed (never tokens).
#[allow(clippy::too_many_arguments)]
pub async fn login_codex_with_flow(
    config: &Config,
    flow: &AuthCodeFlow,
    http: &HttpClient,
    manual: bool,
    bind_addr: &str,
    timeout_secs: u64,
    out: &mut dyn FnMut(&str),
    input: &mut dyn FnMut(&str) -> Result<String, String>,
) -> Result<Vec<String>, String> {
    let (verifier, challenge, state) = oauth::pkce_pair(64);
    let url = oauth::build_authorize_url(flow, &state, &challenge);
    out(&format!("Open this URL to authorize {}:", flow.name));
    out(&url);
    let auth_code: AuthCode = if manual {
        let pasted = input("Paste the callback URL or query string: ")?;
        oauth::parse_callback_query(manual_callback_query(&pasted))?
    } else {
        out(&format!(
            "Waiting for the OAuth callback on {bind_addr} (timeout {timeout_secs}s)..."
        ));
        oauth::wait_for_callback(bind_addr, timeout_secs)?
    };
    if auth_code.state != state {
        return Err("OAuth state mismatch; authorization aborted".to_string());
    }
    let tokens = oauth::exchange_code(http, flow, &auth_code.code, &verifier)
        .await
        .map_err(|e| format!("authorization code exchange failed: {e}"))?;
    token_store(config)
        .save(&flow.name, &tokens)
        .map_err(|e| format!("cannot save OAuth token: {e}"))?;
    let expiry = tokens
        .expires_at_epoch_secs
        .map(|t| t.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    Ok(vec![format!(
        "oauth {}: authorized (token saved, expires_at={expiry})",
        flow.name
    )])
}

/// `picochili auth login openai-codex` via PKCE (`--manual` pastes instead of
/// listening on the loopback redirect port).
pub fn login_codex(config: &Config, manual: bool) -> Result<Vec<String>, String> {
    let flow = find_auth_code_preset("openai-codex")
        .ok_or_else(|| "openai-codex OAuth preset is unavailable".to_string())?;
    let http = HttpClient::new(HttpLimits::default(), None)
        .map_err(|e| format!("cannot create HTTP client: {e}"))?;
    let bind_addr = callback_bind_addr(&flow);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot create runtime: {e}"))?;
    let mut out = |line: &str| println!("{line}");
    let mut input = |prompt: &str| -> Result<String, String> {
        use std::io::{BufRead, Write};
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let read = std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| format!("stdin: {e}"))?;
        if read == 0 {
            return Err("aborted: end of input".to_string());
        }
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    };
    runtime.block_on(login_codex_with_flow(
        config, &flow, &http, manual, &bind_addr, 300, &mut out, &mut input,
    ))
}

/// `picochili auth status`.
pub fn status(config: &Config) -> Result<Vec<String>, String> {
    let store = token_store(config);
    let now = now_unix();
    let mut lines = Vec::new();
    let names = oauth::presets()
        .into_iter()
        .map(|provider| provider.name)
        .chain(oauth::auth_code_presets().into_iter().map(|flow| flow.name));
    for name in names {
        match store.load(&name) {
            Ok(Some(tokens)) => {
                let expired = oauth::is_expired(&tokens, now);
                lines.push(format!("oauth {name}: present (expired={expired})"));
            }
            Ok(None) => lines.push(format!("oauth {name}: absent")),
            Err(error) => lines.push(format!("oauth {name}: error ({error})")),
        }
    }
    if lines.is_empty() {
        lines.push("oauth: no providers".to_string());
    }
    Ok(lines)
}

/// `picochili auth logout <provider>`.
pub fn logout(config: &Config, provider_name: &str) -> Result<Vec<String>, String> {
    let name = if let Some(provider) = find_preset(provider_name) {
        provider.name
    } else if let Some(flow) = find_auth_code_preset(provider_name) {
        flow.name
    } else {
        return Err(format!("unknown OAuth provider `{provider_name}`"));
    };
    token_store(config)
        .remove(&name)
        .map_err(|e| format!("cannot remove OAuth token: {e}"))?;
    Ok(vec![format!("oauth {name}: logged out")])
}

/// Resolve a usable bearer key for `provider` and provider config, refreshing
/// an expired stored OAuth token when possible.
pub async fn resolve_provider_key(
    config: &Config,
    provider: &crate::config::ProviderConfig,
    http: &HttpClient,
) -> Result<Option<String>, String> {
    let kind = crate::config::normalize_provider_kind(&provider.kind);
    if is_codex_provider(provider) {
        let store = token_store(config);
        let tokens = store
            .load(CODEX_TOKEN_KEY)
            .map_err(|e| format!("cannot load OAuth token: {e}"))?
            .ok_or_else(|| {
                "not logged in: run `picochili auth login openai-codex` first".to_string()
            })?;
        let now = now_unix();
        if !oauth::is_expired(&tokens, now) {
            return Ok(Some(tokens.access_token));
        }
        let Some(refresh_token) = tokens.refresh_token.as_deref() else {
            return Err("stored OAuth token is expired and has no refresh token".to_string());
        };
        let flow = find_auth_code_preset(CODEX_TOKEN_KEY)
            .ok_or_else(|| "openai-codex OAuth preset is unavailable".to_string())?;
        let refreshed = oauth::refresh_with(http, &flow, refresh_token)
            .await
            .map_err(|e| format!("OAuth token refresh failed: {e}"))?;
        store
            .save(CODEX_TOKEN_KEY, &refreshed)
            .map_err(|e| format!("cannot save refreshed OAuth token: {e}"))?;
        return Ok(Some(refreshed.access_token));
    }
    if kind != "xai-oauth" {
        if let Some(key_env) = provider.key_env.as_deref().map(str::trim) {
            if !key_env.is_empty() {
                let value = crate::env_compat::var(key_env).ok_or_else(|| {
                    format!("provider key environment variable `{key_env}` is missing")
                })?;
                let key = value.trim().to_string();
                if key.is_empty() {
                    return Err(format!(
                        "provider key environment variable `{key_env}` is empty"
                    ));
                }
                return Ok(Some(key));
            }
        }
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
                "not logged in: run `picochili auth login xai-oauth` first".to_string()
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

    #[test]
    fn codex_provider_uses_stored_token_status_and_resolver() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-codex"
base_url = "preset"
model = "gpt-5.1-codex"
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
            dir.path().display(),
            dir.path().join("work").display(),
            dir.path().join("unused-key").display(),
            dir.path().join("unused-token").display()
        );
        let config = Config::parse_str(&text).unwrap();
        assert_eq!(
            config.provider.effective_base_url().unwrap(),
            crate::config::DEFAULT_CODEX_BASE_URL
        );
        assert!(!config.model_turns_enabled());
        assert!(status(&config)
            .unwrap()
            .join("\n")
            .contains("oauth openai-codex: absent"));

        token_store(&config)
            .save(
                "openai-codex",
                &OAuthTokens {
                    access_token: "codex-access".to_string(),
                    refresh_token: Some("codex-refresh".to_string()),
                    expires_at_epoch_secs: Some(now_unix() + 3600),
                    token_type: "Bearer".to_string(),
                },
            )
            .unwrap();
        assert!(config.model_turns_enabled());
        let status_text = status(&config).unwrap().join("\n");
        assert!(
            status_text.contains("oauth openai-codex: present (expired=false)"),
            "{status_text}"
        );
        assert!(!status_text.contains("codex-access"));
        let http = HttpClient::new(HttpLimits::default(), None).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let key = runtime
            .block_on(resolve_provider_key(&config, &config.provider, &http))
            .unwrap();
        assert_eq!(key.as_deref(), Some("codex-access"));
    }
}
