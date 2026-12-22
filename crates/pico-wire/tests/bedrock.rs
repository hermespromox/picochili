mod common;

use std::fs;

use common::{block_on, MockResponse, TestServer};
use pico_wire::bedrock::{
    converse_endpoint, credentials_from_key_file, BedrockClient, BedrockConfig, BedrockReply, Role,
    DEFAULT_BEDROCK_MODEL, DEFAULT_BEDROCK_REGION,
};
use pico_wire::sigv4::AwsCredentials;
use serde_json::Value;

fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "picohermes-bedrock-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::write(&path, bytes).expect("write temp file");
    path
}

fn creds() -> AwsCredentials {
    AwsCredentials {
        access_key: "AKIATESTBEDROCK".to_owned(),
        secret_key: "bedrock-secret-value".to_owned(),
        session_token: Some("session-token-value".to_owned()),
    }
}

#[test]
fn default_region_model_and_endpoint_match_contract() {
    assert_eq!(DEFAULT_BEDROCK_REGION, "us-east-1");
    assert_eq!(DEFAULT_BEDROCK_MODEL, "amazon.nova-micro-v1:0");
    let config = BedrockConfig::default();
    let client = BedrockClient::new(config, creds()).expect("client");
    assert_eq!(
        client.endpoint(),
        converse_endpoint("us-east-1", "amazon.nova-micro-v1:0")
    );
}

