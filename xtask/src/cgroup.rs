//! cgroup v2 measurement harness and negative control (host-only).
//!
//! The workload is placed in a fresh cgroup v2 group before exec:
//! the parent spawns `xtask __shim -- <command>`, which connects back over a
//! Unix socket and waits. The parent writes the shim PID to `cgroup.procs`,
//! verifies membership, then releases the shim; the shim calls safe
//! `CommandExt::exec`, so the target inherits the same PID inside the group.
//! No `unsafe` code or `pre_exec` is required.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_CGROUP_BASE: &str = "/sys/fs/cgroup";

pub fn host_info() -> Value {
    let kernel = tool_trim("uname", &["-sr"]);
    let machine = tool_trim("uname", &["-m"]);
    let cpus = thread::available_parallelism().map(|n| n.get()).ok();
    let mem_total_kb = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| parse_meminfo_kb(&s, "MemTotal"));
    json!({
        "kernel": kernel,
        "machine": machine,
        "logical_cpus": cpus,
        "mem_total_kb": mem_total_kb,
        "note": "host/container environment observed by the harness; not the 95 MiB reference VM"
    })
}

fn tool_trim(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

pub(crate) fn parse_meminfo_kb(content: &str, key: &str) -> Option<u64> {
    let prefix = format!("{key}:");
    content.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix(&prefix)?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })
}

pub(crate) fn parse_vmrss_kb(content: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("VmRSS:")?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })
}

pub(crate) fn parse_kv(content: &str) -> Result<BTreeMap<String, u64>, String> {
    let mut map = BTreeMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let key = parts.next().ok_or_else(|| "empty line".to_string())?;
        let val = parts
            .next()
            .ok_or_else(|| format!("missing value for key {key:?}"))?;
        let number = val
            .parse::<u64>()
            .map_err(|e| format!("invalid value {val:?} for key {key:?}: {e}"))?;
        map.insert(key.to_string(), number);
    }
    Ok(map)
}

#[derive(Serialize, Clone, Debug)]
pub struct PressureLine {
    avg10: f64,
    avg60: f64,
    avg300: f64,
    total: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct MemoryPressure {
    some: PressureLine,
    full: PressureLine,
}

fn parse_pressure(content: &str) -> Result<MemoryPressure, String> {
    let mut some: Option<PressureLine> = None;
    let mut full: Option<PressureLine> = None;
    for line in content.lines() {
        let mut it = line.split_whitespace();
        let Some(kind) = it.next() else { continue };
        if kind != "some" && kind != "full" {
            continue;
        }
        let mut avg10 = None;
        let mut avg60 = None;
        let mut avg300 = None;
        let mut total = None;
        for tok in it {
            let Some((k, v)) = tok.split_once('=') else {
                return Err(format!("malformed pressure token {tok:?}"));
            };
            match k {
                "avg10" => {
                    avg10 = Some(
                        v.parse::<f64>()
                            .map_err(|e| format!("invalid avg10 {v:?}: {e}"))?,
                    )
                }
                "avg60" => {
                    avg60 = Some(
                        v.parse::<f64>()
                            .map_err(|e| format!("invalid avg60 {v:?}: {e}"))?,
                    )
                }
                "avg300" => {
                    avg300 = Some(
                        v.parse::<f64>()
                            .map_err(|e| format!("invalid avg300 {v:?}: {e}"))?,
                    )
                }
                "total" => {
                    total = Some(
                        v.parse::<u64>()
                            .map_err(|e| format!("invalid total {v:?}: {e}"))?,
                    )
                }
                _ => {}
            }
        }
        let parsed = PressureLine {
            avg10: avg10.ok_or_else(|| format!("{kind} line missing avg10"))?,
            avg60: avg60.ok_or_else(|| format!("{kind} line missing avg60"))?,
            avg300: avg300.ok_or_else(|| format!("{kind} line missing avg300"))?,
            total: total.ok_or_else(|| format!("{kind} line missing total"))?,
        };
        if kind == "some" {
            some = Some(parsed);
        } else {
            full = Some(parsed);
        }
    }
    Ok(MemoryPressure {
        some: some.ok_or_else(|| "missing 'some' pressure line".to_string())?,
        full: full.ok_or_else(|| "missing 'full' pressure line".to_string())?,
    })
}

#[derive(Serialize, Clone, Debug)]
pub struct Sample {
    pub elapsed_ms: u64,
    pub memory_current_bytes: Option<u64>,
    pub memory_peak_bytes: Option<u64>,
    pub memory_swap_current_bytes: Option<u64>,
    pub memory_swap_peak_bytes: Option<u64>,
    pub memory_events: Option<BTreeMap<String, u64>>,
    pub memory_stat: Option<BTreeMap<String, u64>>,
    pub memory_pressure: Option<MemoryPressure>,
    pub process_alive: bool,
    pub rss_kb: Option<u64>,
    pub mem_available_kb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rss_error: Option<String>,
}

pub(crate) fn read_u64_metric(
    path: &Path,
    label: &str,
    required: bool,
    missing: &mut BTreeSet<String>,
) -> Option<u64> {
    match fs::read_to_string(path) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(v) => Some(v),
            Err(e) => {
                if required {
                    missing.insert(format!(
                        "{label}: invalid integer {:?} in {}: {e}",
                        raw.trim(),
                        path.display()
                    ));
                }
                None
            }
        },
        Err(e) => {
            if required {
                missing.insert(format!("{label}: {}: {e}", path.display()));
            }
            None
        }
    }
}

