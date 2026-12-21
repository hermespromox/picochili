//! OAuth 2.0 device-code flow helpers and a durable, provider-keyed token store.
//!
//! All network traffic goes through [`HttpClient`] using form-urlencoded POST
//! bodies. Response parsing is factored into pure functions so tests never touch
//! the network.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::channel::encode_component;
use crate::client::{error_for_status, HttpClient, HttpResponse};
use crate::error::HttpError;

/// OAuth device-authorization grant type (RFC 8628).
pub const DEVICE_CODE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Access tokens are treated as expiring 60 seconds before their deadline.
pub const EXPIRY_SKEW_SECS: u64 = 60;

const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

/// OAuth provider configuration for the device-code flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthProvider {
    /// Stable provider key used by [`TokenStore`].
    pub name: String,
    /// OAuth client identifier.
    pub client_id: String,
    /// Device authorization endpoint (RFC 8628 `device_authorization_endpoint`).
    pub device_code_url: String,
    /// Token endpoint for device-code polling and refresh grants.
    pub token_url: String,
    /// Requested scopes, joined with spaces in the form body.
    pub scopes: Vec<String>,
    /// Optional `audience` form parameter.
    pub audience: Option<String>,
}

impl OAuthProvider {
    /// Build a generic provider from the required endpoints and client id.
    pub fn new(
        name: impl Into<String>,
        client_id: impl Into<String>,
        device_code_url: impl Into<String>,
        token_url: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            client_id: client_id.into(),
            device_code_url: device_code_url.into(),
            token_url: token_url.into(),
            scopes: Vec::new(),
            audience: None,
        }
    }

    /// Attach requested scopes.
    pub fn with_scopes<I, S>(mut self, scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// Attach an optional audience parameter.
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }
}

/// Built-in providers whose device-code endpoints and client ids are verified
/// against the Hermes reference constants
/// (`hermes_cli/auth_constants.py` and
/// `auth_xai.py`).
///
/// Skipped providers (no device-code endpoint found in the Hermes reference;
/// endpoints are deliberately not invented):
/// * `qwen` (`qwen-oauth`) — the Hermes plugin and constants provide
///   `token_url = https://chat.qwen.ai/api/v1/oauth2/token` and client id
///   `f0304373b74a44d2b584a3fb70ca9e56`, but no device-code authorization
///   endpoint; Hermes also marks Qwen OAuth discontinued (2026-04-15).
/// * `openai-codex` — only a token URL/client id for a browser flow; no
///   device-code endpoint in the Hermes plugin.
/// * `github-copilot` — referenced only by an external plugin-catalog entry, no
///   endpoints or client id present in this tree.
/// * `openrouter` — PKCE loopback flow with no device-code grant or refresh
///   token.
pub fn presets() -> Vec<OAuthProvider> {
    vec![OAuthProvider::new(
        "xai-oauth",
        "b1a00492-073a-47ea-816f-4c329264a828",
        "https://auth.x.ai/oauth2/device/code",
        "https://auth.x.ai/oauth2/token",
    )
    .with_scopes([
        "openid",
        "profile",
        "email",
        "offline_access",
        "grok-cli:access",
        "api:access",
    ])]
}

/// Device authorization response returned by a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval_secs: u64,
    pub expires_in_secs: u64,
}

/// Tokens returned by the device-code or refresh grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_epoch_secs: Option<u64>,
    pub token_type: String,
}

/// Map an OAuth error code to a contract error class.
///
/// Polling errors (`authorization_pending`, `slow_down`) are transient; terminal
/// authorization failures (`expired_token`, `access_denied`) are protocol
/// errors.
pub fn map_oauth_error(code: &str, description: Option<&str>) -> HttpError {
    let detail = match description {
        Some(description) if !description.is_empty() => format!("{code}: {description}"),
        _ => code.to_owned(),
    };
    match code {
        "authorization_pending" | "slow_down" => HttpError::Transient(detail),
        "expired_token" | "access_denied" => HttpError::Protocol(detail),
        _ => HttpError::Protocol(detail),
    }
}

