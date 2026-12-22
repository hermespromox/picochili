//! Amazon Bedrock Converse API client: request/response mapping, SigV4-signed
//! non-streaming `Converse` calls, and AWS credential loading.
//!
//! HTTP goes through the bounded rustls client (timeout, request/response
//! caps, optional custom CA file). Credential values are never included in
//! error messages or debug output.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::channel::encode_component;
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpLimits;
use crate::sigv4::{sign_request, AwsCredentials};

/// Default AWS region for Bedrock when the config omits one.
pub const DEFAULT_BEDROCK_REGION: &str = "us-east-1";
/// Default Bedrock model id when the config omits one.
pub const DEFAULT_BEDROCK_MODEL: &str = "amazon.nova-micro-v1:0";
/// Maximum trusted CA bundle size read from `ca_file`.
const MAX_CA_FILE_BYTES: u64 = 1024 * 1024;
/// Maximum credentials key file size.
const MAX_KEY_FILE_BYTES: u64 = 8 * 1024;
/// Request cap (single non-streaming Converse request).
const REQUEST_MAX_BYTES: usize = 1024 * 1024;
/// Response cap (single non-streaming Converse response).
const RESPONSE_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Conversation role for a Converse request message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    /// Wire name used by the Bedrock Converse API.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// Parsed Converse response summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedrockReply {
    pub text: String,
    pub stop_reason: String,
    pub input_tokens: u32,
    pub output_tokens: u32,
}

/// Build a Bedrock Converse API request body.
///
/// Maps [`Role`] values to `user`/`assistant` messages, puts `system` into
/// `system: [{"text": ...}]` when non-empty, and emits `inferenceConfig` with
/// `maxTokens` and (when supplied) `temperature`. `model` is validated but not
/// placed in the body: the Converse API carries the model in the request URL.
pub fn build_converse_body(
    model: &str,
    system: Option<&str>,
    messages: &[(Role, String)],
    max_tokens: u32,
    temperature: Option<f64>,
) -> Result<Value, String> {
    if model.trim().is_empty() {
        return Err("Bedrock model id must not be empty".to_owned());
    }
    if max_tokens == 0 {
        return Err("max_tokens must be greater than zero".to_owned());
    }
    if let Some(temp) = temperature {
        if !temp.is_finite() || !(0.0..=1.0).contains(&temp) {
            return Err("temperature must be a finite number between 0 and 1".to_owned());
        }
    }
    if messages.is_empty() {
        return Err("Bedrock Converse request requires at least one message".to_owned());
    }

    let mut converted = Vec::with_capacity(messages.len());
    for (role, text) in messages {
        if text.is_empty() {
            return Err(format!(
                "Bedrock message text for role {} must not be empty",
                role.as_str()
            ));
        }
        converted.push(json!({
            "role": role.as_str(),
            "content": [{ "text": text }],
        }));
    }

    let mut body = json!({
        "messages": converted,
        "inferenceConfig": {
            "maxTokens": max_tokens,
        },
    });

    if let Some(system) = system {
        if !system.trim().is_empty() {
            body["system"] = json!([{ "text": system }]);
        }
    }
    if let Some(temp) = temperature {
        body["inferenceConfig"]["temperature"] = json!(temp);
    }

    Ok(body)
}

