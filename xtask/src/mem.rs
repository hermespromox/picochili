//! `xtask mem`: measure the release `picochili` binary inside a fresh 32 MiB
//! cgroup v2 group against in-process mock OpenAI-compatible and Telegram TLS
//! servers. Host-only; every reported number comes from a real run.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::cgroup;
use crate::mock::{MockResponse, Request, TestServer};

pub const CGROUP_MAX_BYTES: u64 = 33_554_432;
pub const IDLE_RSS_GATE_KIB: u64 = 10 * 1024;
const CGROUP_BASE: &str = "/sys/fs/cgroup";
const DAEMON_SAMPLE_COUNT: usize = 20;
const DAEMON_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
struct FinalMetrics {
    peak_bytes: Option<u64>,
    current_bytes: Option<u64>,
    swap_current_bytes: Option<u64>,
    swap_peak_bytes: Option<u64>,
    oom: Option<u64>,
    oom_kill: Option<u64>,
}

fn read_events(cgroup_path: &Path, missing: &mut BTreeSet<String>) -> (Option<u64>, Option<u64>) {
    let path = cgroup_path.join("memory.events");
    match fs::read_to_string(&path) {
        Ok(raw) => match cgroup::parse_kv(&raw) {
            Ok(map) => {
                let oom = map.get("oom").copied();
                let oom_kill = map.get("oom_kill").copied();
                if oom.is_none() {
                    missing.insert(format!(
                        "memory.events.oom: key missing in {}",
                        path.display()
                    ));
                }
                if oom_kill.is_none() {
                    missing.insert(format!(
                        "memory.events.oom_kill: key missing in {}",
                        path.display()
                    ));
                }
                (oom, oom_kill)
            }
            Err(e) => {
                missing.insert(format!("memory.events: {e} in {}", path.display()));
                (None, None)
            }
        },
        Err(e) => {
            missing.insert(format!("memory.events: {}: {e}", path.display()));
            (None, None)
        }
    }
}

fn read_final_metrics(cgroup_path: &Path, missing: &mut BTreeSet<String>) -> FinalMetrics {
    let peak_bytes = cgroup::read_u64_metric(
        &cgroup_path.join("memory.peak"),
        "memory.peak",
        true,
        missing,
    );
    let current_bytes = cgroup::read_u64_metric(
        &cgroup_path.join("memory.current"),
        "memory.current",
        true,
        missing,
    );
    let swap_current_bytes = cgroup::read_u64_metric(
        &cgroup_path.join("memory.swap.current"),
        "memory.swap.current",
        true,
        missing,
    );
    let swap_peak_bytes = cgroup::read_u64_metric(
        &cgroup_path.join("memory.swap.peak"),
        "memory.swap.peak",
        false,
        missing,
    );
    let (oom, oom_kill) = read_events(cgroup_path, missing);
    FinalMetrics {
        peak_bytes,
        current_bytes,
        swap_current_bytes,
        swap_peak_bytes,
        oom,
        oom_kill,
    }
}

fn read_vmrss(pid: u32) -> Result<Option<u64>, String> {
    let path = format!("/proc/{pid}/status");
    let raw = fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    Ok(cgroup::parse_vmrss_kb(&raw))
}

fn median(values: &[u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    if n % 2 == 1 {
        Some(sorted[n / 2])
    } else {
        Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2)
    }
}

fn read_child_output(child: &mut Child) -> (String, String) {
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut handle) = child.stdout.take() {
        let _ = handle.read_to_string(&mut stdout);
    }
    if let Some(mut handle) = child.stderr.take() {
        let _ = handle.read_to_string(&mut stderr);
    }
    (stdout, stderr)
}

struct RunOutcome {
    available: bool,
    cgroup_error: Option<String>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    success: bool,
    stdout: String,
    stderr: String,
    duration_ms: u64,
    metrics: FinalMetrics,
    missing: Vec<String>,
    cleanup_error: Option<String>,
}