/// Parse a device-authorization JSON response.
pub fn parse_device_code(body: &[u8]) -> Result<DeviceCode, HttpError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| HttpError::Protocol(format!("malformed device-code JSON: {e}")))?;
    if let Some(error) = oauth_error_from_value(&value) {
        return Err(error);
    }
    let device_code = required_string(&value, "device_code")?;
    let user_code = required_string(&value, "user_code")?;
    let verification_uri = optional_nonempty_string(&value, "verification_uri")
        .or_else(|| optional_nonempty_string(&value, "verification_uri_complete"))
        .ok_or_else(|| missing_field("verification_uri"))?;
    let expires_in_secs = value
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|&secs| secs > 0)
        .ok_or_else(|| missing_field("expires_in"))?;
    let interval_secs = value
        .get("interval")
        .and_then(Value::as_u64)
        .filter(|&secs| secs > 0)
        .unwrap_or(5);
    Ok(DeviceCode {
        device_code,
        user_code,
        verification_uri,
        interval_secs,
        expires_in_secs,
    })
}

/// Parse a token-endpoint JSON response.
///
/// `prior_refresh_token` is retained when the response omits
/// `refresh_token` (or sends it empty/null), which is normal on refresh grants.
pub fn parse_token_response(
    body: &[u8],
    now_epoch_secs: u64,
    prior_refresh_token: Option<&str>,
) -> Result<OAuthTokens, HttpError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| HttpError::Protocol(format!("malformed token JSON: {e}")))?;
    if let Some(error) = oauth_error_from_value(&value) {
        return Err(error);
    }
    let access_token = required_string(&value, "access_token")?;
    let refresh_token = optional_nonempty_string(&value, "refresh_token").or_else(|| {
        prior_refresh_token
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(ToOwned::to_owned)
    });
    let token_type =
        optional_nonempty_string(&value, "token_type").unwrap_or_else(|| "Bearer".to_owned());
    let expires_at_epoch_secs = value
        .get("expires_in")
        .and_then(Value::as_u64)
        .map(|secs| now_epoch_secs.saturating_add(secs));
    Ok(OAuthTokens {
        access_token,
        refresh_token,
        expires_at_epoch_secs,
        token_type,
    })
}

/// Whether `tokens` is expired (or within the 60 s refresh skew) at
/// `now_epoch`. Tokens without a known expiry are treated as not expired.
pub fn is_expired(tokens: &OAuthTokens, now_epoch: u64) -> bool {
    match tokens.expires_at_epoch_secs {
        Some(expires_at) => now_epoch.saturating_add(EXPIRY_SKEW_SECS) >= expires_at,
        None => false,
    }
}

/// POST a device-authorization request and parse the returned code.
pub async fn start_device_flow(
    http: &HttpClient,
    provider: &OAuthProvider,
) -> Result<DeviceCode, HttpError> {
    let body = device_code_form(provider);
    let response = post_form(http, &provider.device_code_url, body).await?;
    if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
        return Err(error);
    }
    parse_device_code(&response.body)
}

/// Poll the token endpoint once for a device authorization.
///
/// `authorization_pending` and `slow_down` surface as
/// [`HttpError::Transient`]; `expired_token` and `access_denied` surface as
/// [`HttpError::Protocol`] so callers can decide whether to retry.
pub async fn poll_token(
    http: &HttpClient,
    provider: &OAuthProvider,
    code: &DeviceCode,
) -> Result<OAuthTokens, HttpError> {
    let body = poll_form(provider, &code.device_code);
    let response = post_form(http, &provider.token_url, body).await?;
    if !(200..300).contains(&response.status) {
        return Err(token_http_error(&response));
    }
    parse_token_response(&response.body, now_epoch_secs(), None)
}

/// Exchange a refresh token for new tokens, keeping the old refresh token when
/// the response omits it.
pub async fn refresh(
    http: &HttpClient,
    provider: &OAuthProvider,
    refresh_token: &str,
) -> Result<OAuthTokens, HttpError> {
    let body = refresh_form(provider, refresh_token);
    let response = post_form(http, &provider.token_url, body).await?;
    if !(200..300).contains(&response.status) {
        return Err(token_http_error(&response));
    }
    parse_token_response(&response.body, now_epoch_secs(), Some(refresh_token))
}

