mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use common::{block_on, MockResponse, TestServer};
use pico_agent::turn::ModelClient;
use pico_agent::{Completion, StreamEvent, Usage};
use pico_wire::bedrock::{BedrockClient, BedrockConfig};
use pico_wire::sigv4::AwsCredentials;
use picohermes::adapters::{bedrock_credentials_from_provider, BedrockModelClient};
use picohermes::config::{Config, ProviderConfig};
use serde_json::{json, Value};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn temp_file(name: &str, bytes: &[u8], mode: u32) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "picohermes-bedrock-adapter-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::write(&path, bytes).expect("write temp file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod");
    }
    #[cfg(not(unix))]
    let _ = mode;
    path
}

fn creds() -> AwsCredentials {
    AwsCredentials {
        access_key: "AKIATESTBEDROCK".to_owned(),
        secret_key: "bedrock-secret-value".to_owned(),
        session_token: None,
    }
}

fn messages() -> Vec<Value> {
    vec![
        json!({"role": "system", "content": "Be concise."}),
        json!({"role": "user", "content": [{"type": "text", "text": "Hello"}]}),
        json!({"role": "assistant", "content": "Hi"}),
        json!({"role": "user", "content": "Now answer"}),
    ]
}

fn tools() -> Vec<Value> {
    vec![json!({
        "type": "function",
        "function": {
            "name": "demo",
            "description": "demo tool",
            "parameters": {"type": "object"}
        }
    })]
}

#[test]
fn bedrock_model_client_sends_signed_converse_and_emits_one_assistant_message() {
    block_on(async {
        let server = TestServer::start(|req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/model/amazon.nova-micro-v1%3A0/converse");
            let auth = req.header("authorization").expect("authorization");
            assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIATESTBEDROCK/"), "{auth}");
            assert!(auth.contains("/us-east-1/bedrock/aws4_request"), "{auth}");
            assert!(req.header("x-amz-date").is_some());
            assert!(req.header("x-amz-content-sha256").is_some());
            let body: Value = serde_json::from_slice(&req.body).expect("request JSON");
            assert!(body.get("toolConfig").is_none());
            assert!(body.get("tools").is_none());
            assert_eq!(body["system"][0]["text"], "Be concise.");
            assert_eq!(body["messages"].as_array().unwrap().len(), 3);
            assert_eq!(body["messages"][0]["role"], "user");
            assert_eq!(body["messages"][0]["content"][0]["text"], "Hello");
            assert_eq!(body["messages"][1]["role"], "assistant");
            assert_eq!(body["messages"][1]["content"][0]["text"], "Hi");
            assert_eq!(body["messages"][2]["role"], "user");
            assert_eq!(body["inferenceConfig"]["maxTokens"], 64);
            MockResponse::json(
                200,
                br#"{"output":{"message":{"role":"assistant","content":[{"text":"Bedrock reply"}]}},"stopReason":"end_turn","usage":{"inputTokens":11,"outputTokens":3}}"#.to_vec(),
            )
        })
        .await;

        let ca = temp_file("ca", server.pem().as_bytes(), 0o600);
        let config = BedrockConfig::new("us-east-1", "amazon.nova-micro-v1:0")
            .with_ca_file(&ca)
            .with_endpoint(server.url("/model/amazon.nova-micro-v1%3A0/converse"));
        let client = BedrockClient::new(config, creds()).expect("client");
        let model = BedrockModelClient::new(client, "amazon.nova-micro-v1:0".to_owned(), Some(64));
        assert_eq!(model.model(), "amazon.nova-micro-v1:0");
        let mut events = Vec::new();
        let msgs = messages();
        let tls = tools();
        model
            .stream_chat(&msgs, &tls, &mut |event| events.push(event))
            .await
            .expect("stream_chat");
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Bedrock reply".to_owned()),
                StreamEvent::Usage(Usage {
                    input_tokens: 11,
                    output_tokens: 3,
                }),
                StreamEvent::Completion(Completion {
                    finish_reason: Some("end_turn".to_owned()),
                }),
            ]
        );
        assert_eq!(server.requests().len(), 1);
        let _ = fs::remove_file(ca);
    });
}