/// Parse a Bedrock Converse API response JSON body.
///
/// Concatenates all `text` content blocks in `output.message.content`, reads
/// `stopReason`, and extracts token counts from `usage` (defaulting to zero
/// when absent).
pub fn parse_converse_response(value: &Value) -> Result<BedrockReply, String> {
    let content = value
        .pointer("/output/message/content")
        .and_then(Value::as_array)
        .ok_or_else(|| "Bedrock response missing output.message.content".to_owned())?;

    let mut text = String::new();
    let mut found_text = false;
    for block in content {
        if let Some(part) = block.get("text").and_then(Value::as_str) {
            found_text = true;
            text.push_str(part);
        }
    }
    if !found_text {
        return Err("Bedrock response missing text content".to_owned());
    }

    let stop_reason = value
        .get("stopReason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .ok_or_else(|| "Bedrock response missing stopReason".to_owned())?
        .to_owned();

    let usage = value.get("usage");
    let input_tokens = parse_usage_tokens(usage, "inputTokens")?;
    let output_tokens = parse_usage_tokens(usage, "outputTokens")?;

    Ok(BedrockReply {
        text,
        stop_reason,
        input_tokens,
        output_tokens,
    })
}

fn parse_usage_tokens(usage: Option<&Value>, field: &str) -> Result<u32, String> {
    let Some(usage) = usage else {
        return Ok(0);
    };
    if usage.is_null() {
        return Ok(0);
    }
    let object = usage
        .as_object()
        .ok_or_else(|| "Bedrock response usage is not an object".to_owned())?;
    let Some(raw) = object.get(field) else {
        return Ok(0);
    };
    if raw.is_null() {
        return Ok(0);
    }
    let count = raw
        .as_u64()
        .ok_or_else(|| format!("Bedrock response usage {field} is not a non-negative integer"))?;
    u32::try_from(count).map_err(|_| format!("Bedrock response usage {field} out of range"))
}

/// Build the Bedrock Converse endpoint URL for `region` and `model_id`.
///
/// The model id is URI-encoded (for example `:` becomes `%3A`).
pub fn converse_endpoint(region: &str, model_id: &str) -> String {
    format!(
        "https://bedrock-runtime.{region}.amazonaws.com/model/{}/converse",
        encode_component(model_id)
    )
}

/// Load AWS credentials from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and
/// optional `AWS_SESSION_TOKEN`.
///
/// Error messages name the missing/invalid variable but never include any
/// credential values.
pub fn credentials_from_env() -> Result<AwsCredentials, String> {
    let access_key = env_required("AWS_ACCESS_KEY_ID")?;
    let secret_key = env_required("AWS_SECRET_ACCESS_KEY")?;
    let session_token = std::env::var("AWS_SESSION_TOKEN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    Ok(AwsCredentials {
        access_key,
        secret_key,
        session_token,
    })
}

fn env_required(name: &str) -> Result<String, String> {
    match std::env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(format!("{name} is set but empty"))
            } else {
                Ok(trimmed.to_owned())
            }
        }
        Err(std::env::VarError::NotPresent) => Err(format!("{name} is not set")),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} is not valid UTF-8")),
    }
}

/// Load AWS credentials from a two-line `key_file`:
/// `access_key_id` on the first line, `secret_access_key` on the second.
///
/// On Unix the file must be a regular non-symlink file with mode `0600`.
/// Errors never include file contents.
pub fn credentials_from_key_file(path: &Path) -> Result<AwsCredentials, String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|_| "cannot read Bedrock credentials key_file".to_owned())?;
    if metadata.file_type().is_symlink() {
        return Err("Bedrock credentials key_file must not be a symlink".to_owned());
    }
    if !metadata.is_file() {
        return Err("Bedrock credentials key_file must be a regular file".to_owned());
    }
    if metadata.len() > MAX_KEY_FILE_BYTES {
        return Err(format!(
            "Bedrock credentials key_file exceeds {MAX_KEY_FILE_BYTES} bytes"
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode != 0o600 {
            return Err(format!(
                "Bedrock credentials key_file must have mode 0600 (found {mode:04o})"
            ));
        }
    }
    let text = std::fs::read_to_string(path)
        .map_err(|_| "cannot read Bedrock credentials key_file".to_owned())?;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() != 2 {
        return Err(
            "Bedrock credentials key_file must contain exactly two lines: access_key_id and secret_access_key"
                .to_owned(),
        );
    }
    if lines[0].is_empty() || lines[1].is_empty() {
        return Err("Bedrock credentials key_file has an empty credential line".to_owned());
    }
    Ok(AwsCredentials {
        access_key: lines[0].to_owned(),
        secret_key: lines[1].to_owned(),
        session_token: None,
    })
}

/// Configuration for [`BedrockClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedrockConfig {
    pub region: String,
    pub model_id: String,
    /// Optional PEM file with extra trust roots.
    pub ca_file: Option<PathBuf>,
    /// Overall request timeout in seconds (default 60).
    pub timeout_secs: u64,
    /// Optional Converse endpoint override. When `None` the endpoint is
    /// derived from `region`/`model_id` via [`converse_endpoint`].
    pub endpoint: Option<String>,
}