fn measure_run(binary: &str, args: &[String]) -> RunOutcome {
    let mut missing = BTreeSet::new();
    let name = format!("picochili-mem-run-{}", cgroup::unique_suffix());
    let group = match cgroup::create_group(Path::new(CGROUP_BASE), CGROUP_MAX_BYTES, 0, &name) {
        Ok(g) => g,
        Err(e) => {
            // Honest fallback: run unconstrained, label numbers non-cgroup.
            missing.insert(format!("cgroup unavailable: {e}"));
            let start = Instant::now();
            let output = Command::new(binary)
                .args(args)
                .stdin(Stdio::null())
                .output();
            let duration_ms = start.elapsed().as_millis() as u64;
            return match output {
                Ok(out) => RunOutcome {
                    available: false,
                    cgroup_error: Some(e),
                    exit_code: out.status.code(),
                    signal: out.status.signal(),
                    success: out.status.success(),
                    stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                    stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                    duration_ms,
                    metrics: FinalMetrics::default(),
                    missing: missing.into_iter().collect(),
                    cleanup_error: None,
                },
                Err(err) => {
                    missing.insert(format!("spawn unconstrained run: {err}"));
                    RunOutcome {
                        available: false,
                        cgroup_error: Some(e),
                        exit_code: None,
                        signal: None,
                        success: false,
                        stdout: String::new(),
                        stderr: String::new(),
                        duration_ms,
                        metrics: FinalMetrics::default(),
                        missing: missing.into_iter().collect(),
                        cleanup_error: None,
                    }
                }
            };
        }
    };

    let mut command = vec![binary.to_string()];
    command.extend(args.iter().cloned());
    let sock = cgroup::socket_path();
    let (mut child, _pid) = match cgroup::spawn_in_cgroup_piped(&group, &command, &sock) {
        Ok(v) => v,
        Err(e) => {
            missing.insert(format!("spawn run in cgroup: {e}"));
            let (removed, cleanup) = cgroup::remove_group(&group);
            if !removed || cleanup.is_some() {
                missing.insert(format!("cgroup cleanup failed: {cleanup:?}"));
            }
            return RunOutcome {
                available: true,
                cgroup_error: None,
                exit_code: None,
                signal: None,
                success: false,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                metrics: FinalMetrics::default(),
                missing: missing.into_iter().collect(),
                cleanup_error: cleanup,
            };
        }
    };

    let start = Instant::now();
    let mut status: Option<ExitStatus> = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                status = Some(st);
                break;
            }
            Ok(None) => {}
            Err(e) => {
                missing.insert(format!("waitpid run: {e}"));
                break;
            }
        }
        if start.elapsed() > Duration::from_secs(60) {
            missing.insert("run --prompt timed out after 60s".to_string());
            let _ = child.kill();
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        if let Ok(st) = child.wait() {
            status = Some(st);
        }
    }
    let duration_ms = start.elapsed().as_millis() as u64;
    let (stdout, stderr) = read_child_output(&mut child);
    let metrics = read_final_metrics(&group, &mut missing);
    let (removed, cleanup_error) = cgroup::remove_group(&group);
    if !removed || cleanup_error.is_some() {
        missing.insert(format!("cgroup cleanup failed: {cleanup_error:?}"));
    }

    RunOutcome {
        available: true,
        cgroup_error: None,
        exit_code: status.and_then(|s| s.code()),
        signal: status.and_then(|s| s.signal()),
        success: status.is_some_and(|s| s.success()),
        stdout,
        stderr,
        duration_ms,
        metrics,
        missing: missing.into_iter().collect(),
        cleanup_error,
    }
}

#[derive(Debug, Clone)]
struct DaemonSample {
    elapsed_ms: u64,
    rss_kb: Option<u64>,
    memory_current_bytes: Option<u64>,
}

struct DaemonOutcome {
    available: bool,
    cgroup_error: Option<String>,
    startup_wait_ms: u64,
    early_exit: bool,
    samples: Vec<DaemonSample>,
    rss_median: Option<u64>,
    rss_max: Option<u64>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    graceful: bool,
    stdout: String,
    stderr: String,
    duration_ms: u64,
    metrics: FinalMetrics,
    missing: Vec<String>,
    cleanup_error: Option<String>,
}