/// Durable, provider-keyed OAuth token store backed by one JSON file.
///
/// Saves write a sibling temporary file with `0600` permissions on Unix and
/// atomically rename it over the store path. Token values are never included
/// in error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    /// Create a store rooted at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Store file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load saved tokens for `provider`; `Ok(None)` when the store or provider
    /// entry is absent.
    pub fn load(&self, provider: &str) -> Result<Option<OAuthTokens>, String> {
        let map = self.read_map()?;
        match map.get(provider) {
            Some(entry) => parse_stored_tokens(entry).map(Some),
            None => Ok(None),
        }
    }

    /// Persist tokens for `provider` atomically.
    pub fn save(&self, provider: &str, tokens: &OAuthTokens) -> Result<(), String> {
        if provider.trim().is_empty() {
            return Err("OAuth provider name must not be empty".to_owned());
        }
        let mut map = self.read_map()?;
        map.insert(provider.to_owned(), tokens_to_json(tokens));
        self.write_map(&map)
    }

    /// Remove tokens for `provider`; removes the file once the store is empty.
    pub fn remove(&self, provider: &str) -> Result<(), String> {
        let mut map = self.read_map()?;
        if map.remove(provider).is_none() {
            return Ok(());
        }
        if map.is_empty() {
            match fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!(
                    "remove token store {}: {error}",
                    self.path.display()
                )),
            }
        } else {
            self.write_map(&map)
        }
    }

    fn read_map(&self) -> Result<Map<String, Value>, String> {
        match fs::read_to_string(&self.path) {
            Ok(text) => {
                let value: Value = serde_json::from_str(&text).map_err(|error| {
                    format!(
                        "token store {} is not valid JSON: {error}",
                        self.path.display()
                    )
                })?;
                match value {
                    Value::Object(map) => Ok(map),
                    _ => Err(format!(
                        "token store {} is not a JSON object",
                        self.path.display()
                    )),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(error) => Err(format!("read token store {}: {error}", self.path.display())),
        }
    }

    fn write_map(&self, map: &Map<String, Value>) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| {
                    format!("create token store directory {}: {error}", parent.display())
                })?;
            }
        }
        let json = serde_json::to_vec_pretty(&Value::Object(map.clone()))
            .map_err(|error| format!("serialize token store: {error}"))?;
        let temp = self.temp_path();
        let result = write_temp_and_rename(&temp, &self.path, &json);
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn temp_path(&self) -> PathBuf {
        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("tokens.json");
        let temp_name = format!(".{file_name}.tmp-{}-{nanos}-{counter}", std::process::id());
        match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
            _ => PathBuf::from(temp_name),
        }
    }
}

fn write_temp_and_rename(temp: &Path, target: &Path, json: &[u8]) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(temp)
        .map_err(|error| format!("create temp token store {}: {error}", temp.display()))?;
    file.write_all(json)
        .map_err(|error| format!("write temp token store {}: {error}", temp.display()))?;
    file.sync_all()
        .map_err(|error| format!("sync temp token store {}: {error}", temp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("set token store permissions: {error}"))?;
    }
    drop(file);
    fs::rename(temp, target)
        .map_err(|error| format!("replace token store {}: {error}", target.display()))
}

fn tokens_to_json(tokens: &OAuthTokens) -> Value {
    let mut object = Map::new();
    object.insert(
        "access_token".to_owned(),
        Value::String(tokens.access_token.clone()),
    );
    if let Some(refresh_token) = &tokens.refresh_token {
        object.insert(
            "refresh_token".to_owned(),
            Value::String(refresh_token.clone()),
        );
    }
    if let Some(expires_at) = tokens.expires_at_epoch_secs {
        object.insert("expires_at_epoch_secs".to_owned(), Value::from(expires_at));
    }
    object.insert(
        "token_type".to_owned(),
        Value::String(tokens.token_type.clone()),
    );
    Value::Object(object)
}

fn parse_stored_tokens(value: &Value) -> Result<OAuthTokens, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "token store entry is not an object".to_owned())?;
    let access_token = object
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "token store entry missing access_token".to_owned())?
        .to_owned();
    let refresh_token = object
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned);
    let expires_at_epoch_secs = object.get("expires_at_epoch_secs").and_then(Value::as_u64);
    let token_type = object
        .get("token_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token_type| !token_type.is_empty())
        .unwrap_or("Bearer")
        .to_owned();
    Ok(OAuthTokens {
        access_token,
        refresh_token,
        expires_at_epoch_secs,
        token_type,
    })
}