impl Default for BedrockConfig {
    fn default() -> Self {
        Self {
            region: DEFAULT_BEDROCK_REGION.to_owned(),
            model_id: DEFAULT_BEDROCK_MODEL.to_owned(),
            ca_file: None,
            timeout_secs: 60,
            endpoint: None,
        }
    }
}

impl BedrockConfig {
    pub fn new(region: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            region: region.into(),
            model_id: model_id.into(),
            ..Self::default()
        }
    }

    pub fn with_ca_file(mut self, ca_file: impl Into<PathBuf>) -> Self {
        self.ca_file = Some(ca_file.into());
        self
    }

    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// Override the Converse endpoint (used by tests and private endpoints).
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }
}

/// Bounded SigV4-signed Amazon Bedrock Converse client (non-streaming).
#[derive(Clone)]
pub struct BedrockClient {
    http: HttpClient,
    config: BedrockConfig,
    credentials: AwsCredentials,
    timeout: Duration,
}

impl std::fmt::Debug for BedrockClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BedrockClient")
            .field("region", &self.config.region)
            .field("model_id", &self.config.model_id)
            .field("credentials", &"<redacted>")
            .finish()
    }
}

impl BedrockClient {
    /// Build a client from `config` and AWS `credentials`.
    pub fn new(config: BedrockConfig, credentials: AwsCredentials) -> Result<Self, String> {
        let region = config.region.trim().to_owned();
        if region.is_empty() {
            return Err("Bedrock region must not be empty".to_owned());
        }
        if config.model_id.trim().is_empty() {
            return Err("Bedrock model_id must not be empty".to_owned());
        }
        if credentials.access_key.trim().is_empty() || credentials.secret_key.is_empty() {
            return Err("Bedrock AWS credentials are incomplete".to_owned());
        }
        if let Some(endpoint) = &config.endpoint {
            if endpoint.trim().is_empty() {
                return Err("Bedrock endpoint must not be empty".to_owned());
            }
        }
        let ca_pem = match &config.ca_file {
            Some(path) => {
                let meta = std::fs::metadata(path)
                    .map_err(|e| format!("cannot read Bedrock ca_file: {e}"))?;
                if meta.len() > MAX_CA_FILE_BYTES {
                    return Err(format!("Bedrock ca_file exceeds {MAX_CA_FILE_BYTES} bytes"));
                }
                Some(std::fs::read(path).map_err(|e| format!("cannot read Bedrock ca_file: {e}"))?)
            }
            None => None,
        };
        let timeout_secs = config.timeout_secs.max(1);
        let timeout = Duration::from_secs(timeout_secs);
        let limits = HttpLimits {
            connect_timeout: Duration::from_secs(5).min(timeout),
            stream_idle: timeout,
            request_max: REQUEST_MAX_BYTES,
            response_max: RESPONSE_MAX_BYTES,
            ..HttpLimits::default()
        };
        let http = HttpClient::new(limits, ca_pem).map_err(|e| e.to_string())?;
        let mut config = config;
        config.region = region;
        config.timeout_secs = timeout_secs;
        Ok(Self {
            http,
            config,
            credentials,
            timeout,
        })
    }

