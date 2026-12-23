//! Daemon-level end-to-end tests driving the real binary against local mock
//! Telegram and mock OpenAI HTTPS servers.

mod common;

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{MockResponse, TestServer};
use serde_json::{json, Value};
use tempfile::TempDir;

fn sse(events: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for event in events {
        out.push_str("data: ");
        out.push_str(&serde_json::to_string(event).unwrap());
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

fn sse_text(text: &str) -> Vec<u8> {
    sse(&[
        json!({"choices": [{"delta": {"content": text}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    ])
}

fn sse_tool_call(id: &str, name: &str, arguments: &str) -> Vec<u8> {
    sse(&[
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ])
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

struct Fixture {
    _tmp: TempDir,
    data_dir: PathBuf,
    workspace: PathBuf,
    config: PathBuf,
    ca_file: PathBuf,
    key_file: PathBuf,
    token_file: PathBuf,
}

fn fixture(tmp: TempDir) -> Fixture {
    let root = tmp.path().to_path_buf();
    let data_dir = root.join("data");
    let workspace = root.join("workspace");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let ca_file = root.join("ca.pem");
    let key_file = root.join("provider-key");
    let token_file = root.join("telegram-token");
    write_file(&key_file, "test-key\n");
    write_file(&token_file, "TEST-TOKEN\n");
    Fixture {
        _tmp: tmp,
        data_dir,
        workspace,
        config: root.join("config.toml"),
        ca_file,
        key_file,
        token_file,
    }
}

/// Write a config that points provider and telegram at the given mock servers.
/// Both self-signed server roots are bundled into one PEM trust file.
fn write_config(fx: &Fixture, telegram: &TestServer, provider: &TestServer) {
    write_config_with(fx, telegram, provider, "");
}

fn write_config_with(fx: &Fixture, telegram: &TestServer, provider: &TestServer, extra: &str) {
    let bundle = format!("{}{}", telegram.pem(), provider.pem());
    write_file(&fx.ca_file, &bundle);
    let text = format!(
        r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "{}"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024
ca_file = "{}"

[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77
base_url = "{}"
ca_file = "{}"

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
{}"#,
        fx.data_dir.display(),
        fx.workspace.display(),
        provider.url("/v1"),
        fx.key_file.display(),
        fx.ca_file.display(),
        fx.token_file.display(),
        telegram.url(""),
        fx.ca_file.display(),
        extra,
    );
    fs::write(&fx.config, text).unwrap();
}

/// Mock Telegram Bot API: a scripted update queue filtered by offset plus a
/// log of delivered sendMessage calls.
struct TelegramMock {
    server: TestServer,
    queue: Arc<Mutex<Vec<Value>>>,
    sends: Arc<Mutex<Vec<(i64, String)>>>,
    markups: Arc<Mutex<Vec<(i64, String, Value)>>>,
    callback_answers: Arc<Mutex<Vec<Value>>>,
    edits: Arc<Mutex<Vec<Value>>>,
    voice_sends: Arc<Mutex<Vec<String>>>,
}

impl TelegramMock {
    async fn start() -> Self {
        let queue = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sends = Arc::new(Mutex::new(Vec::<(i64, String)>::new()));
        let markups = Arc::new(Mutex::new(Vec::<(i64, String, Value)>::new()));
        let callback_answers = Arc::new(Mutex::new(Vec::<Value>::new()));
        let edits = Arc::new(Mutex::new(Vec::<Value>::new()));
        let voice_sends = Arc::new(Mutex::new(Vec::<String>::new()));
        let queue_h = queue.clone();
        let sends_h = sends.clone();
        let markups_h = markups.clone();
        let callback_answers_h = callback_answers.clone();
        let edits_h = edits.clone();
        let voice_sends_h = voice_sends.clone();
        let server = TestServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", path) if path.ends_with("/getUpdates") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                let offset = body.get("offset").and_then(Value::as_i64);
                let updates: Vec<Value> = queue_h
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|update| {
                        let id = update["update_id"].as_i64().unwrap_or(0);
                        offset.is_none_or(|off| id >= off)
                    })
                    .cloned()
                    .collect();
                MockResponse::json(200, json!({"ok": true, "result": updates}).to_string())
            }
            ("POST", path) if path.ends_with("/sendMessage") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                let chat_id = body["chat_id"].as_i64().unwrap_or(0);
                let text = body["text"].as_str().unwrap_or("").to_string();
                if let Some(markup) = body.get("reply_markup") {
                    if markup.get("inline_keyboard").is_some() {
                        markups_h
                            .lock()
                            .unwrap()
                            .push((chat_id, text.clone(), markup.clone()));
                    }
                }
                sends_h.lock().unwrap().push((chat_id, text));
                MockResponse::json(
                    200,
                    json!({"ok": true, "result": {"message_id": 1}}).to_string(),
                )
            }
            ("POST", path) if path.ends_with("/answerCallbackQuery") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                callback_answers_h.lock().unwrap().push(body);
                MockResponse::json(200, json!({"ok": true, "result": true}).to_string())
            }
            ("POST", path) if path.ends_with("/editMessageText") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                edits_h.lock().unwrap().push(body);
                MockResponse::json(
                    200,
                    json!({"ok": true, "result": {"message_id": 1}}).to_string(),
                )
            }
            ("POST", path) if path.ends_with("/getFile") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                let file_id = body["file_id"].as_str().unwrap_or("").to_string();
                MockResponse::json(
                    200,
                    json!({
                        "ok": true,
                        "result": {
                            "file_id": file_id,
                            "file_unique_id": "uniq-1",
                            "file_size": 4,
                            "file_path": "voice/file_1.oga"
                        }
                    })
                    .to_string(),
                )
            }
            ("GET", path) if path.contains("/file/bot") && path.ends_with("/voice/file_1.oga") => {
                MockResponse::text(200, "audio/ogg", b"OggS".to_vec())
            }
            ("POST", path) if path.ends_with("/sendVoice") => {
                voice_sends_h
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req.body).to_string());
                MockResponse::json(
                    200,
                    json!({"ok": true, "result": {"message_id": 2}}).to_string(),
                )
            }
            _ => MockResponse::json(404, b"{}".to_vec()),
        })
        .await;
        Self {
            server,
            queue,
            sends,
            markups,
            callback_answers,
            edits,
            voice_sends,
        }
    }

    fn push(&self, update_id: i64, from_id: i64, chat_id: i64, text: &str) {
        self.queue.lock().unwrap().push(json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id,
                "from": {"id": from_id},
                "chat": {"id": chat_id, "type": "private"},
                "date": 1,
                "text": text
            }
        }));
    }

    fn push_owner(&self, update_id: i64, text: &str) {
        self.push(update_id, 42, 77, text);
    }

    fn push_callback(&self, update_id: i64, data: &str) {
        self.queue.lock().unwrap().push(json!({
            "update_id": update_id,
            "callback_query": {
                "id": format!("cbq-{update_id}"),
                "from": {"id": 42},
                "chat_instance": "-1",
                "data": data,
                "message": {
                    "message_id": 500 + update_id,
                    "from": {"id": 1},
                    "chat": {"id": 77, "type": "private"},
                    "date": 1,
                    "text": "approval required"
                }
            }
        }));
    }

    #[allow(dead_code)]
    fn push_photo(&self, update_id: i64, caption: &str) {
        self.queue.lock().unwrap().push(json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id,
                "from": {"id": 42},
                "chat": {"id": 77, "type": "private"},
                "date": 1,
                "caption": caption,
                "photo": [
                    {"file_id": "photo-small", "file_unique_id": "p1", "width": 10, "height": 10, "file_size": 4},
                    {"file_id": "photo-large", "file_unique_id": "p2", "width": 20, "height": 20, "file_size": 4}
                ]
            }
        }));
    }

    #[allow(dead_code)]
    fn push_document(&self, update_id: i64, file_name: &str, caption: &str) {
        self.queue.lock().unwrap().push(json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id,
                "from": {"id": 42},
                "chat": {"id": 77, "type": "private"},
                "date": 1,
                "caption": caption,
                "document": {
                    "file_id": "doc-file-1",
                    "file_unique_id": "d1",
                    "file_name": file_name,
                    "mime_type": "text/plain",
                    "file_size": 4
                }
            }
        }));
    }

    fn markups(&self) -> Vec<(i64, String, Value)> {
        self.markups.lock().unwrap().clone()
    }

    fn callback_answers(&self) -> Vec<Value> {
        self.callback_answers.lock().unwrap().clone()
    }

    fn edits(&self) -> Vec<Value> {
        self.edits.lock().unwrap().clone()
    }

    fn push_voice(&self, update_id: i64) {
        self.queue.lock().unwrap().push(json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id,
                "from": {"id": 42},
                "chat": {"id": 77, "type": "private"},
                "date": 1,
                "voice": {
                    "file_id": "voice-file-1",
                    "file_unique_id": "uniq-1",
                    "duration": 2,
                    "mime_type": "audio/ogg",
                    "file_size": 4
                }
            }
        }));
    }

    fn sends(&self) -> Vec<(i64, String)> {
        self.sends.lock().unwrap().clone()
    }

    fn texts(&self) -> Vec<String> {
        self.sends().into_iter().map(|(_, text)| text).collect()
    }

    fn voice_sends(&self) -> Vec<String> {
        self.voice_sends.lock().unwrap().clone()
    }
}

