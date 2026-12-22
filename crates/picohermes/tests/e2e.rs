mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockResponse, TestServer};
use serde_json::{json, Value};
use tempfile::TempDir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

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

struct Fixture {
    _tmp: TempDir,
    root: PathBuf,
    data_dir: PathBuf,
    workspace: PathBuf,
    config: PathBuf,
    ca_file: PathBuf,
    key_file: PathBuf,
    token_file: PathBuf,
    host_token: PathBuf,
}

fn write_config(fixture: &Fixture, server: &TestServer, with_host: bool) -> String {
    let mut text = format!(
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
"#,
        fixture.data_dir.display(),
        fixture.workspace.display(),
        server.url("/v1"),
        fixture.key_file.display(),
        fixture.ca_file.display(),
        fixture.token_file.display(),
        server.url(""),
        fixture.ca_file.display(),
    );
    if with_host {
        text.push_str(&format!(
            r#"
[[hosts]]
alias = "lab"
url = "{}"
node = "pve"
ca_file = "{}"
token_file = "{}"
interval_secs = 1
failures_to_open = 3
successes_to_close = 2
"#,
            server.url(""),
            fixture.ca_file.display(),
            fixture.host_token.display(),
        ));
    }
    fs::write(&fixture.config, &text).unwrap();
    text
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
    let host_token = root.join("pve-token");
    write_file(&key_file, "test-key\n");
    write_file(&token_file, "TEST-TOKEN\n");
    write_file(&host_token, "root@pam!monitor=secret-uuid\n");
    Fixture {
        _tmp: tmp,
        root: root.clone(),
        data_dir,
        workspace,
        config: root.join("config.toml"),
        ca_file,
        key_file,
        token_file,
        host_token,
    }
}