fn validate_memory_events(
    map: &BTreeMap<String, u64>,
    path: &Path,
    missing: &mut BTreeSet<String>,
) {
    for required_key in ["oom", "oom_kill"] {
        if !map.contains_key(required_key) {
            missing.insert(format!(
                "memory.events.{required_key}: key missing in {}",
                path.display()
            ));
        }
    }
}

fn read_kv_metric(
    path: &Path,
    label: &str,
    missing: &mut BTreeSet<String>,
) -> Option<BTreeMap<String, u64>> {
    match fs::read_to_string(path) {
        Ok(raw) => match parse_kv(&raw) {
            Ok(map) => Some(map),
            Err(e) => {
                missing.insert(format!("{label}: {e} in {}", path.display()));
                None
            }
        },
        Err(e) => {
            missing.insert(format!("{label}: {}: {e}", path.display()));
            None
        }
    }
}

fn sample_once(
    cgroup: &Path,
    pid: u32,
    alive: bool,
    elapsed_ms: u64,
    missing: &mut BTreeSet<String>,
) -> Sample {
    let memory_current_bytes = read_u64_metric(
        &cgroup.join("memory.current"),
        "memory.current",
        true,
        missing,
    );
    let memory_peak_bytes =
        read_u64_metric(&cgroup.join("memory.peak"), "memory.peak", true, missing);
    let memory_swap_current_bytes = read_u64_metric(
        &cgroup.join("memory.swap.current"),
        "memory.swap.current",
        true,
        missing,
    );
    let memory_swap_peak_bytes = read_u64_metric(
        &cgroup.join("memory.swap.peak"),
        "memory.swap.peak",
        false,
        missing,
    );
    let events_path = cgroup.join("memory.events");
    let memory_events = read_kv_metric(&events_path, "memory.events", missing).inspect(|map| {
        validate_memory_events(map, &events_path, missing);
    });
    let memory_stat = read_kv_metric(&cgroup.join("memory.stat"), "memory.stat", missing);
    let memory_pressure = match fs::read_to_string(cgroup.join("memory.pressure")) {
        Ok(raw) => match parse_pressure(&raw) {
            Ok(p) => Some(p),
            Err(e) => {
                missing.insert(format!("memory.pressure: {e}"));
                None
            }
        },
        Err(e) => {
            missing.insert(format!(
                "memory.pressure: {}: {e}",
                cgroup.join("memory.pressure").display()
            ));
            None
        }
    };

    let mut rss_kb = None;
    let mut rss_error = None;
    if alive {
        let status_path = format!("/proc/{pid}/status");
        match fs::read_to_string(&status_path) {
            Ok(raw) => match parse_vmrss_kb(&raw) {
                Some(v) => rss_kb = Some(v),
                None => {
                    missing.insert(format!("proc_status.VmRSS: missing in {status_path}"));
                }
            },
            Err(e) => rss_error = Some(format!("{status_path}: {e}")),
        }
    }

    let mem_available_kb = match fs::read_to_string("/proc/meminfo") {
        Ok(raw) => match parse_meminfo_kb(&raw, "MemAvailable") {
            Some(v) => Some(v),
            None => {
                missing.insert("proc_meminfo.MemAvailable: missing in /proc/meminfo".to_string());
                None
            }
        },
        Err(e) => {
            missing.insert(format!("proc_meminfo.MemAvailable: /proc/meminfo: {e}"));
            None
        }
    };

    Sample {
        elapsed_ms,
        memory_current_bytes,
        memory_peak_bytes,
        memory_swap_current_bytes,
        memory_swap_peak_bytes,
        memory_events,
        memory_stat,
        memory_pressure,
        process_alive: alive,
        rss_kb,
        mem_available_kb,
        rss_error,
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct ExitInfo {
    pub success: bool,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub oom_killed: bool,
}

fn exit_info(status: &ExitStatus, final_events: Option<&BTreeMap<String, u64>>) -> ExitInfo {
    let signal = status.signal();
    let oom_kills = final_events
        .and_then(|e| e.get("oom_kill"))
        .copied()
        .unwrap_or(0);
    ExitInfo {
        success: status.success(),
        code: status.code(),
        signal,
        oom_killed: signal == Some(9) && oom_kills >= 1,
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct FinalMetrics {
    pub memory_peak_bytes: Option<u64>,
    pub memory_current_bytes: Option<u64>,
    pub memory_swap_current_bytes: Option<u64>,
    pub memory_swap_peak_bytes: Option<u64>,
    pub memory_events: Option<BTreeMap<String, u64>>,
    pub remaining_pids: Vec<u32>,
}

fn collect_final(cgroup: &Path, missing: &mut BTreeSet<String>) -> FinalMetrics {
    let memory_peak_bytes =
        read_u64_metric(&cgroup.join("memory.peak"), "memory.peak", true, missing);
    let memory_current_bytes = read_u64_metric(
        &cgroup.join("memory.current"),
        "memory.current",
        true,
        missing,
    );
    let memory_swap_current_bytes = read_u64_metric(
        &cgroup.join("memory.swap.current"),
        "memory.swap.current",
        true,
        missing,
    );
    let memory_swap_peak_bytes = read_u64_metric(
        &cgroup.join("memory.swap.peak"),
        "memory.swap.peak",
        false,
        missing,
    );
    let events_path = cgroup.join("memory.events");
    let memory_events = read_kv_metric(&events_path, "memory.events", missing).inspect(|map| {
        validate_memory_events(map, &events_path, missing);
    });
    let procs_path = cgroup.join("cgroup.procs");
    let remaining_pids = match fs::read_to_string(&procs_path) {
        Ok(raw) => raw
            .lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
            .collect(),
        Err(e) => {
            missing.insert(format!("cgroup.procs: {}: {e}", procs_path.display()));
            Vec::new()
        }
    };
    FinalMetrics {
        memory_peak_bytes,
        memory_current_bytes,
        memory_swap_current_bytes,
        memory_swap_peak_bytes,
        memory_events,
        remaining_pids,
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct RunMeasurement {
    pub cgroup_available: bool,
    pub cgroup_path: Option<String>,
    pub cgroup_create_error: Option<String>,
    pub memory_max_bytes: u64,
    pub memory_swap_max_bytes: u64,
    pub command: Vec<String>,
    pub pid: Option<u32>,
    pub start_error: Option<String>,
    pub samples: Vec<Sample>,
    pub exit: Option<ExitInfo>,
    pub duration_ms: u64,
    pub final_metrics: Option<FinalMetrics>,
    pub missing_metrics: Vec<String>,
    pub cleanup_removed: bool,
    pub cleanup_error: Option<String>,
}

pub(crate) fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

pub(crate) fn socket_path() -> PathBuf {
    let name = format!("picohermes-xtask-{}.sock", unique_suffix());
    let mut dir = std::env::temp_dir();
    if dir.as_os_str().len() > 60 {
        dir = PathBuf::from("/tmp");
    }
    dir.join(name)
}

fn write_metric(path: &Path, value: &str) -> Result<(), String> {
    fs::write(path, format!("{value}\n")).map_err(|e| format!("write {}: {e}", path.display()))
}

pub(crate) fn create_group(
    base: &Path,
    max_bytes: u64,
    swap_max: u64,
    name: &str,
) -> Result<PathBuf, String> {
    if let Ok(controllers) = fs::read_to_string(base.join("cgroup.controllers")) {
        if !controllers.split_whitespace().any(|c| c == "memory") {
            return Err(format!(
                "memory controller not listed in {}: {:?}",
                base.join("cgroup.controllers").display(),
                controllers.trim()
            ));
        }
    }
    let path = base.join(name);
    fs::create_dir(&path).map_err(|e| format!("mkdir {}: {e}", path.display()))?;

    let setup = (|| -> Result<(), String> {
        write_metric(&path.join("memory.max"), &max_bytes.to_string())?;
        write_metric(&path.join("memory.swap.max"), &swap_max.to_string())?;
        let got_max = fs::read_to_string(path.join("memory.max"))
            .map_err(|e| format!("read {}: {e}", path.join("memory.max").display()))?;
        if got_max.trim() != max_bytes.to_string() {
            return Err(format!(
                "memory.max did not stick: wanted {max_bytes}, read {:?}",
                got_max.trim()
            ));
        }
        let got_swap = fs::read_to_string(path.join("memory.swap.max"))
            .map_err(|e| format!("read {}: {e}", path.join("memory.swap.max").display()))?;
        if got_swap.trim() != swap_max.to_string() {
            return Err(format!(
                "memory.swap.max did not stick: wanted {swap_max}, read {:?}",
                got_swap.trim()
            ));
        }
        Ok(())
    })();

    if let Err(e) = setup {
        let _ = fs::remove_dir(&path);
        return Err(e);
    }
    Ok(path)
}

pub(crate) fn remove_group(cgroup: &Path) -> (bool, Option<String>) {
    let mut last_error = None;
    for _ in 0..20 {
        match fs::remove_dir(cgroup) {
            Ok(()) => return (true, None),
            Err(e) if e.kind() == ErrorKind::NotFound => return (true, None),
            Err(e) => {
                last_error = Some(format!("rmdir {}: {e}", cgroup.display()));
                // Ask the kernel to kill any straggler descendants and retry.
                let _ = fs::write(cgroup.join("cgroup.kill"), "1\n");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    (false, last_error)
}

fn fail_child(child: &mut Child, sock: &Path, msg: String) -> String {
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_file(sock);
    msg
}

fn spawn_in_cgroup(cgroup: &Path, command: &[String], sock: &Path) -> Result<(Child, u32), String> {
    spawn_in_cgroup_io(cgroup, command, sock, false)
}

/// Spawn the shim in `cgroup`. When `piped` is true the child's stdout and
/// stderr are captured as pipes; otherwise stdout is suppressed and stderr is
/// inherited (the historical behavior for `xtask cgroup`).
pub(crate) fn spawn_in_cgroup_piped(
    cgroup: &Path,
    command: &[String],
    sock: &Path,
) -> Result<(Child, u32), String> {
    spawn_in_cgroup_io(cgroup, command, sock, true)
}

fn spawn_in_cgroup_io(
    cgroup: &Path,
    command: &[String],
    sock: &Path,
    piped: bool,
) -> Result<(Child, u32), String> {
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock).map_err(|e| format!("bind {}: {e}", sock.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking {}: {e}", sock.display()))?;

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("__shim").arg("--").args(command);
    cmd.stdin(Stdio::null());
    if piped {
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
    } else {
        // Keep stdout of this harness clean for the JSON report; workload stderr
        // stays attached for diagnostics.
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::inherit());
    }
    cmd.env("PICO_XTASK_READY_SOCK", sock);

    let mut child = cmd.spawn().map_err(|e| format!("spawn shim: {e}"))?;
    let pid = child.id();

    let start = Instant::now();
    let stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let _ = fs::remove_file(sock);
                        return Err(format!("shim exited before ready: {status}"));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = fs::remove_file(sock);
                        return Err(format!("wait for shim: {e}"));
                    }
                }
                if start.elapsed() > Duration::from_secs(10) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = fs::remove_file(sock);
                    return Err("timed out waiting for shim handshake".to_string());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(sock);
                return Err(format!("accept {}: {e}", sock.display()));
            }
        }
    };

    stream
        .set_nonblocking(false)
        .map_err(|e| fail_child(&mut child, sock, format!("set_nonblocking stream: {e}")))?;
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|e| fail_child(&mut child, sock, format!("clone stream: {e}")))?,
    );
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| fail_child(&mut child, sock, format!("read ready: {e}")))?;
    if line.trim() != "ready" {
        return Err(fail_child(
            &mut child,
            sock,
            format!("unexpected shim handshake {line:?}"),
        ));
    }

    let procs_path = cgroup.join("cgroup.procs");
    fs::write(&procs_path, format!("{pid}\n")).map_err(|e| {
        fail_child(
            &mut child,
            sock,
            format!("write {} for pid {pid}: {e}", procs_path.display()),
        )
    })?;
    let members = fs::read_to_string(&procs_path).map_err(|e| {
        fail_child(
            &mut child,
            sock,
            format!("read {}: {e}", procs_path.display()),
        )
    })?;
    if !members.split_whitespace().any(|p| p == pid.to_string()) {
        return Err(fail_child(
            &mut child,
            sock,
            format!(
                "pid {pid} not present in {} after write: {:?}",
                procs_path.display(),
                members
            ),
        ));
    }

    let mut writer = stream;
    writer
        .write_all(b"go\n")
        .map_err(|e| fail_child(&mut child, sock, format!("send go to shim: {e}")))?;
    let _ = writer.flush();
    drop(reader);
    drop(writer);
    let _ = fs::remove_file(sock);
    Ok((child, pid))
}

fn measure(
    base: Option<PathBuf>,
    command: &[String],
    max_bytes: u64,
    swap_max: u64,
    interval_ms: u64,
) -> RunMeasurement {
    let base = base.unwrap_or_else(|| PathBuf::from(DEFAULT_CGROUP_BASE));
    let name = format!("picohermes-{}", unique_suffix());
    let group = match create_group(&base, max_bytes, swap_max, &name) {
        Ok(path) => path,
        Err(e) => {
            return RunMeasurement {
                cgroup_available: false,
                cgroup_path: None,
                cgroup_create_error: Some(e),
                memory_max_bytes: max_bytes,
                memory_swap_max_bytes: swap_max,
                command: command.to_vec(),
                pid: None,
                start_error: None,
                samples: Vec::new(),
                exit: None,
                duration_ms: 0,
                final_metrics: None,
                missing_metrics: Vec::new(),
                cleanup_removed: false,
                cleanup_error: None,
            };
        }
    };
    let group_display = group.display().to_string();
    let sock = socket_path();
    let (mut child, pid) = match spawn_in_cgroup(&group, command, &sock) {
        Ok(v) => v,
        Err(e) => {
            let (removed, cleanup_error) = remove_group(&group);
            return RunMeasurement {
                cgroup_available: true,
                cgroup_path: Some(group_display),
                cgroup_create_error: None,
                memory_max_bytes: max_bytes,
                memory_swap_max_bytes: swap_max,
                command: command.to_vec(),
                pid: None,
                start_error: Some(e),
                samples: Vec::new(),
                exit: None,
                duration_ms: 0,
                final_metrics: None,
                missing_metrics: Vec::new(),
                cleanup_removed: removed,
                cleanup_error,
            };
        }
    };

    let start = Instant::now();
    let interval_ms = interval_ms.max(1);
    let mut samples: Vec<Sample> = Vec::new();
    let mut missing: BTreeSet<String> = BTreeSet::new();
    let mut raw_exit: Option<ExitStatus> = None;

    loop {
        let alive_now = if raw_exit.is_some() {
            false
        } else {
            match child.try_wait() {
                Ok(Some(status)) => {
                    raw_exit = Some(status);
                    false
                }
                Ok(None) => true,
                Err(e) => {
                    missing.insert(format!("waitpid: {e}"));
                    true
                }
            }
        };

        let elapsed_ms = start.elapsed().as_millis() as u64;
        let mut sample = sample_once(&group, pid, alive_now, elapsed_ms, &mut missing);
        if let Some(err) = sample.rss_error.take() {
            if alive_now {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        raw_exit = Some(status);
                        sample.process_alive = false;
                    }
                    Ok(None) => {
                        missing.insert(format!("proc_status.VmRSS: {err}"));
                    }
                    Err(e) => {
                        missing.insert(format!("waitpid: {e}"));
                    }
                }
            }
        }
        samples.push(sample);
        if !alive_now {
            break;
        }

        let next_tick_ms =
            ((samples.len() as u64) * interval_ms).max(start.elapsed().as_millis() as u64 + 1);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    raw_exit = Some(status);
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    missing.insert(format!("waitpid: {e}"));
                    break;
                }
            }
            let now_ms = start.elapsed().as_millis() as u64;
            if now_ms >= next_tick_ms {
                break;
            }
            let remaining = next_tick_ms - now_ms;
            thread::sleep(Duration::from_millis(remaining.min(20)));
        }
    }

    if raw_exit.is_none() {
        let _ = child.kill();
        if let Ok(status) = child.wait() {
            raw_exit = Some(status);
        }
    }

    let final_metrics = collect_final(&group, &mut missing);
    let exit = raw_exit
        .as_ref()
        .map(|st| exit_info(st, final_metrics.memory_events.as_ref()));
    let duration_ms = start.elapsed().as_millis() as u64;

    let (cleanup_removed, cleanup_error) = remove_group(&group);

    RunMeasurement {
        cgroup_available: true,
        cgroup_path: Some(group_display),
        cgroup_create_error: None,
        memory_max_bytes: max_bytes,
        memory_swap_max_bytes: swap_max,
        command: command.to_vec(),
        pid: Some(pid),
        start_error: None,
        samples,
        exit,
        duration_ms,
        final_metrics: Some(final_metrics),
        missing_metrics: missing.into_iter().collect(),
        cleanup_removed,
        cleanup_error,
    }
}