#[test]
fn converse_signs_request_maps_body_and_parses_reply() {
    block_on(async {
        let server = TestServer::start(|req| {
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/model/amazon.nova-micro-v1%3A0/converse");
            let body: Value = serde_json::from_slice(&req.body).expect("json body");
            assert_eq!(body["system"][0]["text"], "You are concise.");
            assert_eq!(body["messages"][0]["role"], "user");
            assert_eq!(body["messages"][0]["content"][0]["text"], "Hello");
            assert_eq!(body["messages"][1]["role"], "assistant");
            assert_eq!(body["messages"][1]["content"][0]["text"], "Hi");
            assert_eq!(body["inferenceConfig"]["maxTokens"], 128);
            assert_eq!(body["inferenceConfig"]["temperature"], 0.1);
            MockResponse::json(
                200,
                br#"{"output":{"message":{"role":"assistant","content":[{"text":"Reply "},{"text":"text"}]}},"stopReason":"end_turn","usage":{"inputTokens":9,"outputTokens":2}}"#.to_vec(),
            )
        })
        .await;

        let ca_path = temp_file("ca", server.pem().as_bytes());
        let config = BedrockConfig::new("us-east-1", "amazon.nova-micro-v1:0")
            .with_ca_file(&ca_path)
            .with_endpoint(server.url("/model/amazon.nova-micro-v1%3A0/converse"));
        let client = BedrockClient::new(config, creds()).expect("client");
        let messages = vec![
            (Role::User, "Hello".to_owned()),
            (Role::Assistant, "Hi".to_owned()),
        ];
        let reply = client
            .converse(&messages, Some("You are concise."), 128, Some(0.1))
            .await
            .expect("converse");
        assert_eq!(
            reply,
            BedrockReply {
                text: "Reply text".to_owned(),
                stop_reason: "end_turn".to_owned(),
                input_tokens: 9,
                output_tokens: 2,
            }
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let req = &requests[0];
        let auth = req.header("authorization").expect("authorization header");
        assert!(
            auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIATESTBEDROCK/"),
            "{auth}"
        );
        assert!(auth.contains("/us-east-1/bedrock/aws4_request"), "{auth}");
        assert!(auth.contains("SignedHeaders="), "{auth}");
        assert!(auth.contains("Signature="), "{auth}");
        assert!(req.header("x-amz-date").is_some());
        assert_eq!(req.header("x-amz-content-sha256").map(str::len), Some(64));
        assert_eq!(
            req.header("x-amz-security-token"),
            Some("session-token-value")
        );
        let _ = fs::remove_file(&ca_path);
    });
}

#[test]
fn converse_reports_400_and_500_without_leaking_secrets() {
    block_on(async {
        let server = TestServer::start(|req| {
            assert_eq!(req.path, "/converse");
            MockResponse::json(
                400,
                br#"{"message":"ValidationException: bad input"}"#.to_vec(),
            )
        })
        .await;
        let ca_path = temp_file("ca400", server.pem().as_bytes());
        let config = BedrockConfig::new("us-east-1", "amazon.nova-micro-v1:0")
            .with_ca_file(&ca_path)
            .with_endpoint(server.url("/converse"));
        let client = BedrockClient::new(config, creds()).expect("client");
        let messages = vec![(Role::User, "hi".to_owned())];
        let error = client
            .converse(&messages, None, 16, None)
            .await
            .expect_err("400 must fail");
        assert!(error.contains("HTTP 400"), "{error}");
        assert!(!error.contains("bedrock-secret-value"), "{error}");
        assert!(!error.contains("session-token-value"), "{error}");
        let _ = fs::remove_file(&ca_path);

        let server = TestServer::start(|_| {
            MockResponse::json(500, br#"{"message":"InternalServerException"}"#.to_vec())
        })
        .await;
        let ca_path = temp_file("ca500", server.pem().as_bytes());
        let config = BedrockConfig::new("us-east-1", "amazon.nova-micro-v1:0")
            .with_ca_file(&ca_path)
            .with_endpoint(server.url("/converse"));
        let client = BedrockClient::new(config, creds()).expect("client");
        let error = client
            .converse(&messages, None, 16, None)
            .await
            .expect_err("500 must fail");
        assert!(error.contains("HTTP 500"), "{error}");
        assert!(error.contains("transient"), "{error}");
        assert!(!error.contains("bedrock-secret-value"), "{error}");
        let _ = fs::remove_file(&ca_path);
    });
}

#[test]
fn converse_requires_custom_ca_for_loopback_tls() {
    block_on(async {
        let server = TestServer::start(|_| MockResponse::json(200, b"{}".to_vec())).await;
        let config = BedrockConfig::new("us-east-1", "amazon.nova-micro-v1:0")
            .with_endpoint(server.url("/converse"));
        let client = BedrockClient::new(config, creds()).expect("client");
        let messages = vec![(Role::User, "hi".to_owned())];
        let error = client
            .converse(&messages, None, 16, None)
            .await
            .expect_err("self-signed cert without CA must fail");
        assert!(error.contains("TLS"), "{error}");
        assert!(server.requests().is_empty());
    });
}

#[cfg(unix)]
#[test]
fn key_file_credentials_require_mode_0600_and_two_lines() {
    use std::os::unix::fs::PermissionsExt;

    let path = temp_file("key", b"AKIAKEYFILE\nsecret-file-value\n");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let loaded = credentials_from_key_file(&path).expect("valid key file");
    assert_eq!(loaded.access_key, "AKIAKEYFILE");
    assert_eq!(loaded.secret_key, "secret-file-value");
    assert_eq!(loaded.session_token, None);

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let error = credentials_from_key_file(&path).expect_err("mode 0644 must fail");
    assert!(error.contains("0600"), "{error}");
    assert!(!error.contains("secret-file-value"), "{error}");

    let bad = temp_file("key-bad", b"only-one-line\n");
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o600)).unwrap();
    let error = credentials_from_key_file(&bad).expect_err("one line must fail");
    assert!(error.contains("two lines"), "{error}");
    assert!(!error.contains("only-one-line"), "{error}");

    let _ = fs::remove_file(path);
    let _ = fs::remove_file(bad);
}

#[test]
fn client_validation_rejects_bad_config() {
    let creds = creds();
    assert!(BedrockClient::new(BedrockConfig::new(" ", "model"), creds.clone()).is_err());
    assert!(BedrockClient::new(BedrockConfig::new("us-east-1", " "), creds.clone()).is_err());
    assert!(BedrockClient::new(
        BedrockConfig::new("us-east-1", "model").with_ca_file("/nonexistent/bedrock-ca.pem"),
        creds.clone()
    )
    .is_err());
    assert!(BedrockClient::new(
        BedrockConfig::new("us-east-1", "model"),
        AwsCredentials {
            access_key: String::new(),
            secret_key: "secret".to_owned(),
            session_token: None,
        }
    )
    .is_err());
}
