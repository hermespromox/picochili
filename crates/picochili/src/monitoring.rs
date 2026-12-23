//! On-demand, read-only Linux resource metrics for the agent `status` tool.
//! No polling service and no access through the model's workspace sandbox.
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

use serde_json::{json, Value};

use crate::agent_runs::{
    agents_dir, AgentRunRecord, AgentRunStatus, AgentRunStore, MAX_AGENT_RUNS, MAX_RUN_FILE_BYTES,
};

const MAX_PROC_BYTES: u64 = 16 * 1024;
const MAX_USAGE_BYTES: usize = 256 * 1024;
static STARTED: OnceLock<Instant> = OnceLock::new();

/// Record the process start as early as possible; tests calling the library
/// directly start their clock on the first observation instead.
pub fn mark_process_start() {
    STARTED.get_or_init(Instant::now);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMetrics {
    pub pid: u32,
    pub ram_rss_kib: Option<u64>,
    pub ram_peak_kib: Option<u64>,
    pub system_mem_available_kib: Option<u64>,
    /// Total process CPU time across threads (not instantaneous CPU percent).
    pub cpu_time_ms: Option<u64>,
}

fn read_capped(path: &Path) -> Option<String> {
    let mut input = File::open(path).ok()?.take(MAX_PROC_BYTES + 1);
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_PROC_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn kib_field(text: &str, name: &str) -> Option<u64> {
    let value = text.lines().find_map(|line| line.strip_prefix(name))?;
    let mut fields = value.split_whitespace();
    let count = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB") && fields.next().is_none()).then_some(count)
}

fn schedstat_ns(text: &str) -> Option<u64> {
    text.split_whitespace().next()?.parse().ok()
}

fn process_cpu_ns(proc_root: &Path, pid: u32) -> Option<u64> {
    // /proc/<pid>/schedstat is the leader thread only. Add all tasks when
    // available so worker threads are not silently omitted.
    let tasks = proc_root.join(pid.to_string()).join("task");
    if let Ok(entries) = std::fs::read_dir(tasks) {
        let mut total = 0u64;
        let mut count = 0usize;
        for entry in entries {
            let entry = entry.ok()?;
            count += 1;
            if count > 256 {
                return None;
            }
            let ns = schedstat_ns(&read_capped(&entry.path().join("schedstat"))?)?;
            total = total.saturating_add(ns);
        }
        return (count > 0).then_some(total);
    }
    schedstat_ns(&read_capped(
        &proc_root.join(pid.to_string()).join("schedstat"),
    )?)
}

/// Kernel process identity (field 22 of `/proc/<pid>/stat`, clock ticks since
/// boot). Comparing the raw value avoids a dependency on the clock tick rate.
pub fn process_start_ticks(proc_root: &Path, pid: u32) -> Option<u64> {
    let stat = read_capped(&proc_root.join(pid.to_string()).join("stat"))?;
    let (_, after_comm) = stat.rsplit_once(") ")?;
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

/// Read process and system metrics directly from procfs; missing values stay
/// absent rather than being misreported as zero.
pub fn collect_from_proc(proc_root: &Path, pid: u32) -> ProcessMetrics {
    let status = read_capped(&proc_root.join(pid.to_string()).join("status"));
    let meminfo = read_capped(&proc_root.join("meminfo"));
    ProcessMetrics {
        pid,
        ram_rss_kib: status.as_deref().and_then(|s| kib_field(s, "VmRSS:")),
        ram_peak_kib: status.as_deref().and_then(|s| kib_field(s, "VmHWM:")),
        system_mem_available_kib: meminfo
            .as_deref()
            .and_then(|s| kib_field(s, "MemAvailable:")),
        cpu_time_ms: process_cpu_ns(proc_root, pid).map(|ns| ns / 1_000_000),
    }
}

fn read_agent_runs(data_dir: &Path) -> Option<Vec<AgentRunRecord>> {
    let root = agents_dir(data_dir);
    if !root.exists() {
        return Some(Vec::new());
    }
    if !std::fs::symlink_metadata(&root).ok()?.file_type().is_dir() {
        return None;
    }
    let mut records = Vec::new();
    let mut entries = 0usize;
    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        entries += 1;
        if entries > MAX_AGENT_RUNS + 2 {
            // results/ and checkpoints/ are non-record entries.
            return None;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let id = path.file_stem()?.to_str()?;
        AgentRunStore::validate_id(id).ok()?;
        if !std::fs::symlink_metadata(&path).ok()?.file_type().is_file() {
            return None;
        }
        let bytes = pico_store::fsutil::read_file_capped(&path, MAX_RUN_FILE_BYTES + 1).ok()?;
        if bytes.len() > MAX_RUN_FILE_BYTES {
            return None;
        }
        let record: AgentRunRecord = serde_json::from_slice(&bytes).ok()?;
        if record.id != id {
            return None;
        }
        records.push(record);
    }
    Some(records)
}

/// Count live runs in the bounded store without creating or changing files.
/// A malformed record produces unknown rather than a false zero.
pub fn active_subagents(data_dir: &Path) -> Option<usize> {
    Some(
        read_agent_runs(data_dir)?
            .iter()
            .filter(|run| {
                matches!(
                    run.status,
                    AgentRunStatus::Running | AgentRunStatus::Blocked
                )
            })
            .count(),
    )
}

/// Do not expose other channels' child runs to this session.
pub fn active_subagents_for_session(data_dir: &Path, session: &str, owner: &str) -> Option<usize> {
    Some(
        read_agent_runs(data_dir)?
            .iter()
            .filter(|run| {
                run.session == session
                    && run.owner == owner
                    && matches!(
                        run.status,
                        AgentRunStatus::Running | AgentRunStatus::Blocked
                    )
            })
            .count(),
    )
}

fn read_usage_state(data_dir: &Path) -> Option<Value> {
    let path = data_dir.join("session-controls.json");
    let bytes = match pico_store::fsutil::read_file_capped(&path, MAX_USAGE_BYTES + 1) {
        Ok(bytes) if bytes.len() <= MAX_USAGE_BYTES => bytes,
        _ => return None,
    };
    serde_json::from_slice(&bytes).ok()
}

fn usage_for_counters<'a>(
    counters: impl Iterator<Item = &'a Value>,
    scope: &str,
    count: usize,
) -> Option<Value> {
    let mut input = 0u64;
    let mut output = 0u64;
    let mut reported = 0u64;
    let mut unreported = 0u64;
    let mut priced = 0u64;
    let mut partial_cost = 0u64;
    for session in counters {
        let counter = session.get("usage_session")?;
        input = input.saturating_add(counter.get("input_tokens")?.as_u64()?);
        output = output.saturating_add(counter.get("output_tokens")?.as_u64()?);
        reported = reported.saturating_add(counter.get("reported_calls")?.as_u64()?);
        unreported = unreported.saturating_add(counter.get("unreported_calls")?.as_u64()?);
        if let Some(value) = counter.get("cost_micros_usd").and_then(Value::as_u64) {
            priced += 1;
            partial_cost = partial_cost.saturating_add(value);
        }
    }
    Some(json!({
        "scope": scope,
        "tracked_sessions": count,
        "input_tokens": if reported > 0 { Some(input) } else { None },
        "output_tokens": if reported > 0 { Some(output) } else { None },
        "reported_calls": reported,
        "unreported_calls": unreported,
        "estimated_cost_micros_usd_for_priced_sessions": if priced > 0 { Some(partial_cost) } else { None },
        "cost_note": "Partial estimate: configured-price main daemon turns in retained sessions only; excludes subagent API calls and is not an invoice",
    }))
}

/// Operator-only aggregate across the retained main daemon sessions.
pub fn tracked_usage(data_dir: &Path) -> Option<Value> {
    let state = read_usage_state(data_dir)?;
    let sessions = state.get("sessions")?.as_object()?;
    usage_for_counters(
        sessions
            .values()
            .take(crate::session_controls::MAX_CONTROL_SESSIONS),
        "retained_main_daemon_sessions_only",
        sessions
            .len()
            .min(crate::session_controls::MAX_CONTROL_SESSIONS),
    )
}

/// Only report usage for the current channel/session to the model or chat.
pub fn tracked_usage_for_session(data_dir: &Path, session: &str) -> Option<Value> {
    let state = read_usage_state(data_dir)?;
    let counters = state.get("sessions")?.as_object()?.get(session)?;
    usage_for_counters(
        std::iter::once(counters),
        "current_main_daemon_session_only",
        1,
    )
}

/// Structured response shared by the model tool and CLI. Fields remain null
/// when the kernel, snapshot or provider does not supply them.
pub fn report_json(
    metrics: &ProcessMetrics,
    uptime_seconds: Option<u64>,
    active_subagents: Option<usize>,
    token_usage: Option<Value>,
) -> Value {
    let cpu_percent_lifetime = match (metrics.cpu_time_ms, uptime_seconds) {
        (Some(cpu), Some(uptime)) if uptime > 0 => {
            Some(100.0 * cpu as f64 / (uptime as f64 * 1000.0))
        }
        _ => None,
    };
    json!({
        "source": "linux_procfs",
        "pid": metrics.pid,
        "ram_rss_kib": metrics.ram_rss_kib,
        "ram_peak_kib": metrics.ram_peak_kib,
        "system_mem_available_kib": metrics.system_mem_available_kib,
        "memory_scope": "MemAvailable is system-wide procfs, not a cgroup memory allowance",
        "cpu_time_ms": metrics.cpu_time_ms,
        "cpu_percent_lifetime": cpu_percent_lifetime,
        "cpu_note": "Cumulative CPU time for live threads; lifetime percent may exceed 100% across cores, not instantaneous utilization",
        "uptime_seconds": uptime_seconds,
        "active_subagents": active_subagents,
        "token_usage": token_usage,
        "model_ram_note": "Remote API models are not part of local process RSS",
    })
}

fn format_status_brief(report: &Value) -> String {
    let num = |key: &str| {
        report
            .get(key)
            .and_then(Value::as_u64)
            .map_or_else(|| "unavailable".to_string(), |v| v.to_string())
    };
    let tokens = report.get("token_usage");
    let input = tokens
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_u64)
        .map_or_else(|| "unavailable".to_string(), |v| v.to_string());
    let output = tokens
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_u64)
        .map_or_else(|| "unavailable".to_string(), |v| v.to_string());
    let cost = tokens
        .and_then(|u| u.get("estimated_cost_micros_usd_for_priced_sessions"))
        .and_then(Value::as_u64)
        .map_or_else(|| "unavailable".to_string(), |v| v.to_string());
    format!(
        "local rss={} KiB peak={} KiB available={} KiB cpu={} ms uptime={} s active_subagents={} tokens_in={} tokens_out={} estimated_cost_micros_usd_priced_only={cost} (remote model RAM excluded)",
        num("ram_rss_kib"), num("ram_peak_kib"), num("system_mem_available_kib"),
        num("cpu_time_ms"), num("uptime_seconds"), num("active_subagents"),
        input, output,
    )
}

/// Sample this process at call time without revealing any session state.
/// Used before a model tool has been scoped to an owner/session.
pub fn self_report() -> Value {
    let start = STARTED.get_or_init(Instant::now);
    let metrics = collect_from_proc(Path::new("/proc"), std::process::id());
    report_json(&metrics, Some(start.elapsed().as_secs()), None, None)
}

/// The model tool and chat `/status` only see their current session.
pub fn session_report(data_dir: &Path, session: &str, owner: &str) -> Value {
    let start = STARTED.get_or_init(Instant::now);
    let metrics = collect_from_proc(Path::new("/proc"), std::process::id());
    report_json(
        &metrics,
        Some(start.elapsed().as_secs()),
        active_subagents_for_session(data_dir, session, owner),
        tracked_usage_for_session(data_dir, session),
    )
}

/// A bounded human-readable summary for `/status` (session scoped).
pub fn status_brief_scoped(data_dir: &Path, session: &str, owner: &str) -> String {
    format_status_brief(&session_report(data_dir, session, owner))
}
