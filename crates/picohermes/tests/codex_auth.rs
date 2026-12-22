//! Codex PKCE auth login tests against a local mock HTTPS token server and a
//! loopback callback listener (plus the `--manual` paste path).

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockResponse, TestServer};
use pico_wire::oauth::{self, AuthCodeFlow, TokenStore};
use pico_wire::{HttpClient, HttpLimits};
use picohermes::auth::login_codex_with_flow;
use picohermes::config::Config;

fn write_config(root: &Path) -> Config {
    let data_dir = root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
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
        data_dir.display(),
        root.join("work").display(),
        root.join("unused-key").display(),
        root.join("unused-token").display()
    );
    Config::parse_str(&text).unwrap()
}

fn query_param(url: &str, key: &str) -> String {
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return v.to_string();
            }
        }
    }
    panic!("missing {key} in {url}");
}

async fn token_server() -> TestServer {
    TestServer::start(|req| {
        if req.method == "POST" && req.path == "/oauth/token" {
            MockResponse::json(
                200,
                r#"{"access_token":"codex-access-secret","refresh_token":"codex-refresh-secret","expires_in":3600,"token_type":"Bearer"}"#,
            )
        } else {
            MockResponse::json(404, "{}")
        }
    })
    .await
}

#[tokio::test]
async fn codex_login_manual_paste_exchanges_pkce_and_saves_token() {
    let tmp = tempfile::tempdir().unwrap();
    let config = write_config(tmp.path());
    let server = token_server().await;
    let http = HttpClient::new(
        HttpLimits::default(),
        Some(server.pem().as_bytes().to_vec()),
    )
    .unwrap();
    let flow = AuthCodeFlow::new(
        "openai-codex",
        "app_test_client",
        "https://auth.example/oauth/authorize",
        server.url("/oauth/token"),
    )
    .with_scopes(["openid", "offline_access"])
    .with_redirect_uri("http://localhost:1455/auth/callback");

    let state_holder: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mut printed = Vec::new();
    let mut input = |_prompt: &str| -> Result<String, String> {
        let state = state_holder.lock().unwrap().clone().unwrap();
        Ok(format!(
            "http://localhost:1455/auth/callback?code=paste-code&state={state}"
        ))
    };
    let mut out = |line: &str| {
        printed.push(line.to_string());
        if line.contains("code_challenge=") {
            *state_holder.lock().unwrap() = Some(query_param(line, "state"));
        }
    };
    let lines = login_codex_with_flow(
        &config,
        &flow,
        &http,
        true,
        "127.0.0.1:0",
        5,
        &mut out,
        &mut input,
    )
    .await
    .unwrap();

    let joined = lines.join("\n");
    assert!(
        joined.contains("oauth openai-codex: authorized"),
        "{joined}"
    );
    assert!(joined.contains("expires_at="), "{joined}");
    let printed_text = printed.join("\n");
    assert!(printed_text.contains("authorize"));
    assert!(!printed_text.contains("codex-access-secret"));
    assert!(!printed_text.contains("codex-refresh-secret"));
    assert!(!joined.contains("codex-access-secret"));
    assert!(!joined.contains("codex-refresh-secret"));

    let store = TokenStore::new(config.oauth_token_store_path());
    let tokens = store.load("openai-codex").unwrap().unwrap();
    assert_eq!(tokens.access_token, "codex-access-secret");
    assert_eq!(
        tokens.refresh_token.as_deref(),
        Some("codex-refresh-secret")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(config.oauth_token_store_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8(requests[0].body.clone()).unwrap();
    assert!(body.contains("grant_type=authorization_code"), "{body}");
    assert!(body.contains("code=paste-code"), "{body}");
    assert!(body.contains("client_id=app_test_client"), "{body}");
    assert!(body.contains("code_verifier="), "{body}");
    assert!(
        body.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"),
        "{body}"
    );
    // The authorization URL carried an S256 challenge.
    assert!(printed_text.contains("code_challenge_method=S256"));
}

#[tokio::test]
async fn codex_login_loopback_callback_exchanges_code() {
    let tmp = tempfile::tempdir().unwrap();
    let config = write_config(tmp.path());
    let server = token_server().await;
    let http = HttpClient::new(
        HttpLimits::default(),
        Some(server.pem().as_bytes().to_vec()),
    )
    .unwrap();
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let flow = AuthCodeFlow::new(
        "openai-codex",
        "app_test_client",
        "https://auth.example/oauth/authorize",
        server.url("/oauth/token"),
    )
    .with_redirect_uri(format!("http://localhost:{port}/auth/callback"));

    let state_holder: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let client_result: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mut printed = Vec::new();
    let mut input = |_prompt: &str| -> Result<String, String> { Err("unused".to_string()) };
    let state_for_out = state_holder.clone();
    let result_for_out = client_result.clone();
    let mut out = |line: &str| {
        printed.push(line.to_string());
        if !line.contains("code_challenge=") {
            return;
        }
        let state = query_param(line, "state");
        *state_for_out.lock().unwrap() = Some(state.clone());
        let result = result_for_out.clone();
        std::thread::spawn(move || {
            let request = format!(
                "GET /auth/callback?code=loopback-code&state={state} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.write_all(request.as_bytes());
                    let mut response = String::new();
                    let _ = stream.read_to_string(&mut response);
                    *result.lock().unwrap() = Some(response);
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            *result.lock().unwrap() = Some("connect timed out".to_string());
        });
    };
    let lines = login_codex_with_flow(
        &config,
        &flow,
        &http,
        false,
        &format!("127.0.0.1:{port}"),
        5,
        &mut out,
        &mut input,
    )
    .await
    .unwrap();
    assert!(lines.join("\n").contains("oauth openai-codex: authorized"));

    // Wait briefly for the loopback client thread to capture the 200 response.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let response = loop {
        if let Some(response) = client_result.lock().unwrap().clone() {
            break response;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(response.contains("200 OK"), "{response}");
    assert!(response.contains("you can close this window"), "{response}");

    let tokens = TokenStore::new(config.oauth_token_store_path())
        .load("openai-codex")
        .unwrap()
        .unwrap();
    assert_eq!(tokens.access_token, "codex-access-secret");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8(requests[0].body.clone()).unwrap();
    assert!(body.contains("code=loopback-code"), "{body}");
    assert_eq!(oauth::pkce_challenge("test"), oauth::pkce_challenge("test"));
}

#[test]
fn codex_callback_bind_addr_and_manual_query_helpers() {
    let flow = AuthCodeFlow::new(
        "openai-codex",
        "id",
        "https://auth.example/authorize",
        "https://auth.example/token",
    );
    assert_eq!(
        picohermes::auth::callback_bind_addr(&flow),
        "127.0.0.1:1455"
    );
    assert_eq!(
        picohermes::auth::manual_callback_query(
            "http://localhost:1455/auth/callback?code=abc&state=xyz#frag"
        ),
        "code=abc&state=xyz"
    );
    assert_eq!(
        picohermes::auth::manual_callback_query("?code=abc&state=xyz"),
        "code=abc&state=xyz"
    );
}