pub fn run_cgroup_command(
    base: Option<PathBuf>,
    command: Vec<String>,
    max_bytes: u64,
    swap_max: u64,
    interval_ms: u64,
) -> (i32, Value) {
    let host = host_info();
    let m = measure(base, &command, max_bytes, swap_max, interval_ms);
    let measurement = serde_json::to_value(&m).unwrap_or(Value::Null);
    let measurement_complete = m.cgroup_available
        && m.cgroup_create_error.is_none()
        && m.start_error.is_none()
        && m.missing_metrics.is_empty()
        && m.cleanup_removed
        && m.cleanup_error.is_none()
        && m.exit.is_some();
    let workload_exit_success = m.exit.as_ref().is_some_and(|e| e.success);
    let ok = measurement_complete && workload_exit_success;

    let reason = if !m.cgroup_available {
        format!(
            "cgroup unavailable: {}",
            m.cgroup_create_error.clone().unwrap_or_default()
        )
    } else if let Some(e) = &m.start_error {
        format!("workload failed to start: {e}")
    } else if !m.missing_metrics.is_empty() {
        format!("missing required metrics: {}", m.missing_metrics.join("; "))
    } else if let Some(e) = &m.cleanup_error {
        format!("cgroup cleanup failed: {e}")
    } else if let Some(e) = &m.exit {
        if e.success {
            "measurement complete; workload exited 0".to_string()
        } else {
            format!(
                "measurement complete, workload not successful: code={:?} signal={:?} oom_killed={}",
                e.code, e.signal, e.oom_killed
            )
        }
    } else {
        "workload exit status unavailable".to_string()
    };

    (
        if ok { 0 } else { 1 },
        json!({
            "tool": "xtask-cgroup",
            "schema_version": 1,
            "host": host,
            "measurement": measurement,
            "verdict": {
                "ok": ok,
                "measurement_complete": measurement_complete,
                "workload_exit_success": workload_exit_success,
                "reason": reason
            }
        }),
    )
}