    /// Build a client authenticated from `AWS_ACCESS_KEY_ID`,
    /// `AWS_SECRET_ACCESS_KEY`, and optional `AWS_SESSION_TOKEN`.
    pub fn from_env(config: BedrockConfig) -> Result<Self, String> {
        let credentials = credentials_from_env()?;
        Self::new(config, credentials)
    }

    /// Resolved Converse endpoint URL for this client.
    pub fn endpoint(&self) -> String {
        match &self.config.endpoint {
            Some(endpoint) => endpoint.trim().to_owned(),
            None => converse_endpoint(&self.config.region, &self.config.model_id),
        }
    }

    /// Send one non-streaming Converse request.
    ///
    /// `temperature` is sent only when supplied. Tool definitions are not
    /// supported by this client.
    pub async fn converse(
        &self,
        messages: &[(Role, String)],
        system: Option<&str>,
        max_tokens: u32,
        temperature: Option<f64>,
    ) -> Result<BedrockReply, String> {
        let body = build_converse_body(
            &self.config.model_id,
            system,
            messages,
            max_tokens,
            temperature,
        )?;
        let encoded =
            serde_json::to_vec(&body).map_err(|e| format!("cannot encode Bedrock request: {e}"))?;
        let url = self.endpoint();
        let base_headers = vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ];
        let now = now_epoch_secs()?;
        let signed = sign_request(
            &self.credentials,
            &self.config.region,
            "bedrock",
            "POST",
            &url,
            &base_headers,
            &encoded,
            now,
        )?;
        let mut headers = base_headers;
        headers.extend(signed.header_pairs());
        let response = tokio::time::timeout(
            self.timeout,
            self.http.send("POST", &url, &headers, Some(encoded)),
        )
        .await
        .map_err(|_| "network operation timed out".to_owned())?
        .map_err(|e| e.to_string())?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error.to_string());
        }
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|e| format!("malformed Bedrock JSON response: {e}"))?;
        parse_converse_response(&value)
    }
}