async fn run_bin(args: &[String]) -> std::process::Output {
    let args = args.to_vec();
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_picohermes"))
            .args(&args)
            .output()
            .expect("run picohermes")
    })
    .await
    .unwrap()
}

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn run_prompt_returns_text_and_persists_session() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let server = TestServer::start(|req| {
        if req.path.ends_with("/chat/completions") {
            MockResponse::text(200, "text/event-stream", sse_text("Hello from the mock."))
                .chunked(37)
        } else {
            MockResponse::json(404, b"{}".to_vec())
        }
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);

    let cfg = fx.config.display().to_string();
    let out = run_bin(&args(&[
        "run",
        "--prompt",
        "Say hello",
        "--session",
        "sess-text-1",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Hello from the mock"));

    let list = run_bin(&args(&["sessions", "list", "--config", &cfg])).await;
    assert!(list.status.success());
    assert!(String::from_utf8_lossy(&list.stdout).contains("sess-text-1"));

    let show = run_bin(&args(&[
        "sessions",
        "show",
        "sess-text-1",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(show.status.success());
    let show_text = String::from_utf8_lossy(&show.stdout);
    assert!(show_text.contains("Hello from the mock"), "{show_text}");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn run_executes_read_file_tool_and_returns_final_text() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    write_file(&fx.workspace.join("docs/note.txt"), "tool evidence 42\n");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_handler = calls.clone();
    let server = TestServer::start(move |_req| {
        let n = calls_for_handler.fetch_add(1, Ordering::SeqCst);
        let body = if n == 0 {
            let arguments = json!({"path": "docs/note.txt"}).to_string();
            sse(&[
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_read_1", "type": "function", "function": {"name": "read_file", "arguments": arguments}}]}}]}),
                json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            ])
        } else {
            sse_text("Read result: tool evidence 42.")
        };
        MockResponse::text(200, "text/event-stream", body).chunked(31)
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);

    let cfg = fx.config.display().to_string();
    let out = run_bin(&args(&[
        "run",
        "--prompt",
        "Read docs/note.txt",
        "--session",
        "sess-tool-1",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Read result: tool evidence 42"), "{stdout}");

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "one tool round plus final answer");
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "read_file"));
    let second_body = String::from_utf8_lossy(&requests[1].body);
    assert!(second_body.contains("tool evidence 42"), "{second_body}");
}

#[tokio::test(flavor = "current_thread")]
async fn run_injects_memory_and_skill_catalog_and_body_into_context() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    write_file(
        &fx.data_dir.join("memories/MEMORY.md"),
        "Remember the lab host is pve-lab.\n",
    );
    write_file(
        &fx.data_dir.join("memories/USER.md"),
        "Owner prefers concise answers.\n",
    );
    write_file(
        &fx.data_dir.join("skills/ops/diagnose-disk/SKILL.md"),
        "---\nname: diagnose-disk\ndescription: Check disk health safely\n---\n# Diagnose\nCheck API before power.\n",
    );
    let saw_context = Arc::new(AtomicBool::new(false));
    let saw_for_handler = saw_context.clone();
    let server = TestServer::start(move |req| {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let system = body["messages"][0]["content"].as_str().unwrap_or("");
        if system.contains("pve-lab")
            && system.contains("Owner prefers concise answers")
            && system.contains("diagnose-disk")
            && system.contains("Check API before power")
        {
            saw_for_handler.store(true, Ordering::SeqCst);
        }
        MockResponse::text(
            200,
            "text/event-stream",
            sse_text("Memory and skill visible."),
        )
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);

    let cfg = fx.config.display().to_string();
    let out = run_bin(&args(&[
        "run",
        "--prompt",
        "Use diagnose-disk to inspect storage",
        "--session",
        "sess-ctx-1",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        saw_context.load(Ordering::SeqCst),
        "memory/skills missing from system context"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn memory_cli_is_revision_checked() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let server = TestServer::start(|_| MockResponse::json(200, b"{}".to_vec())).await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);
    let cfg = fx.config.display().to_string();

    let add = run_bin(&args(&[
        "memory",
        "add",
        "first decision",
        "--confirm",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let show = run_bin(&args(&["memory", "show", "--config", &cfg])).await;
    assert!(show.status.success());
    let show_text = String::from_utf8_lossy(&show.stdout);
    assert!(show_text.contains("first decision"), "{show_text}");
    let old_revision = show_text
        .lines()
        .find_map(|line| line.strip_prefix("revision="))
        .unwrap()
        .to_string();

    let add2 = run_bin(&args(&[
        "memory",
        "add",
        "second decision",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(add2.status.success());

    // Stale revision fails closed and leaves content untouched.
    let stale = run_bin(&args(&[
        "memory",
        "replace",
        "first decision",
        "changed",
        "--expected-revision",
        &old_revision,
        "--config",
        &cfg,
    ]))
    .await;
    assert_eq!(stale.status.code(), Some(2));
    let show2 = run_bin(&args(&["memory", "show", "--config", &cfg])).await;
    let show2_text = String::from_utf8_lossy(&show2.stdout);
    assert!(show2_text.contains("first decision"));
    assert!(!show2_text.contains("changed"));

    let replace = run_bin(&args(&[
        "memory",
        "replace",
        "second decision",
        "second corrected",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(replace.status.success());
    let remove = run_bin(&args(&[
        "memory",
        "remove",
        "first decision",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(remove.status.success());
    let show3 = run_bin(&args(&["memory", "show", "--config", &cfg])).await;
    let text3 = String::from_utf8_lossy(&show3.stdout);
    assert!(text3.contains("second corrected"));
    assert!(!text3.contains("first decision"));
}

#[tokio::test(flavor = "current_thread")]
async fn skills_propose_diff_approve_and_rollback_through_cli() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let server = TestServer::start(|_| MockResponse::json(200, b"{}".to_vec())).await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);
    let cfg = fx.config.display().to_string();

    let propose = run_bin(&args(&[
        "skills",
        "propose",
        "disk-check",
        "--body",
        "# Disk check\nCheck free space first.\n",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        propose.status.success(),
        "{}",
        String::from_utf8_lossy(&propose.stderr)
    );
    let text = String::from_utf8_lossy(&propose.stdout);
    let id1 = text
        .lines()
        .find_map(|line| line.strip_prefix("pending_id="))
        .expect("pending id")
        .to_string();

    let diff = run_bin(&args(&["skills", "diff", &id1, "--config", &cfg])).await;
    assert!(diff.status.success());
    assert!(String::from_utf8_lossy(&diff.stdout).contains("+Check free space first."));

    let approve = run_bin(&args(&["skills", "approve", &id1, "--config", &cfg])).await;
    assert!(approve.status.success());
    assert!(String::from_utf8_lossy(&approve.stdout).contains("version=1"));
    let list = run_bin(&args(&["skills", "list", "--config", &cfg])).await;
    let list_text = String::from_utf8_lossy(&list.stdout);
    assert!(list_text.contains("disk-check"), "{list_text}");
    assert!(list_text.contains("active"), "{list_text}");

    let propose2 = run_bin(&args(&[
        "skills",
        "propose",
        "disk-check",
        "--body",
        "# Disk check\nCheck free space and SMART status.\n",
        "--config",
        &cfg,
    ]))
    .await;
    let text2 = String::from_utf8_lossy(&propose2.stdout);
    let id2 = text2
        .lines()
        .find_map(|line| line.strip_prefix("pending_id="))
        .expect("second pending id")
        .to_string();
    let approve2 = run_bin(&args(&["skills", "approve", &id2, "--config", &cfg])).await;
    assert!(approve2.status.success());
    assert!(String::from_utf8_lossy(&approve2.stdout).contains("version=2"));

    let rollback = run_bin(&args(&[
        "skills",
        "rollback",
        "disk-check",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(rollback.status.success());
    assert!(String::from_utf8_lossy(&rollback.stdout).contains("version=1"));
    let skill = fs::read_to_string(fx.data_dir.join("skills/disk-check/SKILL.md")).unwrap();
    assert!(skill.contains("Check free space first"));
    assert!(!skill.contains("SMART"));
}

#[tokio::test(flavor = "current_thread")]
async fn import_hermes_dry_run_does_not_modify_source_and_apply_rollback_work() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let server = TestServer::start(|_| MockResponse::json(200, b"{}".to_vec())).await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);
    let cfg = fx.config.display().to_string();

    let source = fx.root.join("hermes-home");
    write_file(
        &source.join("MEMORY.md"),
        "# Memory\nUser likes terse replies.\n",
    );
    write_file(&source.join("USER.md"), "# User\nName: Ada\n");
    write_file(
        &source.join("skills/ops/restart/SKILL.md"),
        "---\nname: restart\ndescription: Restart a service\n---\nSteps.\n",
    );
    write_file(&source.join(".env"), "OPENAI_API_KEY=secret-value\n");
    let before_memory = fs::read(source.join("MEMORY.md")).unwrap();
    let before_skill = fs::read(source.join("skills/ops/restart/SKILL.md")).unwrap();

    let dry = run_bin(&args(&[
        "import-hermes",
        "--from",
        source.to_str().unwrap(),
        "--dry-run",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_text = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_text.contains("dry-run: no changes made"), "{dry_text}");
    assert!(dry_text.contains("MEMORY.md"), "{dry_text}");
    assert!(dry_text.contains("unsupported: .env"), "{dry_text}");
    assert!(!fx.data_dir.join("imported").exists());
    assert_eq!(fs::read(source.join("MEMORY.md")).unwrap(), before_memory);
    assert_eq!(
        fs::read(source.join("skills/ops/restart/SKILL.md")).unwrap(),
        before_skill
    );
    assert!(source.join(".env").exists());

    let apply = run_bin(&args(&[
        "import-hermes",
        "--from",
        source.to_str().unwrap(),
        "--apply",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(apply.status.success());
    assert!(fx.data_dir.join("imported/MEMORY.md").is_file());
    assert!(fx
        .data_dir
        .join("imported/skills/ops/restart/.inactive")
        .is_file());
    assert!(!fx.data_dir.join("imported/.env").exists());
    assert_eq!(fs::read(source.join("MEMORY.md")).unwrap(), before_memory);

    let rollback = run_bin(&args(&[
        "import-hermes",
        "--from",
        source.to_str().unwrap(),
        "--rollback",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(rollback.status.success());
    assert!(!fx.data_dir.join("imported/MEMORY.md").exists());
    assert_eq!(fs::read(source.join("MEMORY.md")).unwrap(), before_memory);
}

#[tokio::test(flavor = "current_thread")]
async fn probe_once_classifies_healthy_mock_proxmox() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let server = TestServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api2/json/nodes/pve/status") | ("GET", "/api2/json/nodes/pve/resources") => {
            MockResponse::json(200, br#"{"data":{"ok":1}}"#.to_vec())
        }
        _ => MockResponse::json(404, b"{}".to_vec()),
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, true);
    let cfg = fx.config.display().to_string();

    let out = run_bin(&args(&[
        "probe", "--host", "lab", "--once", "--json", "--config", &cfg,
    ]))
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["host_alias"], "lab");
    assert_eq!(value["diagnosis"], "healthy");
    assert_eq!(value["ok"], true);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|req| req
        .header("authorization")
        .is_some_and(|value| value == "PVEAPIToken=root@pam!monitor=secret-uuid")));
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_wires_mock_servers_and_shuts_down_on_sigterm() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let updates = Arc::new(AtomicUsize::new(0));
    let sends = Arc::new(Mutex::new(Vec::<String>::new()));
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let model_calls = Arc::new(AtomicUsize::new(0));
    let updates_h = updates.clone();
    let sends_h = sends.clone();
    let probe_h = probe_calls.clone();
    let model_h = model_calls.clone();
    let server = TestServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/botTEST-TOKEN/getUpdates") => {
            let first = updates_h.fetch_add(1, Ordering::SeqCst) == 0;
            let result = if first {
                vec![json!({
                    "update_id": 100,
                    "message": {
                        "message_id": 100,
                        "from": {"id": 42},
                        "chat": {"id": 77, "type": "private"},
                        "date": 1,
                        "text": "hello daemon"
                    }
                })]
            } else {
                Vec::new()
            };
            MockResponse::json(200, json!({"ok": true, "result": result}).to_string())
        }
        ("POST", "/botTEST-TOKEN/sendMessage") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            sends_h
                .lock()
                .unwrap()
                .push(body["text"].as_str().unwrap_or("").to_string());
            MockResponse::json(
                200,
                json!({"ok": true, "result": {"message_id": 1}}).to_string(),
            )
        }
        ("GET", "/api2/json/nodes/pve/status") | ("GET", "/api2/json/nodes/pve/resources") => {
            probe_h.fetch_add(1, Ordering::SeqCst);
            MockResponse::json(200, br#"{"data":{}}"#.to_vec())
        }
        ("POST", "/v1/chat/completions") => {
            model_h.fetch_add(1, Ordering::SeqCst);
            MockResponse::text(200, "text/event-stream", sse_text("daemon answer"))
        }
        _ => MockResponse::json(404, b"{}".to_vec()),
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, true);
    let cfg = fx.config.display().to_string();

    let mut child = Command::new(env!("CARGO_BIN_EXE_picohermes"))
        .args(["daemon", "--config", &cfg])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    let mut delivered = false;
    for _ in 0..200 {
        if sends
            .lock()
            .unwrap()
            .iter()
            .any(|text| text.contains("daemon answer"))
            && probe_calls.load(Ordering::SeqCst) >= 2
        {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !delivered {
        let _ = child.kill();
        panic!(
            "daemon did not deliver reply/probe: sends={:?} probes={} models={}",
            sends.lock().unwrap(),
            probe_calls.load(Ordering::SeqCst),
            model_calls.load(Ordering::SeqCst)
        );
    }
    assert!(model_calls.load(Ordering::SeqCst) >= 1);

    let status = run_bin(&args(&["status", "--json", "--config", &cfg])).await;
    assert!(status.status.success());
    let status_value: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status_value["running"], true);

    let pid = child.id().to_string();
    let killed = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("kill -TERM");
    assert!(killed.success());
    let mut exit = None;
    for _ in 0..100 {
        if let Some(status) = child.try_wait().unwrap() {
            exit = Some(status);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if exit.is_none() {
        let _ = child.kill();
        panic!("daemon did not exit after SIGTERM");
    }
    assert!(
        exit.unwrap().success(),
        "daemon exit status was not success"
    );

    let snapshot: Value =
        serde_json::from_slice(&fs::read(fx.data_dir.join("status.json")).unwrap()).unwrap();
    assert_eq!(snapshot["running"], false);

    let list = run_bin(&args(&["sessions", "list", "--config", &cfg])).await;
    assert!(list.status.success());
    assert!(String::from_utf8_lossy(&list.stdout).contains("telegram"));
}

#[tokio::test(flavor = "current_thread")]
async fn run_uses_summary_when_history_exceeds_context_window() {
    use pico_store::{RecordKind, Store, TerminalState};

    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests_h = requests.clone();
    let server = TestServer::start(move |req| {
        if req.path.ends_with("/chat/completions") {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            requests_h.lock().unwrap().push(body);
            MockResponse::text(200, "text/event-stream", sse_text("summary answer"))
        } else {
            MockResponse::json(404, b"{}".to_vec())
        }
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    let text = write_config(&fx, &server, false);
    fs::write(
        &fx.config,
        text.replace("context_tokens = 8192", "context_tokens = 4096"),
    )
    .unwrap();

    let cfg = picohermes::config::Config::load(&fx.config).unwrap();
    let paths = picohermes::paths::RuntimePaths::from_config(&cfg);
    {
        let mut store =
            Store::open(&paths.sessions_dir, picohermes::paths::store_config(&cfg)).unwrap();
        for turn in 1..=60u64 {
            let padding = "x".repeat(240);
            store
                .append(
                    "sess-summary",
                    turn,
                    RecordKind::User,
                    json!({"role": "user", "content": format!("history turn {turn} question {padding}")}),
                )
                .unwrap();
            store
                .append(
                    "sess-summary",
                    turn,
                    RecordKind::Assistant,
                    json!({"role": "assistant", "content": format!("history turn {turn} answer {padding}")}),
                )
                .unwrap();
            store
                .commit_turn("sess-summary", turn, TerminalState::Completed)
                .unwrap();
        }
    }

    let cfg_path = fx.config.display().to_string();
    let out = run_bin(&args(&[
        "run",
        "--prompt",
        "Continue the conversation",
        "--session",
        "sess-summary",
        "--config",
        &cfg_path,
    ]))
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("summary answer"), "{stdout}");
    assert!(
        !stdout.contains("notice:"),
        "notices must not pollute stdout: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("summary"),
        "expected summary notice on stderr: {stderr}"
    );

    let captured = requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    let system = captured[0]["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        system.contains("## Summary"),
        "summary missing from system context"
    );
    assert!(
        system.contains("history turn"),
        "summary should mention dropped turns"
    );

    let store = Store::open(&paths.sessions_dir, picohermes::paths::store_config(&cfg)).unwrap();
    let latest = store
        .latest_summary("sess-summary")
        .unwrap()
        .expect("summary record persisted");
    assert_eq!(latest.version, 1);
    assert!(latest.source_seq_start > 0);
    assert!(latest.source_seq_end >= latest.source_seq_start);
    assert!(!latest.text.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn run_write_file_is_denied_without_approve_writes_flag() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_h = calls.clone();
    let second_body = Arc::new(Mutex::new(String::new()));
    let second_h = second_body.clone();
    let write_args = json!({"path": "denied.txt", "content": "should not exist\n"}).to_string();
    let server = TestServer::start(move |req| {
        if !req.path.ends_with("/chat/completions") {
            return MockResponse::json(404, b"{}".to_vec());
        }
        if calls_h.fetch_add(1, Ordering::SeqCst) == 1 {
            *second_h.lock().unwrap() = String::from_utf8_lossy(&req.body).to_string();
        }
        let body = if calls_h.load(Ordering::SeqCst) == 1 {
            sse(&[
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_write_1", "type": "function", "function": {"name": "write_file", "arguments": write_args}}]}}]}),
                json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            ])
        } else {
            sse_text("write denied answer")
        };
        MockResponse::text(200, "text/event-stream", body)
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);
    let cfg = fx.config.display().to_string();

    let out = run_bin(&args(&[
        "run",
        "--prompt",
        "Write denied.txt",
        "--session",
        "sess-write-deny",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!fx.workspace.join("denied.txt").exists());
    let body = second_body.lock().unwrap().clone();
    assert!(body.contains("denied:"), "{body}");
    assert!(body.contains("approve-writes"), "{body}");
}

#[tokio::test(flavor = "current_thread")]
async fn run_approve_writes_allows_write_in_one_shot() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_h = calls.clone();
    let second_body = Arc::new(Mutex::new(String::new()));
    let second_h = second_body.clone();
    let write_args = json!({"path": "allowed.txt", "content": "approved write\n"}).to_string();
    let server = TestServer::start(move |req| {
        if !req.path.ends_with("/chat/completions") {
            return MockResponse::json(404, b"{}".to_vec());
        }
        if calls_h.fetch_add(1, Ordering::SeqCst) == 1 {
            *second_h.lock().unwrap() = String::from_utf8_lossy(&req.body).to_string();
        }
        let body = if calls_h.load(Ordering::SeqCst) == 1 {
            sse(&[
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_write_2", "type": "function", "function": {"name": "write_file", "arguments": write_args}}]}}]}),
                json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            ])
        } else {
            sse_text("write allowed answer")
        };
        MockResponse::text(200, "text/event-stream", body)
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);
    let cfg = fx.config.display().to_string();

    let out = run_bin(&args(&[
        "run",
        "--prompt",
        "Write allowed.txt",
        "--session",
        "sess-write-allow",
        "--approve-writes",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(fx.workspace.join("allowed.txt")).unwrap(),
        "approved write\n"
    );
    let body = second_body.lock().unwrap().clone();
    assert!(body.contains("bytes_written"), "{body}");
}

#[tokio::test(flavor = "current_thread")]
async fn tasks_run_executes_real_turn_and_records_checkpoint_with_force() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let bodies_h = bodies.clone();
    let server = TestServer::start(move |req| {
        if req.path.ends_with("/chat/completions") {
            bodies_h
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&req.body).to_string());
            MockResponse::text(
                200,
                "text/event-stream",
                sse_text("Task completed summary."),
            )
        } else {
            MockResponse::json(404, b"{}".to_vec())
        }
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);
    let cfg = fx.config.display().to_string();

    let add = run_bin(&args(&[
        "tasks",
        "add",
        "Write the report",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        add.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_out = String::from_utf8_lossy(&add.stdout).to_string();
    let id = add_out
        .trim()
        .strip_prefix("added ")
        .unwrap_or_else(|| panic!("unexpected add output: {add_out}"))
        .to_string();

    let run = run_bin(&args(&["tasks", "run", &id, "--config", &cfg])).await;
    assert!(
        run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(String::from_utf8_lossy(&run.stdout).contains("Task completed summary."));
    assert!(
        bodies.lock().unwrap()[0].contains("Write the report"),
        "prompt should carry the task title"
    );

    let show = run_bin(&args(&["tasks", "show", &id, "--config", &cfg])).await;
    assert!(show.status.success());
    let task: Value = serde_json::from_str(&String::from_utf8_lossy(&show.stdout)).unwrap();
    assert_eq!(task["status"], "done");
    assert_eq!(task["attempts"], 1);
    assert_eq!(task["checkpoint"], "Task completed summary.");

    let sessions = run_bin(&args(&["sessions", "list", "--config", &cfg])).await;
    assert!(sessions.status.success());
    assert!(
        String::from_utf8_lossy(&sessions.stdout).contains(&format!("task-{id}")),
        "task turn should persist session task-<id>"
    );

    // Terminal tasks are refused without --force.
    let again = run_bin(&args(&["tasks", "run", &id, "--config", &cfg])).await;
    assert!(!again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("--force"),
        "stderr: {}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert_eq!(bodies.lock().unwrap().len(), 1);

    // --force reruns a Done task and increments attempts.
    let forced = run_bin(&args(&["tasks", "run", &id, "--force", "--config", &cfg])).await;
    assert!(
        forced.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let show = run_bin(&args(&["tasks", "show", &id, "--config", &cfg])).await;
    let task: Value = serde_json::from_str(&String::from_utf8_lossy(&show.stdout)).unwrap();
    assert_eq!(task["status"], "done");
    assert_eq!(task["attempts"], 2);
    assert_eq!(bodies.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn tasks_run_failure_marks_failed_with_error_checkpoint() {
    let tmp = TempDir::new().unwrap();
    let fx = fixture(tmp);
    let server = TestServer::start(|req| {
        if req.path.ends_with("/chat/completions") {
            MockResponse::json(401, br#"{"error":{"message":"bad key"}}"#.to_vec())
        } else {
            MockResponse::json(404, b"{}".to_vec())
        }
    })
    .await;
    write_file(&fx.ca_file, server.pem());
    write_config(&fx, &server, false);
    let cfg = fx.config.display().to_string();

    let add = run_bin(&args(&[
        "tasks",
        "add",
        "Will fail cleanly",
        "--config",
        &cfg,
    ]))
    .await;
    assert!(
        add.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let id = String::from_utf8_lossy(&add.stdout)
        .trim()
        .strip_prefix("added ")
        .unwrap()
        .to_string();

    let run = run_bin(&args(&["tasks", "run", &id, "--config", &cfg])).await;
    assert!(!run.status.success());
    assert!(
        !String::from_utf8_lossy(&run.stderr).is_empty(),
        "failure should print an error"
    );

    let show = run_bin(&args(&["tasks", "show", &id, "--config", &cfg])).await;
    let task: Value = serde_json::from_str(&String::from_utf8_lossy(&show.stdout)).unwrap();
    assert_eq!(task["status"], "failed");
    assert_eq!(task["attempts"], 1);
    let checkpoint = task["checkpoint"].as_str().unwrap_or("");
    assert!(
        checkpoint.contains("upstream")
            || checkpoint.contains("HTTP 401")
            || checkpoint.contains("error"),
        "checkpoint: {checkpoint}"
    );
    // Failed tasks also require --force.
    let again = run_bin(&args(&["tasks", "run", &id, "--config", &cfg])).await;
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("--force"));
}