fn run_unconstrained(command: &[String]) -> Value {
    let start = Instant::now();
    let result = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status();
    match result {
        Ok(st) => json!({
            "ran": true,
            "success": st.success(),
            "exit_code": st.code(),
            "duration_ms": start.elapsed().as_millis() as u64
        }),
        Err(e) => json!({"ran": false, "error": format!("spawn unconstrained workload: {e}")}),
    }
}

pub fn run_negative_control(
    base: Option<PathBuf>,
    max_bytes: u64,
    swap_max: u64,
    alloc_mib: u64,
    hold_ms: u64,
    interval_ms: u64,
) -> (i32, Value) {
    let host = host_info();
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return (
                1,
                json!({
                    "tool": "xtask-negative-control",
                    "schema_version": 1,
                    "host": host,
                    "verdict": {"passed": false, "reason": format!("current_exe: {e}")}
                }),
            );
        }
    };
    let alloc_bytes = alloc_mib.saturating_mul(1024 * 1024);
    let command = vec![
        exe.display().to_string(),
        "__workload".to_string(),
        alloc_mib.to_string(),
        hold_ms.to_string(),
    ];
    let m = measure(base, &command, max_bytes, swap_max, interval_ms);

    if !m.cgroup_available {
        let create_error = m
            .cgroup_create_error
            .clone()
            .unwrap_or_else(|| "unknown error".to_string());
        // Graceful, honest fallback: run the same workload without a cgroup so
        // the report shows what happened, but never claim the negative control
        // passed when the limit could not be created.
        let fallback = run_unconstrained(&command);
        let fallback_text = serde_json::to_string(&fallback).unwrap_or_default();
        let passed = false;
        let reason = format!(
            "cgroup unavailable: {create_error}; negative control not validated (no fake success). unconstrained fallback: {fallback_text}"
        );
        return (
            1,
            json!({
                "tool": "xtask-negative-control",
                "schema_version": 1,
                "host": host,
                "expected": {
                    "alloc_bytes": alloc_bytes,
                    "memory_max_bytes": max_bytes,
                    "memory_swap_max_bytes": swap_max,
                    "oom_killed": true,
                    "detection_requires": ["exit signal 9", "memory.events oom_kill >= 1"]
                },
                "measurement": serde_json::to_value(&m).unwrap_or(Value::Null),
                "fallback_unconstrained": fallback,
                "verdict": {
                    "passed": passed,
                    "cgroup_available": false,
                    "reason": reason
                }
            }),
        );
    }

    let oom_kill = m
        .final_metrics
        .as_ref()
        .and_then(|f| f.memory_events.as_ref())
        .and_then(|e| e.get("oom_kill"))
        .copied()
        .unwrap_or(0);
    let killed_by_oom = m
        .exit
        .as_ref()
        .is_some_and(|e| e.signal == Some(9) && e.oom_killed && !e.success);
    let metrics_ok = m.missing_metrics.is_empty();
    let cleanup_ok = m.cleanup_removed && m.cleanup_error.is_none();
    let passed = m.cgroup_available
        && m.cgroup_create_error.is_none()
        && m.start_error.is_none()
        && metrics_ok
        && killed_by_oom
        && oom_kill >= 1
        && cleanup_ok;

    let reason = if !m.missing_metrics.is_empty() {
        format!("missing required metrics: {}", m.missing_metrics.join("; "))
    } else if let Some(e) = &m.start_error {
        format!("workload failed to start: {e}")
    } else if !cleanup_ok {
        format!(
            "cgroup cleanup failed: {}",
            m.cleanup_error.clone().unwrap_or_default()
        )
    } else if passed {
        format!(
            "expected failure detected: child OOM-killed (signal 9), memory.events oom_kill={oom_kill}, memory.peak={:?} bytes <= limit {} bytes",
            m.final_metrics
                .as_ref()
                .and_then(|f| f.memory_peak_bytes),
            max_bytes
        )
    } else {
        format!(
            "negative control did not observe OOM kill: exit={:?}, oom_kill={oom_kill}, peak={:?}",
            m.exit,
            m.final_metrics.as_ref().and_then(|f| f.memory_peak_bytes)
        )
    };

    (
        if passed { 0 } else { 1 },
        json!({
            "tool": "xtask-negative-control",
            "schema_version": 1,
            "host": host,
            "expected": {
                "alloc_bytes": alloc_bytes,
                "memory_max_bytes": max_bytes,
                "memory_swap_max_bytes": swap_max,
                "oom_killed": true,
                "detection_requires": ["exit signal 9", "memory.events oom_kill >= 1"]
            },
            "measurement": serde_json::to_value(&m).unwrap_or(Value::Null),
            "verdict": {
                "passed": passed,
                "cgroup_available": true,
                "oom_kill_count": oom_kill,
                "reason": reason
            }
        }),
    )
}