fn now_epoch_secs() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| "system clock is before the Unix epoch".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn builds_converse_body_with_roles_system_and_inference_config() {
        let messages = vec![
            (Role::User, "Hello".to_owned()),
            (Role::Assistant, "Hi there".to_owned()),
            (Role::User, "How are you?".to_owned()),
        ];
        let body = build_converse_body(
            "anthropic.claude-3-5-sonnet-20240620-v1:0",
            Some("You are helpful."),
            &messages,
            512,
            Some(0.2),
        )
        .unwrap();

        assert_eq!(body["system"], json!([{ "text": "You are helpful." }]));
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"][0]["text"], "Hello");
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert_eq!(body["messages"][1]["content"][0]["text"], "Hi there");
        assert_eq!(body["messages"][2]["role"], "user");
        assert_eq!(body["inferenceConfig"]["maxTokens"], 512);
        assert_eq!(body["inferenceConfig"]["temperature"], 0.2);
    }

    #[test]
    fn body_omits_system_and_temperature_when_absent() {
        let body =
            build_converse_body("model-1", None, &[(Role::User, "hi".to_owned())], 256, None)
                .unwrap();
        assert!(body.get("system").is_none());
        assert!(body["inferenceConfig"].get("temperature").is_none());
        assert_eq!(body["inferenceConfig"]["maxTokens"], 256);

        let empty_system = build_converse_body(
            "model-1",
            Some("   "),
            &[(Role::User, "hi".to_owned())],
            256,
            Some(0.0),
        )
        .unwrap();
        assert!(empty_system.get("system").is_none());
        assert_eq!(empty_system["inferenceConfig"]["temperature"], 0.0);
    }

    #[test]
    fn body_rejects_invalid_inputs() {
        let msgs = vec![(Role::User, "hi".to_owned())];
        assert!(build_converse_body("", None, &msgs, 10, None).is_err());
        assert!(build_converse_body("m", None, &[], 10, None).is_err());
        assert!(build_converse_body("m", None, &msgs, 0, None).is_err());
        assert!(build_converse_body("m", None, &msgs, 10, Some(1.5)).is_err());
        assert!(build_converse_body("m", None, &msgs, 10, Some(f64::NAN)).is_err());
        assert!(build_converse_body("m", None, &[(Role::User, String::new())], 10, None).is_err());
    }

    #[test]
    fn parses_converse_response_with_usage() {
        let response = json!({
            "output": {
                "message": {
                    "role": "assistant",
                    "content": [
                        { "text": "Hello " },
                        { "text": "world" }
                    ]
                }
            },
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 12,
                "outputTokens": 5,
                "totalTokens": 17
            }
        });
        let reply = parse_converse_response(&response).unwrap();
        assert_eq!(
            reply,
            BedrockReply {
                text: "Hello world".to_owned(),
                stop_reason: "end_turn".to_owned(),
                input_tokens: 12,
                output_tokens: 5,
            }
        );
    }

    #[test]
    fn parses_converse_response_without_usage_and_rejects_malformed() {
        let response = json!({
            "output": {
                "message": {
                    "role": "assistant",
                    "content": [{ "text": "ok" }]
                }
            },
            "stopReason": "max_tokens"
        });
        let reply = parse_converse_response(&response).unwrap();
        assert_eq!(reply.input_tokens, 0);
        assert_eq!(reply.output_tokens, 0);
        assert_eq!(reply.stop_reason, "max_tokens");

        assert!(parse_converse_response(&json!({})).is_err());
        assert!(parse_converse_response(&json!({
            "output": { "message": { "content": [] } },
            "stopReason": "end_turn"
        }))
        .is_err());
        assert!(parse_converse_response(&json!({
            "output": { "message": { "content": [{ "toolUse": {} }] } },
            "stopReason": "tool_use"
        }))
        .is_err());
        assert!(parse_converse_response(&json!({
            "output": { "message": { "content": [{ "text": "hi" }] } }
        }))
        .is_err());
        assert!(parse_converse_response(&json!({
            "output": { "message": { "content": [{ "text": "hi" }] } },
            "stopReason": "end_turn",
            "usage": { "inputTokens": "many" }
        }))
        .is_err());
    }

    #[test]
    fn converse_endpoint_encodes_model_id() {
        assert_eq!(
            converse_endpoint("us-east-1", "anthropic.claude-3-5-sonnet-20240620-v1:0"),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/anthropic.claude-3-5-sonnet-20240620-v1%3A0/converse"
        );
        assert_eq!(
            converse_endpoint("eu-west-1", "meta.llama 3/70b"),
            "https://bedrock-runtime.eu-west-1.amazonaws.com/model/meta.llama%203%2F70b/converse"
        );
    }

    #[test]
    fn credentials_from_env_reads_values_and_reports_missing_without_leaking() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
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

        let error = credentials_from_env().unwrap_err();
        assert!(error.contains("AWS_ACCESS_KEY_ID"), "{error}");

        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIATESTKEY");
        let error = credentials_from_env().unwrap_err();
        assert!(error.contains("AWS_SECRET_ACCESS_KEY"), "{error}");
        assert!(!error.contains("AKIATESTKEY"));

        std::env::set_var("AWS_SECRET_ACCESS_KEY", "top-secret-key");
        let creds = credentials_from_env().unwrap();
        assert_eq!(creds.access_key, "AKIATESTKEY");
        assert_eq!(creds.secret_key, "top-secret-key");
        assert_eq!(creds.session_token, None);

        std::env::set_var("AWS_SESSION_TOKEN", "session-abc");
        let creds = credentials_from_env().unwrap();
        assert_eq!(creds.session_token.as_deref(), Some("session-abc"));

        std::env::set_var("AWS_SESSION_TOKEN", "  ");
        let creds = credentials_from_env().unwrap();
        assert_eq!(creds.session_token, None);

        // Restore original environment.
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
}
