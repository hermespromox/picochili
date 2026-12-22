//! Amazon Bedrock Converse API request/response mapping and AWS credential
//! loading.
//!
//! Pure JSON mapping plus environment lookup; no network access. Credential
//! values are never included in error messages or debug output.

use serde_json::{json, Value};

use crate::channel::encode_component;
use crate::sigv4::AwsCredentials;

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