fn measure_daemon(binary: &str, args: &[String], status_path: &Path) -> DaemonOutcome {
    let mut missing = BTreeSet::new();
    let name = format!("picochili-mem-daemon-{}", cgroup::unique_suffix());
    let group = match cgroup::create_group(Path::new(CGROUP_BASE), CGROUP_MAX_BYTES, 0, &name) {
        Ok(g) => g,
        Err(e) => {
            missing.insert(format!("cgroup unavailable: {e}"));
            // Honest fallback: run unconstrained and sample only /proc RSS.
            let start = Instant::now();
            let mut child = match Command::new(binary)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(c) => c,
                Err(err) => {
                    missing.insert(format!("spawn unconstrained daemon: {err}"));
                    return DaemonOutcome {
                        available: false,
                        cgroup_error: Some(e),
                        startup_wait_ms: 0,
                        early_exit: true,
                        samples: Vec::new(),
                        rss_median: None,
                        rss_max: None,
                        exit_code: None,
                        signal: None,
                        graceful: false,
                        stdout: String::new(),
                        stderr: String::new(),
                        duration_ms: 0,
                        metrics: FinalMetrics::default(),
                        missing: missing.into_iter().collect(),
                        cleanup_error: None,
                    };
                }
            };
            let pid = child.id();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !status_path.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            let startup_wait_ms = start.elapsed().as_millis() as u64;
            let mut samples = Vec::new();
            let mut early_exit = false;
            for _ in 0..DAEMON_SAMPLE_COUNT {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    early_exit = true;
                    break;
                }
                let rss = match read_vmrss(pid) {
                    Ok(v) => v,
                    Err(err) => {
                        missing.insert(format!("non-cgroup daemon VmRSS: {err}"));
                        None
                    }
                };
                samples.push(DaemonSample {
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    rss_kb: rss,
                    memory_current_bytes: None,
                });
                thread::sleep(DAEMON_SAMPLE_INTERVAL);
            }
            let _ = Command::new("kill")
                .arg("-TERM")
                .arg(pid.to_string())
                .status();
            let mut status = None;
            let term_deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        status = Some(st);
                        break;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        missing.insert(format!("waitpid non-cgroup daemon: {err}"));
                        break;
                    }
                }
                if Instant::now() >= term_deadline {
                    let _ = child.kill();
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if status.is_none() {
                status = child.wait().ok();
            }
            let duration_ms = start.elapsed().as_millis() as u64;
            let (stdout, stderr) = read_child_output(&mut child);
            let rss_values: Vec<u64> = samples.iter().filter_map(|s| s.rss_kb).collect();
            return DaemonOutcome {
                available: false,
                cgroup_error: Some(e),
                startup_wait_ms,
                early_exit,
                rss_median: median(&rss_values),
                rss_max: rss_values.iter().copied().max(),
                exit_code: status.and_then(|s| s.code()),
                signal: status.and_then(|s| s.signal()),
                graceful: status.is_some_and(|s| s.success()) && !early_exit,
                stdout,
                stderr,
                duration_ms,
                metrics: FinalMetrics::default(),
                samples,
                missing: missing.into_iter().collect(),
                cleanup_error: None,
            };
        }
    };

    let mut command = vec![binary.to_string()];
    command.extend(args.iter().cloned());
    let sock = cgroup::socket_path();
    let (mut child, pid) = match cgroup::spawn_in_cgroup_piped(&group, &command, &sock) {
        Ok(v) => v,
        Err(e) => {
            missing.insert(format!("spawn daemon in cgroup: {e}"));
            let (removed, cleanup) = cgroup::remove_group(&group);
            if !removed || cleanup.is_some() {
                missing.insert(format!("cgroup cleanup failed: {cleanup:?}"));
            }
            return DaemonOutcome {
                available: true,
                cgroup_error: None,
                startup_wait_ms: 0,
                early_exit: true,
                samples: Vec::new(),
                rss_median: None,
                rss_max: None,
                exit_code: None,
                signal: None,
                graceful: false,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                metrics: FinalMetrics::default(),
                missing: missing.into_iter().collect(),
                cleanup_error: cleanup,
            };
        }
    };

    let start = Instant::now();
    let mut early_exit = false;
    let startup_deadline = Instant::now() + Duration::from_secs(5);
    while !status_path.exists() && Instant::now() < startup_deadline {
        match child.try_wait() {
            Ok(Some(_)) => {
                early_exit = true;
                break;
            }
            Ok(None) => {}
            Err(e) => {
                missing.insert(format!("waitpid daemon startup: {e}"));
                break;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let startup_wait_ms = start.elapsed().as_millis() as u64;

    let mut samples: Vec<DaemonSample> = Vec::new();
    if !early_exit {
        for _ in 0..DAEMON_SAMPLE_COUNT {
            match child.try_wait() {
                Ok(Some(_)) => {
                    early_exit = true;
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    missing.insert(format!("waitpid daemon sample: {e}"));
                    break;
                }
            }
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let rss_kb = match read_vmrss(pid) {
                Ok(Some(v)) => Some(v),
                Ok(None) => {
                    missing.insert(format!("proc_status.VmRSS: missing in /proc/{pid}/status"));
                    None
                }
                Err(err) => {
                    // A race with natural exit is not a missing metric.
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        early_exit = true;
                        break;
                    }
                    missing.insert(format!("proc_status.VmRSS: {err}"));
                    None
                }
            };
            let memory_current_bytes = cgroup::read_u64_metric(
                &group.join("memory.current"),
                "daemon.memory.current",
                true,
                &mut missing,
            );
            samples.push(DaemonSample {
                elapsed_ms,
                rss_kb,
                memory_current_bytes,
            });
            thread::sleep(DAEMON_SAMPLE_INTERVAL);
        }
    }

    let mut status: Option<ExitStatus> = match child.try_wait() {
        Ok(Some(st)) => Some(st),
        Ok(None) => None,
        Err(e) => {
            missing.insert(format!("waitpid daemon pre-term: {e}"));
            None
        }
    };
    let mut term_sent = false;
    let mut graceful = false;
    if status.is_none() {
        let kill = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status();
        term_sent = true;
        match kill {
            Ok(st) if st.success() => {}
            Ok(st) => {
                missing.insert(format!("kill -TERM {pid} exited with {st}"));
            }
            Err(e) => {
                missing.insert(format!("kill -TERM {pid}: {e}"));
            }
        }
        let term_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait() {
                Ok(Some(st)) => {
                    status = Some(st);
                    graceful = st.success();
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    missing.insert(format!("waitpid daemon post-term: {e}"));
                    break;
                }
            }
            if Instant::now() >= term_deadline {
                missing.insert("daemon did not exit within 10s of SIGTERM; killed".to_string());
                let _ = child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    if status.is_none() {
        if let Ok(st) = child.wait() {
            status = Some(st);
        }
    }
    if early_exit {
        graceful = false;
    }
    let duration_ms = start.elapsed().as_millis() as u64;
    let (stdout, stderr) = read_child_output(&mut child);
    let metrics = read_final_metrics(&group, &mut missing);
    let (removed, cleanup_error) = cgroup::remove_group(&group);
    if !removed || cleanup_error.is_some() {
        missing.insert(format!("cgroup cleanup failed: {cleanup_error:?}"));
    }

    let rss_values: Vec<u64> = samples.iter().filter_map(|s| s.rss_kb).collect();
    if rss_values.is_empty() && !early_exit {
        missing.insert("daemon VmRSS: no samples collected".to_string());
    }
    let rss_median = median(&rss_values);
    let rss_max = rss_values.iter().copied().max();

    DaemonOutcome {
        available: true,
        cgroup_error: None,
        startup_wait_ms,
        early_exit,
        samples,
        rss_median,
        rss_max,
        exit_code: status.and_then(|s| s.code()),
        signal: status.and_then(|s| s.signal()),
        graceful: graceful && term_sent,
        stdout,
        stderr,
        duration_ms,
        metrics,
        missing: missing.into_iter().collect(),
        cleanup_error,
    }
}

fn text_sse(text: &str) -> Vec<u8> {
    let events = [
        json!({"choices": [{"delta": {"content": text}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    ];
    let mut out = String::new();
    for event in events {
        out.push_str("data: ");
        out.push_str(&serde_json::to_string(&event).expect("encode sse event"));
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

fn tool_call_sse() -> Vec<u8> {
    let events = [
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "status", "arguments": ""}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{}"}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ];
    let mut out = String::new();
    for event in events {
        out.push_str("data: ");
        out.push_str(&serde_json::to_string(&event).expect("encode sse event"));
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

fn openai_handler(req: &Request) -> MockResponse {
    if req.method == "POST" && req.path.ends_with("/chat/completions") {
        let body = String::from_utf8_lossy(&req.body);
        // Optional tool_call variant: a prompt containing `use_tool` triggers a
        // status tool call; the follow-up request carrying a `tool` role gets a
        // final text answer. The measured `hello` prompt takes the text path.
        let sse_body = if body.contains("use_tool") && !body.contains("\"role\":\"tool\"") {
            tool_call_sse()
        } else {
            text_sse("Hello from the mock.")
        };
        MockResponse::sse(sse_body)
    } else {
        MockResponse::json(404, b"{}".to_vec())
    }
}

fn telegram_handler(state: Arc<AtomicBool>, req: &Request) -> MockResponse {
    if req.method != "POST" {
        return MockResponse::json(404, b"{}".to_vec());
    }
    if req.path.ends_with("/getUpdates") {
        let first = !state.swap(true, Ordering::SeqCst);
        let result = if first {
            json!({
                "ok": true,
                "result": [{
                    "update_id": 1,
                    "message": {
                        "message_id": 1,
                        "date": 0,
                        "chat": {"id": 77, "type": "private"},
                        "from": {"id": 42},
                        "text": "/status"
                    }
                }]
            })
        } else {
            json!({"ok": true, "result": []})
        };
        MockResponse::json(200, serde_json::to_vec(&result).expect("encode telegram"))
    } else if req.path.ends_with("/sendMessage") {
        let result = json!({
            "ok": true,
            "result": {
                "message_id": 1,
                "chat": {"id": 77, "type": "private"},
                "date": 0,
                "text": "accepted"
            }
        });
        MockResponse::json(200, serde_json::to_vec(&result).expect("encode telegram"))
    } else {
        MockResponse::json(404, b"{}".to_vec())
    }
}

fn target_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap_or(Path::new("."))
        .join("target")
}

fn ensure_binary(missing: &mut BTreeSet<String>) -> Option<PathBuf> {
    let binary = target_dir().join("release").join("picochili");
    if binary.is_file() {
        return Some(binary);
    }
    println!(
        "xtask mem: {} missing; running cargo build --release --locked --bin picochili",
        binary.display()
    );
    let build = Command::new("cargo")
        .args(["build", "--release", "--locked", "--bin", "picochili"])
        .status();
    match build {
        Ok(st) if st.success() && binary.is_file() => Some(binary),
        Ok(st) => {
            missing.insert(format!(
                "release binary missing and cargo build exited with {st}"
            ));
            None
        }
        Err(e) => {
            missing.insert(format!(
                "release binary missing and cargo build failed: {e}"
            ));
            None
        }
    }
}

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    status_path: PathBuf,
}

fn create_fixture(
    openai_url: &str,
    openai_pem: &str,
    telegram_url: &str,
    telegram_pem: &str,
    missing: &mut BTreeSet<String>,
) -> Option<Fixture> {
    let root = std::env::temp_dir().join(format!("picochili-mem-{}", cgroup::unique_suffix()));
    let data_dir = root.join("data");
    let workspace = root.join("workspace");
    let ca_provider = root.join("ca-openai.pem");
    let ca_telegram = root.join("ca-telegram.pem");
    let key_file = root.join("provider-key");
    let token_file = root.join("telegram-token");
    let config = root.join("config.toml");
    let setup = (|| -> Result<(), String> {
        fs::create_dir_all(&data_dir).map_err(|e| format!("create {}: {e}", data_dir.display()))?;
        fs::create_dir_all(&workspace)
            .map_err(|e| format!("create {}: {e}", workspace.display()))?;
        fs::write(&ca_provider, openai_pem).map_err(|e| format!("write CA: {e}"))?;
        fs::write(&ca_telegram, telegram_pem).map_err(|e| format!("write CA: {e}"))?;
        fs::write(&key_file, "test-key\n").map_err(|e| format!("write key: {e}"))?;
        fs::write(&token_file, "TEST-TOKEN\n").map_err(|e| format!("write token: {e}"))?;
        let text = format!(
            r#"schema_version = 1
data_dir = "{data}"
workspace = "{workspace}"

[provider]
kind = "openai-compatible"
base_url = "{openai_url}"
model = "test-model"
key_file = "{key_file}"
context_tokens = 8192
reserve_output_tokens = 1024
ca_file = "{ca_provider}"

[telegram]
token_file = "{token_file}"
owner_id = 42
chat_id = 77
base_url = "{telegram_url}"
ca_file = "{ca_telegram}"

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
            data = data_dir.display(),
            workspace = workspace.display(),
            openai_url = openai_url,
            key_file = key_file.display(),
            ca_provider = ca_provider.display(),
            token_file = token_file.display(),
            telegram_url = telegram_url,
            ca_telegram = ca_telegram.display(),
        );
        fs::write(&config, text).map_err(|e| format!("write config: {e}"))?;
        Ok(())
    })();
    if let Err(e) = setup {
        missing.insert(format!("fixture setup: {e}"));
        let _ = fs::remove_dir_all(&root);
        return None;
    }
    let status_path = data_dir.join("status.json");
    Some(Fixture {
        root,
        config,
        status_path,
    })
}

fn date_utc() -> String {
    Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

#[allow(clippy::too_many_arguments)]
fn write_report(
    root: &Path,
    report: &Value,
    invocation: &str,
    verdict_line: &str,
) -> Result<PathBuf, String> {
    let path = root
        .join("docs")
        .join("reports")
        .join("memory-reference-host.md");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let host = &report["host"];
    let kernel = host["kernel"].as_str().unwrap_or("unknown");
    let machine = host["machine"].as_str().unwrap_or("unknown");
    let cpus = host["logical_cpus"].as_u64().unwrap_or(0);
    let mem_kb = host["mem_total_kb"].as_u64().unwrap_or(0);
    let raw_json = serde_json::to_string_pretty(report).map_err(|e| e.to_string())?;
    let content = format!(
        "# Memory measurement report — reference host\n\n\
- Date: {date}\n\
- Workspace: a local checkout of the repository\n\
- Tool: `xtask mem` (host-only harness; release `picochili` binary)\n\n\
## Exact command\n\n\
```sh\n\
{invocation}\n\
```\n\n\
## Environment\n\n\
Reference Linux host, 4 vCPU, 32 GiB RAM. Observed by the harness: kernel `{kernel}`, \
machine `{machine}`, logical CPUs {cpus}, host `MemTotal` {mem_kb} kB (~{gib} GiB). \
This is the host/container environment, not the 95 MiB reference VM and not physical target hardware.\n\n\
## Measurement scope\n\n\
Measured for the release `picochili` binary, each workload in a fresh cgroup v2 group \
(`memory.max = 33554432` bytes, `memory.swap.max = 0`), against local in-process mock \
OpenAI-compatible and Telegram Bot API TLS servers:\n\n\
1. `run --prompt \"hello\"` one-shot — peak is the cgroup `memory.peak` read before group removal.\n\
2. Long-lived `daemon --config ...` — `VmRSS` sampled from `/proc/<pid>/status` and cgroup \
`memory.current` every second for ~20 s (20 samples), then graceful `SIGTERM` and final \
cgroup `memory.peak` / `memory.events`.\n\n\
Measured for `run` one-shot and daemon idle only: **no 95 MiB reference VM, no 5-minute idle \
window, no 7-day soak, no Proxmox hosts configured**.\n\n\
## Raw JSON\n\n\
```json\n\
{raw}\n\
```\n\n\
## Verdict\n\n\
{verdict}\n",
        date = date_utc(),
        invocation = invocation,
        kernel = kernel,
        machine = machine,
        cpus = cpus,
        mem_kb = mem_kb,
        gib = mem_kb / 1024 / 1024,
        raw = raw_json,
        verdict = verdict_line,
    );
    fs::write(&path, content).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path)
}

pub fn run_mem(invocation: &str) -> (i32, Value) {
    let mut missing: BTreeSet<String> = BTreeSet::new();
    let host = cgroup::host_info();

    let Some(binary) = ensure_binary(&mut missing) else {
        let report = json!({
            "tool": "xtask-mem",
            "schema_version": 1,
            "host": host,
            "binary_size_bytes": Value::Null,
            "run_peak_bytes": Value::Null,
            "daemon_idle_rss_kib": {"median": Value::Null, "max": Value::Null},
            "daemon_peak_bytes": Value::Null,
            "oom_kill": Value::Null,
            "all_ok": false,
            "missing_metrics": missing.into_iter().collect::<Vec<_>>(),
        });
        return (1, report);
    };
    let binary_str = binary.to_string_lossy().into_owned();
    let binary_size_bytes = fs::metadata(&binary).map(|m| m.len()).ok();
    if binary_size_bytes.is_none() {
        missing.insert(format!("binary metadata: {}", binary.display()));
    }

    let openai_server = TestServer::start(openai_handler);
    let telegram_state = Arc::new(AtomicBool::new(false));
    let telegram_server =
        TestServer::start(move |req| telegram_handler(telegram_state.clone(), req));
    let (openai_server, telegram_server) = match (openai_server, telegram_server) {
        (Ok(o), Ok(t)) => (o, t),
        (o, t) => {
            if let Err(e) = o {
                missing.insert(format!("mock OpenAI server: {e}"));
            }
            if let Err(e) = t {
                missing.insert(format!("mock Telegram server: {e}"));
            }
            let report = json!({
                "tool": "xtask-mem",
                "schema_version": 1,
                "host": host,
                "binary_size_bytes": binary_size_bytes,
                "run_peak_bytes": Value::Null,
                "daemon_idle_rss_kib": {"median": Value::Null, "max": Value::Null},
                "daemon_peak_bytes": Value::Null,
                "oom_kill": Value::Null,
                "all_ok": false,
                "missing_metrics": missing.into_iter().collect::<Vec<_>>(),
            });
            return (1, report);
        }
    };

    let fixture = match create_fixture(
        &openai_server.url("/v1"),
        openai_server.pem(),
        &telegram_server.url(""),
        telegram_server.pem(),
        &mut missing,
    ) {
        Some(f) => f,
        None => {
            let report = json!({
                "tool": "xtask-mem",
                "schema_version": 1,
                "host": host,
                "binary_size_bytes": binary_size_bytes,
                "run_peak_bytes": Value::Null,
                "daemon_idle_rss_kib": {"median": Value::Null, "max": Value::Null},
                "daemon_peak_bytes": Value::Null,
                "oom_kill": Value::Null,
                "all_ok": false,
                "missing_metrics": missing.into_iter().collect::<Vec<_>>(),
            });
            return (1, report);
        }
    };
    let config_arg = fixture.config.to_string_lossy().into_owned();

    let run_args = vec![
        "run".to_string(),
        "--prompt".to_string(),
        "hello".to_string(),
        "--session".to_string(),
        "mem-one-shot".to_string(),
        "--config".to_string(),
        config_arg.clone(),
    ];
    let run = measure_run(&binary_str, &run_args);
    for m in &run.missing {
        missing.insert(format!("run: {m}"));
    }

    let daemon_args = vec![
        "daemon".to_string(),
        "--config".to_string(),
        config_arg.clone(),
    ];
    let daemon = measure_daemon(&binary_str, &daemon_args, &fixture.status_path);
    for m in &daemon.missing {
        missing.insert(format!("daemon: {m}"));
    }

    let run_peak_bytes = run.metrics.peak_bytes;
    let daemon_peak_bytes = daemon.metrics.peak_bytes;
    let run_oom = run.metrics.oom.unwrap_or(0);
    let run_oom_kill = run.metrics.oom_kill.unwrap_or(0);
    let daemon_oom = daemon.metrics.oom.unwrap_or(0);
    let daemon_oom_kill = daemon.metrics.oom_kill.unwrap_or(0);
    let oom_kill_count = run_oom_kill + daemon_oom_kill;
    let oom_kill = oom_kill_count > 0;

    let idle_median = daemon.rss_median;
    let idle_max = daemon.rss_max;
    let idle_gate_pass = matches!(idle_median, Some(v) if v <= IDLE_RSS_GATE_KIB)
        && matches!(idle_max, Some(v) if v <= IDLE_RSS_GATE_KIB);
    let peak_gate_pass = matches!(run_peak_bytes, Some(v) if v <= CGROUP_MAX_BYTES)
        && matches!(daemon_peak_bytes, Some(v) if v <= CGROUP_MAX_BYTES);
    let cgroup_available = run.available && daemon.available && missing.is_empty();
    let all_ok = cgroup_available
        && run.success
        && daemon.graceful
        && !oom_kill
        && idle_gate_pass
        && peak_gate_pass
        && run.metrics.oom_kill.is_some()
        && daemon.metrics.oom_kill.is_some()
        && missing.is_empty();

    let missing_vec: Vec<String> = missing.iter().cloned().collect();
    let report = json!({
        "tool": "xtask-mem",
        "schema_version": 1,
        "host": host,
        "cgroup": {
            "available": run.available && daemon.available,
            "memory_max_bytes": CGROUP_MAX_BYTES,
            "memory_swap_max_bytes": 0,
            "run_error": run.cgroup_error,
            "daemon_error": daemon.cgroup_error,
        },
        "binary": binary_str,
        "binary_size_bytes": binary_size_bytes,
        "run": {
            "command": run_args,
            "exit_code": run.exit_code,
            "signal": run.signal,
            "success": run.success,
            "duration_ms": run.duration_ms,
            "peak_bytes": run_peak_bytes,
            "current_bytes": run.metrics.current_bytes,
            "swap_current_bytes": run.metrics.swap_current_bytes,
            "swap_peak_bytes": run.metrics.swap_peak_bytes,
            "oom": run.metrics.oom,
            "oom_kill": run.metrics.oom_kill,
            "stdout": run.stdout,
            "stderr": run.stderr,
            "cleanup_error": run.cleanup_error,
        },
        "daemon": {
            "command": daemon_args,
            "startup_wait_ms": daemon.startup_wait_ms,
            "sample_interval_ms": 1000,
            "sample_count": daemon.samples.len(),
            "early_exit": daemon.early_exit,
            "samples": daemon.samples.iter().map(|s| json!({
                "elapsed_ms": s.elapsed_ms,
                "rss_kb": s.rss_kb,
                "memory_current_bytes": s.memory_current_bytes,
            })).collect::<Vec<_>>(),
            "idle_rss_kib": {"median": idle_median, "max": idle_max},
            "exit_code": daemon.exit_code,
            "signal": daemon.signal,
            "graceful_shutdown": daemon.graceful,
            "duration_ms": daemon.duration_ms,
            "peak_bytes": daemon_peak_bytes,
            "current_bytes": daemon.metrics.current_bytes,
            "swap_current_bytes": daemon.metrics.swap_current_bytes,
            "swap_peak_bytes": daemon.metrics.swap_peak_bytes,
            "oom": daemon.metrics.oom,
            "oom_kill": daemon.metrics.oom_kill,
            "stdout": daemon.stdout,
            "stderr": daemon.stderr,
            "cleanup_error": daemon.cleanup_error,
        },
        "run_peak_bytes": run_peak_bytes,
        "daemon_idle_rss_kib": {"median": idle_median, "max": idle_max},
        "daemon_peak_bytes": daemon_peak_bytes,
        "oom_kill": oom_kill,
        "oom_kill_count": oom_kill_count,
        "oom_events": {"run": run_oom, "daemon": daemon_oom},
        "gates": {
            "idle_rss_max_kib": IDLE_RSS_GATE_KIB,
            "idle_rss_pass": idle_gate_pass,
            "cgroup_peak_max_bytes": CGROUP_MAX_BYTES,
            "cgroup_peak_pass": peak_gate_pass,
            "oom_pass": run.metrics.oom_kill.is_some() && daemon.metrics.oom_kill.is_some() && !oom_kill,
        },
        "all_ok": all_ok,
        "missing_metrics": missing_vec,
    });

    // One-line honest verdict.
    let verdict = format!(
        "{} — idle RSS median {} KiB / max {} KiB vs ≤10,240 KiB gate ({}); cgroup peak run {} / daemon {} bytes vs ≤33,554,432 gate ({}); OOM kills {}; missing metrics {}; measured for `run` one-shot and daemon idle only (20 s sampling, no 95 MiB VM, no soak).",
        if all_ok { "PASS" } else { "FAIL" },
        idle_median
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        idle_max
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        if idle_gate_pass { "pass" } else { "fail" },
        run_peak_bytes
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        daemon_peak_bytes
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        if peak_gate_pass { "pass" } else { "fail" },
        oom_kill_count,
        missing_vec.len(),
    );

    // Write the report relative to this worktree, then clean up the temp fixture.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let report_result = write_report(&root, &report, invocation, &verdict);
    let _ = fs::remove_dir_all(&fixture.root);
    match report_result {
        Ok(path) => eprintln!("xtask mem: wrote {}", path.display()),
        Err(e) => eprintln!("xtask mem: failed to write report: {e}"),
    }

    (if all_ok { 0 } else { 1 }, report)
}