/// Internal shim: wait until the parent has placed this process in its cgroup,
/// then replace ourselves with the requested command (same PID, safe exec).
pub fn cmd_shim(args: &[String]) -> i32 {
    let Ok(sock) = std::env::var("PICO_XTASK_READY_SOCK") else {
        eprintln!("xtask shim: PICO_XTASK_READY_SOCK not set");
        return 125;
    };
    let mut stream = match UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("xtask shim: connect {sock}: {e}");
            return 125;
        }
    };
    if let Err(e) = stream.write_all(b"ready\n") {
        eprintln!("xtask shim: write ready: {e}");
        return 125;
    }
    let mut reader = match stream.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(e) => {
            eprintln!("xtask shim: clone stream: {e}");
            return 125;
        }
    };
    let mut line = String::new();
    if let Err(e) = reader.read_line(&mut line) {
        eprintln!("xtask shim: read go: {e}");
        return 125;
    }
    if line.trim() != "go" {
        eprintln!("xtask shim: unexpected command {line:?}");
        return 125;
    }
    drop(reader);
    drop(stream);

    if args.is_empty() {
        eprintln!("xtask shim: missing command");
        return 2;
    }
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]);
    let err = cmd.exec();
    eprintln!("xtask shim: exec {}: {err}", args[0]);
    if err.kind() == ErrorKind::NotFound {
        127
    } else {
        126
    }
}