fn required_string(value: &Value, field: &str) -> Result<String, HttpError> {
    optional_nonempty_string(value, field).ok_or_else(|| missing_field(field))
}

fn optional_nonempty_string(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn missing_field(field: &str) -> HttpError {
    HttpError::Protocol(format!("OAuth response missing or empty field {field}"))
}

fn oauth_error_from_value(value: &Value) -> Option<HttpError> {
    let code = value
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|code| !code.is_empty())?;
    let description = value
        .get("error_description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|description| !description.is_empty());
    Some(map_oauth_error(code, description))
}

fn device_code_form(provider: &OAuthProvider) -> Vec<u8> {
    let mut fields = vec![("client_id", provider.client_id.as_str())];
    let scope = provider.scopes.join(" ");
    if !scope.is_empty() {
        fields.push(("scope", scope.as_str()));
    }
    if let Some(audience) = provider
        .audience
        .as_deref()
        .map(str::trim)
        .filter(|audience| !audience.is_empty())
    {
        fields.push(("audience", audience));
    }
    form_encode(&fields)
}

fn poll_form(provider: &OAuthProvider, device_code: &str) -> Vec<u8> {
    form_encode(&[
        ("grant_type", DEVICE_CODE_GRANT_TYPE),
        ("client_id", provider.client_id.as_str()),
        ("device_code", device_code),
    ])
}

fn refresh_form(provider: &OAuthProvider, refresh_token: &str) -> Vec<u8> {
    form_encode(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", provider.client_id.as_str()),
    ])
}

fn form_encode(fields: &[(&str, &str)]) -> Vec<u8> {
    fields
        .iter()
        .map(|(key, value)| format!("{}={}", encode_component(key), encode_component(value)))
        .collect::<Vec<_>>()
        .join("&")
        .into_bytes()
}

async fn post_form(http: &HttpClient, url: &str, body: Vec<u8>) -> Result<HttpResponse, HttpError> {
    let headers = vec![
        ("Accept".to_owned(), "application/json".to_owned()),
        ("Content-Type".to_owned(), FORM_CONTENT_TYPE.to_owned()),
    ];
    http.send("POST", url, &headers, Some(body)).await
}