async fn model_server(
    responses: Arc<Mutex<VecDeque<MockResponse>>>,
) -> (TestServer, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_h = calls.clone();
    let server = TestServer::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            calls_h.fetch_add(1, Ordering::SeqCst);
            let next = responses.lock().unwrap().pop_front();
            match next {
                Some(response) => response,
                None => MockResponse::text(200, "text/event-stream", sse_text("fallback answer"))
                    .chunked(23),
            }
        } else {
            MockResponse::json(404, b"{}".to_vec())
        }
    })
    .await;
    (server, calls)
}

fn responses(items: Vec<MockResponse>) -> Arc<Mutex<VecDeque<MockResponse>>> {
    Arc::new(Mutex::new(items.into()))
}

fn sse_response(body: Vec<u8>) -> MockResponse {
    MockResponse::text(200, "text/event-stream", body).chunked(29)
}

/// Child process guard that always cleans up the daemon.
struct Daemon {
    child: Child,
}

impl Daemon {
    fn spawn(config: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_picochili"))
            .args(["daemon", "--config", config.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon");
        Self { child }
    }

    async fn shutdown(mut self) {
        let pid = self.child.id().to_string();
        let killed = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .expect("kill -TERM");
        assert!(killed.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait().unwrap() {
                Some(status) => {
                    assert!(status.success(), "daemon exited with {status}");
                    return;
                }
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    panic!("daemon did not exit after SIGTERM");
                }
                None => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

async fn wait_until<F: FnMut() -> bool>(label: &str, timeout: Duration, mut predicate: F) {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for: {label}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_send(
    telegram: &TelegramMock,
    label: &str,
    timeout: Duration,
    predicate: impl Fn(&str) -> bool + Copy,
) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(text) = telegram.texts().into_iter().find(|text| predicate(text)) {
            return text;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for Telegram message ({label}); sends: {:?}",
                telegram.texts()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn extract_nonce(text: &str) -> String {
    let rest = text
        .split("/approve ")
        .nth(1)
        .unwrap_or_else(|| panic!("no /approve in message: {text}"));
    rest.split_whitespace()
        .next()
        .unwrap_or_else(|| panic!("empty nonce in message: {text}"))
        .to_string()
}

async fn wait_for_telegram_offset(fx: &Fixture, expected_min: i64) {
    let path = fx.data_dir.join("telegram-state.json");
    wait_until("telegram offset advanced", Duration::from_secs(10), || {
        fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.get("offset").and_then(Value::as_i64))
            .is_some_and(|offset| offset >= expected_min)
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_owner_prompt_gets_model_reply() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let (provider, model_calls) =
        model_server(responses(vec![sse_response(sse_text("Owner answer 123"))])).await;
    write_config(&fx, &telegram.server, &provider);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_owner(100, "hello daemon");

    let reply = wait_for_send(
        &telegram,
        "owner prompt reply",
        Duration::from_secs(12),
        |text| text.contains("Owner answer 123"),
    )
    .await;
    assert!(reply.contains("Owner answer 123"));
    let sends = telegram.sends();
    assert_eq!(sends.len(), 1, "unexpected sends: {sends:?}");
    assert_eq!(sends[0].0, 77, "reply must target owner chat_id");
    assert_eq!(model_calls.load(Ordering::SeqCst), 1);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_unauthorized_sender_is_rejected_without_model_or_session() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let (provider, model_calls) = model_server(responses(vec![sse_response(sse_text(
        "should never be produced",
    ))]))
    .await;
    write_config(&fx, &telegram.server, &provider);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push(200, 999, 77, "unauthorized sender");
    telegram.push(201, 42, 88, "unauthorized chat");
    wait_for_telegram_offset(&fx, 202).await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    assert_eq!(
        model_calls.load(Ordering::SeqCst),
        0,
        "unauthorized updates must not reach the model"
    );
    assert!(
        telegram.sends().is_empty(),
        "unauthorized updates must not produce messages: {:?}",
        telegram.texts()
    );
    let sessions = fx.data_dir.join("sessions");
    let no_sessions = !sessions.exists()
        || fs::read_dir(&sessions)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true);
    assert!(
        no_sessions,
        "unauthorized updates must not create a session"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_write_approval_round_trip_approve() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let args = json!({"path": "approved.txt", "content": "approval body\n"}).to_string();
    let (provider, model_calls) = model_server(responses(vec![
        sse_response(sse_tool_call("call_write_approve", "write_file", &args)),
        sse_response(sse_text("Write requested; waiting for owner approval.")),
    ]))
    .await;
    write_config(&fx, &telegram.server, &provider);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_owner(300, "Please write approved.txt");

    let prompt = wait_for_send(
        &telegram,
        "approval prompt",
        Duration::from_secs(12),
        |text| text.contains("/approve "),
    )
    .await;
    assert!(
        !fx.workspace.join("approved.txt").exists(),
        "file must not exist while approval is pending"
    );
    let nonce = extract_nonce(&prompt);
    assert!(!nonce.is_empty());
    assert!(
        prompt.contains(&format!("/deny {nonce}")),
        "prompt should offer deny too: {prompt}"
    );

    telegram.push_owner(301, &format!("/approve {nonce}"));
    let confirmation = wait_for_send(
        &telegram,
        "approval confirmation",
        Duration::from_secs(12),
        |text| text.contains(&format!("approval {nonce} approved")),
    )
    .await;
    assert!(confirmation.contains("executed"), "{confirmation}");
    assert_eq!(
        fs::read_to_string(fx.workspace.join("approved.txt")).unwrap(),
        "approval body\n"
    );
    assert!(
        model_calls.load(Ordering::SeqCst) >= 2,
        "expected a tool round plus final model response"
    );
    let final_reply = telegram
        .texts()
        .into_iter()
        .find(|text| text.contains("waiting for owner approval"));
    assert!(
        final_reply.is_some(),
        "final model text should be delivered: {:?}",
        telegram.texts()
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_write_approval_round_trip_deny() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let args = json!({"path": "denied.txt", "content": "should not exist\n"}).to_string();
    let (provider, _model_calls) = model_server(responses(vec![
        sse_response(sse_tool_call("call_write_deny", "write_file", &args)),
        sse_response(sse_text("Write requested for the deny path.")),
    ]))
    .await;
    write_config(&fx, &telegram.server, &provider);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_owner(400, "Please write denied.txt");

    let prompt = wait_for_send(
        &telegram,
        "approval prompt",
        Duration::from_secs(12),
        |text| text.contains("/approve "),
    )
    .await;
    let nonce = extract_nonce(&prompt);
    assert!(!fx.workspace.join("denied.txt").exists());

    telegram.push_owner(401, &format!("/deny {nonce}"));
    let confirmation = wait_for_send(
        &telegram,
        "deny confirmation",
        Duration::from_secs(12),
        |text| text.contains(&format!("approval {nonce} denied")),
    )
    .await;
    assert!(
        confirmation.contains("no write was executed"),
        "{confirmation}"
    );
    assert!(
        !fx.workspace.join("denied.txt").exists(),
        "denied write must not create the file"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_commands_respond_status_new_resume_help() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let (provider, model_calls) = model_server(responses(vec![sse_response(sse_text(
        "model should not be called by commands",
    ))]))
    .await;
    write_config(&fx, &telegram.server, &provider);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_owner(500, "/status");
    telegram.push_owner(501, "/new");
    telegram.push_owner(502, "/resume sess-command-1");
    telegram.push_owner(503, "/help");

    wait_for_send(
        &telegram,
        "/status reply",
        Duration::from_secs(12),
        |text| text.contains("PicoChili state="),
    )
    .await;
    wait_for_send(&telegram, "/new reply", Duration::from_secs(12), |text| {
        text.contains("new session: telegram-")
    })
    .await;
    wait_for_send(
        &telegram,
        "/resume reply",
        Duration::from_secs(12),
        |text| text.contains("resumed session: sess-command-1"),
    )
    .await;
    let help = wait_for_send(&telegram, "/help reply", Duration::from_secs(12), |text| {
        text.contains("commands: /status /cancel /new /resume [id] /help")
    })
    .await;
    assert!(help.contains("/status") && help.contains("/resume"));
    assert_eq!(model_calls.load(Ordering::SeqCst), 0);
    assert!(
        telegram.sends().iter().all(|(chat_id, _)| *chat_id == 77),
        "all replies must target owner chat_id"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_model_outage_replies_with_error_and_monitoring_stays_responsive() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_h = calls.clone();
    let provider = TestServer::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            calls_h.fetch_add(1, Ordering::SeqCst);
            MockResponse::json(500, br#"{"error":{"message":"provider down"}}"#.to_vec())
        } else {
            MockResponse::json(404, b"{}".to_vec())
        }
    })
    .await;
    write_config(&fx, &telegram.server, &provider);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_owner(600, "hello during outage");

    let error_reply = wait_for_send(
        &telegram,
        "model outage error reply",
        Duration::from_secs(12),
        |text| text.contains("model transient error") || text.contains("HTTP 500"),
    )
    .await;
    assert!(
        error_reply.len() <= 4096,
        "error reply must be bounded, got {} bytes",
        error_reply.len()
    );
    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "transient 500 should be retried at least once, calls={}",
        calls.load(Ordering::SeqCst)
    );

    // Control plane still works while the provider is failing.
    telegram.push_owner(601, "/status");
    wait_for_send(
        &telegram,
        "/status after outage",
        Duration::from_secs(12),
        |text| text.contains("PicoChili state="),
    )
    .await;

    daemon.shutdown().await;
}

/// Write a config with Telegram, provider and voice endpoints all trusting
/// each other's self-signed roots.
fn write_voice_config(
    fx: &Fixture,
    telegram: &TestServer,
    provider: &TestServer,
    voice: &TestServer,
    voice_replies: bool,
) -> PathBuf {
    let bundle = format!("{}{}{}", telegram.pem(), provider.pem(), voice.pem());
    write_file(&fx.ca_file, &bundle);
    let voice_key = fx.config.parent().unwrap().join("voice-key");
    write_file(&voice_key, "voice-secret-key\n");
    let channels = if voice_replies {
        "[channels.telegram]\nvoice_replies = true\n"
    } else {
        ""
    };
    let text = format!(
        r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "{}"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024
ca_file = "{}"

[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77
base_url = "{}"
ca_file = "{}"

[voice]
base_url = "{}"
key_file = "{}"
ca_file = "{}"

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4

{}"#,
        fx.data_dir.display(),
        fx.workspace.display(),
        provider.url("/v1"),
        fx.key_file.display(),
        fx.ca_file.display(),
        fx.token_file.display(),
        telegram.url(""),
        fx.ca_file.display(),
        voice.url("/v1"),
        voice_key.display(),
        fx.ca_file.display(),
        channels,
    );
    fs::write(&fx.config, text).unwrap();
    voice_key
}

async fn voice_server(transcription: MockResponse, speech: MockResponse) -> TestServer {
    let transcription = Arc::new(Mutex::new(Some(transcription)));
    let speech = Arc::new(Mutex::new(Some(speech)));
    TestServer::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/audio/transcriptions") {
            if let Some(response) = transcription.lock().unwrap().take() {
                return response;
            }
            return MockResponse::json(200, r#"{"text":"hello from voice"}"#.to_string());
        }
        if req.method == "POST" && req.path.ends_with("/audio/speech") {
            if let Some(response) = speech.lock().unwrap().take() {
                return response;
            }
            return MockResponse::text(200, "audio/mpeg", b"ID3-fake-mp3".to_vec());
        }
        MockResponse::json(404, b"{}".to_vec())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_voice_note_transcribes_and_uses_voice_prefixed_prompt() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let bodies_h = bodies.clone();
    let provider = TestServer::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            bodies_h
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&req.body).to_string());
            MockResponse::text(200, "text/event-stream", sse_text("Voice answer"))
        } else {
            MockResponse::json(404, b"{}".to_vec())
        }
    })
    .await;
    let voice = voice_server(
        MockResponse::json(200, r#"{"text":"hello from voice"}"#.to_string()),
        MockResponse::text(200, "audio/mpeg", b"ID3-fake-mp3".to_vec()),
    )
    .await;
    write_voice_config(&fx, &telegram.server, &provider, &voice, false);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_voice(700);

    wait_for_send(&telegram, "voice reply", Duration::from_secs(12), |text| {
        text.contains("Voice answer")
    })
    .await;
    assert!(
        bodies.lock().unwrap()[0].contains("[voice] hello from voice"),
        "model prompt missing transcript prefix: {}",
        bodies.lock().unwrap()[0]
    );
    let voice_requests = voice.requests();
    assert!(
        voice_requests.iter().any(|req| {
            req.path.ends_with("/audio/transcriptions")
                && req
                    .header("authorization")
                    .is_some_and(|value| value == "Bearer voice-secret-key")
        }),
        "STT request must carry the configured key"
    );
    assert!(telegram.voice_sends().is_empty());
    assert!(telegram
        .texts()
        .iter()
        .all(|text| !text.contains("voice transcription")));

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_voice_note_transcription_failure_replies_short_error() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let (provider, model_calls) = model_server(responses(vec![sse_response(sse_text(
        "should not be called",
    ))]))
    .await;
    let voice = voice_server(
        MockResponse::json(500, br#"{"error":{"message":"stt down"}}"#.to_vec()),
        MockResponse::text(200, "audio/mpeg", b"ID3-fake-mp3".to_vec()),
    )
    .await;
    write_voice_config(&fx, &telegram.server, &provider, &voice, false);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_voice(710);

    let reply = wait_for_send(
        &telegram,
        "voice failure reply",
        Duration::from_secs(12),
        |text| text.contains("voice transcription failed") || text.contains("voice message"),
    )
    .await;
    assert!(
        reply.contains("voice transcription failed"),
        "unexpected error reply: {reply}"
    );
    assert!(!reply.contains("TEST-TOKEN"), "{reply}");
    assert!(!reply.contains("voice-secret-key"), "{reply}");
    assert_eq!(model_calls.load(Ordering::SeqCst), 0);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_voice_reply_sends_sendvoice_when_enabled() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let provider = TestServer::start(|req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            MockResponse::text(200, "text/event-stream", sse_text("Spoken reply"))
        } else {
            MockResponse::json(404, b"{}".to_vec())
        }
    })
    .await;
    let voice = voice_server(
        MockResponse::json(200, r#"{"text":"say this"}"#.to_string()),
        MockResponse::text(200, "audio/mpeg", b"ID3-fake-mp3".to_vec()),
    )
    .await;
    write_voice_config(&fx, &telegram.server, &provider, &voice, true);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_voice(720);

    wait_until("sendVoice called", Duration::from_secs(12), || {
        !telegram.voice_sends().is_empty()
    })
    .await;
    let voices = telegram.voice_sends();
    assert!(
        voices[0].contains("ID3-fake-mp3"),
        "sendVoice body should carry synthesized audio: {}",
        voices[0]
    );
    assert!(
        voices[0].contains("name=\"voice\""),
        "sendVoice should use multipart voice field: {}",
        voices[0]
    );
    assert!(
        telegram
            .texts()
            .iter()
            .all(|text| !text.contains("Spoken reply")),
        "voice replies must not fall back to text on success: {:?}",
        telegram.texts()
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_startup_auto_resumes_interrupted_and_paused_tasks() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let (provider, model_calls) =
        model_server(responses(vec![sse_response(sse_text("Auto resumed done"))])).await;
    write_config_with(
        &fx,
        &telegram.server,
        &provider,
        "\n[tasks]\nauto_resume = true\nmax_attempts = 2\n",
    );

    let tasks_dir = fx.data_dir.join("tasks");
    fs::create_dir_all(&tasks_dir).unwrap();
    let task = |id: &str, status: &str, attempts: u32| {
        json!({
            "id": id,
            "title": format!("Task {id}"),
            "status": status,
            "steps": [{"label": "finish", "done": false}],
            "checkpoint": null,
            "attempts": attempts,
            "created_at": 100,
            "updated_at": 100
        })
    };
    fs::write(
        tasks_dir.join("resume-me.json"),
        serde_json::to_vec(&task("resume-me", "interrupted", 1)).unwrap(),
    )
    .unwrap();
    fs::write(
        tasks_dir.join("skip-me.json"),
        serde_json::to_vec(&task("skip-me", "paused", 2)).unwrap(),
    )
    .unwrap();

    let daemon = Daemon::spawn(&fx.config);
    wait_until("auto-resumed task done", Duration::from_secs(15), || {
        fs::read(tasks_dir.join("resume-me.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|task| task["status"] == "done")
    })
    .await;
    let resumed: Value =
        serde_json::from_slice(&fs::read(tasks_dir.join("resume-me.json")).unwrap()).unwrap();
    assert_eq!(resumed["status"], "done");
    assert_eq!(resumed["attempts"], 2);
    assert_eq!(resumed["checkpoint"], "Auto resumed done");
    assert!(model_calls.load(Ordering::SeqCst) >= 1);

    // Exhausted tasks stay untouched and the daemon remains healthy.
    let skipped: Value =
        serde_json::from_slice(&fs::read(tasks_dir.join("skip-me.json")).unwrap()).unwrap();
    assert_eq!(skipped["status"], "paused");
    assert_eq!(skipped["attempts"], 2);
    telegram.push_owner(900, "/status");
    wait_for_send(
        &telegram,
        "status after auto-resume",
        Duration::from_secs(12),
        |text| text.contains("PicoChili state=running"),
    )
    .await;

    daemon.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_inline_keyboard_approval_callback_executes_once() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let telegram = TelegramMock::start().await;
    let args =
        json!({"path": "button-approved.txt", "content": "button approved body\n"}).to_string();
    let (provider, _model_calls) = model_server(responses(vec![
        sse_response(sse_tool_call("call_write_button", "write_file", &args)),
        sse_response(sse_text("Button approval flow complete.")),
    ]))
    .await;
    write_config(&fx, &telegram.server, &provider);

    let daemon = Daemon::spawn(&fx.config);
    telegram.push_owner(1000, "Please write button-approved.txt");

    // Approval notice carries inline keyboard buttons and is delivered while
    // the turn is still running (broker notifier, not the outbox actor).
    let deadline = Instant::now() + Duration::from_secs(12);
    let (callback_data, prompt_text) = loop {
        if let Some((_, text, markup)) = telegram.markups().into_iter().next() {
            let buttons = markup["inline_keyboard"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let row = buttons
                .first()
                .and_then(|r| r.as_array())
                .cloned()
                .unwrap_or_default();
            if let Some(approve) = row
                .iter()
                .find(|b| b["text"].as_str() == Some("Approve"))
                .and_then(|b| b["callback_data"].as_str())
            {
                break (approve.to_string(), text);
            }
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for inline keyboard approval notice");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(prompt_text.contains("/approve "), "{prompt_text}");
    assert!(!fx.workspace.join("button-approved.txt").exists());

    telegram.push_callback(1001, &callback_data);
    wait_until("button approval executed", Duration::from_secs(12), || {
        fx.workspace.join("button-approved.txt").exists()
    })
    .await;
    assert_eq!(
        fs::read_to_string(fx.workspace.join("button-approved.txt")).unwrap(),
        "button approved body\n"
    );
    wait_for_send(
        &telegram,
        "button approval confirmation",
        Duration::from_secs(12),
        |text| text.contains("approved"),
    )
    .await;
    let answers = telegram.callback_answers();
    assert!(
        answers.iter().any(|a| a["callback_query_id"] == "cbq-1001"),
        "callback must be acknowledged: {answers:?}"
    );
    assert!(
        telegram
            .edits()
            .iter()
            .any(|e| e["message_id"].as_i64() == Some(1501)),
        "approval message must be edited: {:?}",
        telegram.edits()
    );

    // Replaying the same button payload (new update id) fails closed: the
    // callback is acknowledged with an alert and no second action executes.
    telegram.push_callback(1002, &callback_data);
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let answers = telegram.callback_answers();
        if answers.len() >= 2 {
            let replay = answers.last().unwrap();
            let text = replay["text"].as_str().unwrap_or("");
            assert!(
                text.contains("failed") || text.contains("already"),
                "unexpected replay ack: {replay}"
            );
            assert_eq!(replay["show_alert"], json!(true));
            break;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for replay callback acknowledgement");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        fs::read_to_string(fx.workspace.join("button-approved.txt")).unwrap(),
        "button approved body\n"
    );

    daemon.shutdown().await;
}