#[test]
fn bedrock_model_client_maps_400_and_500_errors() {
    block_on(async {
        let messages = messages();
        let tls = tools();

        let server =
            TestServer::start(|_| MockResponse::json(400, br#"{"message":"bad input"}"#.to_vec()))
                .await;
        let ca = temp_file("ca400", server.pem().as_bytes(), 0o600);
        let config = BedrockConfig::new("us-east-1", "amazon.nova-micro-v1:0")
            .with_ca_file(&ca)
            .with_endpoint(server.url("/converse"));
        let client = BedrockClient::new(config, creds()).expect("client");
        let model = BedrockModelClient::new(client, "m".to_owned(), Some(16));
        let mut events = Vec::new();
        let error = model
            .stream_chat(&messages, &tls, &mut |e| events.push(e))
            .await
            .expect_err("400 must fail");
        assert_eq!(error.kind_str(), "protocol", "{error}");
        assert!(error.message().contains("HTTP 400"), "{error}");
        assert!(!error.message().contains("bedrock-secret-value"));
        assert!(events.is_empty());
        let _ = fs::remove_file(ca);

        let server = TestServer::start(|_| {
            MockResponse::json(500, br#"{"message":"server error"}"#.to_vec())
        })
        .await;
        let ca = temp_file("ca500", server.pem().as_bytes(), 0o600);
        let config = BedrockConfig::new("us-east-1", "amazon.nova-micro-v1:0")
            .with_ca_file(&ca)
            .with_endpoint(server.url("/converse"));
        let client = BedrockClient::new(config, creds()).expect("client");
        let model = BedrockModelClient::new(client, "m".to_owned(), Some(16));
        let error = model
            .stream_chat(&messages, &tls, &mut |_| {})
            .await
            .expect_err("500 must fail");
        assert_eq!(error.kind_str(), "transient", "{error}");
        assert!(error.is_retry_eligible());
        assert!(error.message().contains("HTTP 500"), "{error}");
        let _ = fs::remove_file(ca);
    });
}

#[test]
fn bedrock_credentials_report_missing_env_and_bad_key_file_without_values() {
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

    let mut provider = ProviderConfig {
        kind: "bedrock".to_owned(),
        region: Some("us-east-1".to_owned()),
        model_id: Some("amazon.nova-micro-v1:0".to_owned()),
        ..ProviderConfig::default()
    };
    let error = bedrock_credentials_from_provider(&provider).expect_err("missing creds");
    assert!(error.contains("Bedrock credentials missing"), "{error}");

    // Bad key file: insecure mode 0644 is rejected and the secret is not echoed.
    let bad_mode = temp_file(
        "creds-bad-mode",
        b"AKIABADFILE\nsuper-secret-value\n",
        0o644,
    );
    provider.key_file = bad_mode.clone();
    let error = bedrock_credentials_from_provider(&provider).expect_err("bad mode");
    assert!(error.contains("0600"), "{error}");
    assert!(!error.contains("super-secret-value"), "{error}");
    let _ = fs::remove_file(&bad_mode);

    // Malformed key file: one line instead of two.
    let bad_shape = temp_file("creds-bad-shape", b"only-one-line\n", 0o600);
    provider.key_file = bad_shape.clone();
    let error = bedrock_credentials_from_provider(&provider).expect_err("bad shape");
    assert!(error.contains("two lines"), "{error}");
    let _ = fs::remove_file(&bad_shape);

    // Valid key file (mode 0600) resolves and no values leak into errors.
    let good = temp_file("creds-good", b"AKIAGOOD\nsecret-good-value\n", 0o600);
    provider.key_file = good.clone();
    let creds = bedrock_credentials_from_provider(&provider).expect("valid creds");
    assert_eq!(creds.access_key, "AKIAGOOD");
    assert_eq!(creds.secret_key, "secret-good-value");
    let _ = fs::remove_file(&good);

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
fn config_bedrock_key_file_is_optional_and_turns_enable_when_file_is_valid() {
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

    let key = temp_file("config-creds", b"AKIACONFIG\nsecret-config-value\n", 0o600);
    let text = format!(
        r#"
schema_version = 1
data_dir = "/var/lib/picohermes"
workspace = "/srv/picohermes/work"

[providers.bedrock]
region = "us-east-1"
model_id = "amazon.nova-micro-v1:0"
key_file = "{}"

[telegram]
token_file = "/etc/picohermes/secrets/telegram"
owner_id = 123456789
chat_id = 123456789
"#,
        key.display()
    );
    let config = Config::parse_str(&text).unwrap();
    assert!(config.model_turns_enabled());
    assert_eq!(config.provider.bedrock_credentials_source(), "file");

    let _ = fs::remove_file(&key);
    let config = Config::parse_str(&text).unwrap();
    assert!(!config.model_turns_enabled());
    assert_eq!(config.provider.bedrock_credentials_source(), "missing");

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