/// Internal workload: allocate and touch `mib` MiB in page-touching chunks,
/// hold for `hold_ms`, or be OOM-killed if the cgroup limit is lower.
pub fn cmd_workload(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("usage: xtask __workload <mib> <hold_ms>");
        return 2;
    }
    let mib = match args[0].parse::<u64>() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("xtask __workload: invalid mib {:?}: {e}", args[0]);
            return 2;
        }
    };
    let hold_ms = match args[1].parse::<u64>() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("xtask __workload: invalid hold_ms {:?}: {e}", args[1]);
            return 2;
        }
    };
    let Some(total) = mib.checked_mul(1024 * 1024) else {
        eprintln!("xtask __workload: allocation size overflow");
        return 2;
    };
    let chunk_size = 1024 * 1024usize;
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut allocated: u64 = 0;
    while allocated < total {
        let this = (total - allocated).min(chunk_size as u64) as usize;
        // Non-zero fill touches every page so the cgroup memory charge is real.
        let chunk = vec![0xA5u8; this];
        chunks.push(chunk);
        allocated += this as u64;
    }
    let mut checksum: u64 = 0;
    for chunk in &chunks {
        if let Some(&b) = chunk.last() {
            checksum = checksum.wrapping_add(u64::from(b));
        }
    }
    if hold_ms > 0 {
        thread::sleep(Duration::from_millis(hold_ms));
    }
    std::hint::black_box(checksum);
    drop(chunks);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_events_and_stat() {
        let map =
            parse_kv("low 0\nhigh 0\nmax 1\noom 2\noom_kill 3\noom_group_kill 0\n").expect("parse");
        assert_eq!(map.get("oom"), Some(&2));
        assert_eq!(map.get("oom_kill"), Some(&3));
    }

    #[test]
    fn rejects_malformed_kv() {
        assert!(parse_kv("anon notanumber\n").is_err());
        assert!(parse_kv("lonelykey\n").is_err());
    }

    #[test]
    fn parses_pressure_file() {
        let p = parse_pressure(
            "some avg10=0.05 avg60=0.10 avg300=0.20 total=1234\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        )
        .expect("parse pressure");
        assert_eq!(p.some.total, 1234);
        assert!((p.some.avg10 - 0.05).abs() < f64::EPSILON);
        assert_eq!(p.full.total, 0);
    }

    #[test]
    fn parses_proc_fields() {
        let status = "Name:\tworkload\nVmRSS:\t   4096 kB\nThreads:\t1\n";
        assert_eq!(parse_vmrss_kb(status), Some(4096));
        let meminfo = "MemTotal:       32768 kB\nMemAvailable:    31000 kB\n";
        assert_eq!(parse_meminfo_kb(meminfo, "MemAvailable"), Some(31000));
        assert_eq!(parse_meminfo_kb(meminfo, "Missing"), None);
    }
}