fn token_http_error(response: &HttpResponse) -> HttpError {
    if let Ok(value) = serde_json::from_slice::<Value>(&response.body) {
        if let Some(error) = oauth_error_from_value(&value) {
            return error;
        }
    }
    error_for_status(response.status, &response.headers, &response.body).unwrap_or_else(|| {
        HttpError::Protocol(format!(
            "OAuth token endpoint returned HTTP {}",
            response.status
        ))
    })
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_store_path(name: &str) -> PathBuf {
        let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pico-wire-oauth-{}-{counter}-{name}",
            std::process::id()
        ));
        dir.join("tokens.json")
    }

    #[test]
    fn presets_only_include_verified_device_code_provider() {
        let presets = presets();
        assert_eq!(presets.len(), 1);
        let xai = &presets[0];
        assert_eq!(xai.name, "xai-oauth");
        assert_eq!(xai.client_id, "b1a00492-073a-47ea-816f-4c329264a828");
        assert_eq!(xai.device_code_url, "https://auth.x.ai/oauth2/device/code");
        assert_eq!(xai.token_url, "https://auth.x.ai/oauth2/token");
        assert!(xai.scopes.contains(&"offline_access".to_owned()));
        assert!(presets.iter().all(|provider| provider.name != "qwen"));
    }

    #[test]
    fn parses_device_code_json() {
        let body = br#"{
            "device_code": "dev-123",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://verify.example/device",
            "expires_in": 900,
            "interval": 5
        }"#;
        let code = parse_device_code(body).unwrap();
        assert_eq!(
            code,
            DeviceCode {
                device_code: "dev-123".to_owned(),
                user_code: "ABCD-EFGH".to_owned(),
                verification_uri: "https://verify.example/device".to_owned(),
                interval_secs: 5,
                expires_in_secs: 900,
            }
        );
    }

    #[test]
    fn device_code_defaults_interval_and_rejects_missing_fields() {
        let body = br#"{
            "device_code": "dev-123",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://verify.example/device",
            "expires_in": 900
        }"#;
        assert_eq!(parse_device_code(body).unwrap().interval_secs, 5);

        for missing in ["device_code", "user_code", "verification_uri", "expires_in"] {
            let mut value: Value = serde_json::from_slice(body).unwrap();
            value.as_object_mut().unwrap().remove(missing);
            let encoded = serde_json::to_vec(&value).unwrap();
            let error = parse_device_code(&encoded).unwrap_err();
            assert!(
                matches!(error, HttpError::Protocol(_)),
                "missing {missing} produced {error:?}"
            );
        }
    }

    #[test]
    fn parses_token_json_and_computes_expiry() {
        let body = br#"{
            "access_token": "at-1",
            "refresh_token": "rt-1",
            "expires_in": 3600,
            "token_type": "Bearer"
        }"#;
        let tokens = parse_token_response(body, 1_000, None).unwrap();
        assert_eq!(tokens.access_token, "at-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("rt-1"));
        assert_eq!(tokens.expires_at_epoch_secs, Some(4_600));
        assert_eq!(tokens.token_type, "Bearer");
    }

    #[test]
    fn token_json_defaults_token_type_and_keeps_prior_refresh() {
        let body = br#"{"access_token": "at-2", "expires_in": 60}"#;
        let tokens = parse_token_response(body, 500, Some("old-refresh")).unwrap();
        assert_eq!(tokens.refresh_token.as_deref(), Some("old-refresh"));
        assert_eq!(tokens.token_type, "Bearer");

        let body = br#"{"access_token": "at-3", "refresh_token": "", "token_type": ""}"#;
        let tokens = parse_token_response(body, 500, Some("old-refresh")).unwrap();
        assert_eq!(tokens.refresh_token.as_deref(), Some("old-refresh"));
        assert_eq!(tokens.token_type, "Bearer");
        assert_eq!(tokens.expires_at_epoch_secs, None);

        let body = br#"{"access_token": "at-4", "refresh_token": "new-refresh"}"#;
        let tokens = parse_token_response(body, 500, Some("old-refresh")).unwrap();
        assert_eq!(tokens.refresh_token.as_deref(), Some("new-refresh"));
    }

    #[test]
    fn token_json_rejects_missing_access_token() {
        let error = parse_token_response(br#"{"refresh_token": "rt"}"#, 0, None).unwrap_err();
        assert!(matches!(error, HttpError::Protocol(_)));
        let error = parse_token_response(br#"{"access_token": ""}"#, 0, None).unwrap_err();
        assert!(matches!(error, HttpError::Protocol(_)));
        let error = parse_token_response(b"not json", 0, None).unwrap_err();
        assert!(matches!(error, HttpError::Protocol(_)));
    }

    #[test]
    fn maps_device_flow_error_codes() {
        assert!(matches!(
            map_oauth_error("authorization_pending", Some("waiting")),
            HttpError::Transient(_)
        ));
        assert!(matches!(
            map_oauth_error("slow_down", None),
            HttpError::Transient(_)
        ));
        assert!(matches!(
            map_oauth_error("expired_token", None),
            HttpError::Protocol(_)
        ));
        assert!(matches!(
            map_oauth_error("access_denied", Some("user denied")),
            HttpError::Protocol(_)
        ));
    }

    #[test]
    fn token_response_error_field_maps_to_contract_errors() {
        let pending = br#"{"error": "authorization_pending"}"#;
        assert!(matches!(
            parse_token_response(pending, 0, None),
            Err(HttpError::Transient(_))
        ));
        let slow_down = br#"{"error": "slow_down", "error_description": "back off"}"#;
        assert!(matches!(
            parse_token_response(slow_down, 0, None),
            Err(HttpError::Transient(_))
        ));
        let denied = br#"{"error": "access_denied", "error_description": "no"}"#;
        assert!(matches!(
            parse_token_response(denied, 0, None),
            Err(HttpError::Protocol(_))
        ));
        let expired = br#"{"error": "expired_token"}"#;
        assert!(matches!(
            parse_token_response(expired, 0, None),
            Err(HttpError::Protocol(_))
        ));
        assert!(matches!(
            parse_device_code(denied),
            Err(HttpError::Protocol(_))
        ));
    }

    #[test]
    fn expiry_uses_sixty_second_skew() {
        let tokens = OAuthTokens {
            access_token: "at".to_owned(),
            refresh_token: None,
            expires_at_epoch_secs: Some(1_060),
            token_type: "Bearer".to_owned(),
        };
        assert!(!is_expired(&tokens, 999));
        assert!(is_expired(&tokens, 1_000));
        assert!(is_expired(&tokens, 5_000));
        let unknown = OAuthTokens {
            expires_at_epoch_secs: None,
            ..tokens
        };
        assert!(!is_expired(&unknown, u64::MAX));
    }

    #[test]
    fn form_bodies_are_urlencoded() {
        let provider = OAuthProvider::new(
            "example",
            "client-1",
            "https://example.test/device",
            "https://example.test/token",
        )
        .with_scopes(["openid", "scope:read write"])
        .with_audience("aud /1");
        let start = String::from_utf8(device_code_form(&provider)).unwrap();
        assert_eq!(
            start,
            "client_id=client-1&scope=openid%20scope%3Aread%20write&audience=aud%20%2F1"
        );
        let poll = String::from_utf8(poll_form(&provider, "dev+code")).unwrap();
        assert_eq!(
            poll,
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=client-1&device_code=dev%2Bcode"
        );
        let refresh = String::from_utf8(refresh_form(&provider, "rt/1")).unwrap();
        assert_eq!(
            refresh,
            "grant_type=refresh_token&refresh_token=rt%2F1&client_id=client-1"
        );
    }

    #[test]
    fn token_store_round_trip_multiple_providers() {
        let path = test_store_path("roundtrip");
        let store = TokenStore::new(&path);
        assert_eq!(store.load("xai-oauth").unwrap(), None);

        let first = OAuthTokens {
            access_token: "at-1".to_owned(),
            refresh_token: Some("rt-1".to_owned()),
            expires_at_epoch_secs: Some(4_600),
            token_type: "Bearer".to_owned(),
        };
        let second = OAuthTokens {
            access_token: "at-2".to_owned(),
            refresh_token: None,
            expires_at_epoch_secs: None,
            token_type: "DPoP".to_owned(),
        };
        store.save("xai-oauth", &first).unwrap();
        store.save("other", &second).unwrap();

        assert_eq!(store.load("xai-oauth").unwrap(), Some(first.clone()));
        assert_eq!(store.load("other").unwrap(), Some(second.clone()));
        assert_eq!(store.load("missing").unwrap(), None);

        // File is provider-keyed JSON.
        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["xai-oauth"]["access_token"], "at-1");
        assert_eq!(raw["other"]["token_type"], "DPoP");

        store.remove("xai-oauth").unwrap();
        assert_eq!(store.load("xai-oauth").unwrap(), None);
        assert_eq!(store.load("other").unwrap(), Some(second));
        store.remove("other").unwrap();
        assert!(!path.exists());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn token_store_sets_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let path = test_store_path("perms");
        let store = TokenStore::new(&path);
        let tokens = OAuthTokens {
            access_token: "at".to_owned(),
            refresh_token: None,
            expires_at_epoch_secs: None,
            token_type: "Bearer".to_owned(),
        };
        store.save("provider", &tokens).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Overwriting keeps permissions locked down.
        store.save("provider", &tokens).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn token_store_save_is_atomic_and_leaves_no_temp_files() {
        let path = test_store_path("atomic");
        let store = TokenStore::new(&path);
        let old = OAuthTokens {
            access_token: "old".to_owned(),
            refresh_token: None,
            expires_at_epoch_secs: None,
            token_type: "Bearer".to_owned(),
        };
        let new = OAuthTokens {
            access_token: "new".to_owned(),
            refresh_token: Some("rt".to_owned()),
            expires_at_epoch_secs: Some(10),
            token_type: "Bearer".to_owned(),
        };
        store.save("provider", &old).unwrap();
        store.save("provider", &new).unwrap();
        assert_eq!(store.load("provider").unwrap(), Some(new));

        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["tokens.json".to_owned()]);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn token_store_reports_corruption_without_leaking_tokens() {
        let path = test_store_path("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{ not json").unwrap();
        let store = TokenStore::new(&path);
        let error = store.load("provider").unwrap_err();
        assert!(error.contains("not valid JSON"));
        assert!(store
            .save(
                "provider",
                &OAuthTokens {
                    access_token: "secret-token".to_owned(),
                    refresh_token: None,
                    expires_at_epoch_secs: None,
                    token_type: "Bearer".to_owned(),
                }
            )
            .is_err());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
