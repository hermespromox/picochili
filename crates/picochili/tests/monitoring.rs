//! Native monitoring contract: read the observed process, never the agent workspace.
use std::fs;

use picochili::monitoring::{collect_from_proc, report_json};

#[test]
fn process_identity_uses_start_ticks_even_if_comm_has_parentheses() {
    let tmp = tempfile::tempdir().unwrap();
    let pid_dir = tmp.path().join("7");
    fs::create_dir(&pid_dir).unwrap();
    // stat fields after `comm` start at 3; starttime is field 22.
    let mut fields = vec!["S".to_string(); 20];
    fields[19] = "123456".to_string();
    fs::write(
        pid_dir.join("stat"),
        format!("7 (my ) worker) {}\n", fields.join(" ")),
    )
    .unwrap();
    assert_eq!(
        picochili::monitoring::process_start_ticks(tmp.path(), 7),
        Some(123456)
    );
}

#[test]
fn procfs_metrics_are_parsed_with_units_and_no_model_ram_claim() {
    let tmp = tempfile::tempdir().unwrap();
    let proc = tmp.path().join("proc");
    let pid_dir = proc.join("234");
    fs::create_dir_all(&pid_dir).unwrap();
    fs::write(
        pid_dir.join("status"),
        "Name:\tpicochili\nVmRSS:\t4624 kB\nVmHWM:\t5520 kB\n",
    )
    .unwrap();
    fs::write(pid_dir.join("schedstat"), "1250000000 45000 7\n").unwrap();
    fs::write(
        proc.join("meminfo"),
        "MemTotal: 53908 kB\nMemAvailable: 37152 kB\n",
    )
    .unwrap();
    let metrics = collect_from_proc(&proc, 234);
    assert_eq!(metrics.ram_rss_kib, Some(4624));
    assert_eq!(metrics.ram_peak_kib, Some(5520));
    assert_eq!(metrics.system_mem_available_kib, Some(37152));
    assert_eq!(metrics.cpu_time_ms, Some(1250));
    assert_eq!(metrics.pid, 234);
    let json = report_json(&metrics, None, None, None);
    assert_eq!(json["ram_rss_kib"], 4624);
    let with_uptime = report_json(&metrics, Some(2), Some(0), None);
    assert_eq!(with_uptime["cpu_percent_lifetime"], 62.5);
    assert_eq!(
        json["model_ram_note"],
        "Remote API models are not part of local process RSS"
    );
}

#[test]
fn missing_proc_fields_are_unknown_not_zero_and_no_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let proc = tmp.path().join("proc");
    fs::create_dir_all(proc.join("10")).unwrap();
    fs::write(proc.join("10/status"), "VmRSS: invalid kB\nVmHWM: 44 MB\n").unwrap();
    fs::write(proc.join("10/schedstat"), "nan bad data\n").unwrap();
    let metrics = collect_from_proc(&proc, 10);
    let json = report_json(&metrics, None, None, None);
    assert!(json["ram_rss_kib"].is_null());
    assert!(json["ram_peak_kib"].is_null());
    assert!(json["cpu_time_ms"].is_null());
    assert!(json["system_mem_available_kib"].is_null());
    assert!(json["uptime_seconds"].is_null());
    assert!(json["active_subagents"].is_null());
    assert!(json["token_usage"].is_null());
}

#[test]
fn cpu_sums_worker_threads_instead_of_only_main_thread() {
    let tmp = tempfile::tempdir().unwrap();
    let proc = tmp.path();
    for (tid, ns) in [(7, 500_000_000u64), (8, 750_000_000u64)] {
        let task = proc.join("7/task").join(tid.to_string());
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("schedstat"), format!("{ns} 0 0\n")).unwrap();
    }
    let metrics = collect_from_proc(proc, 7);
    assert_eq!(metrics.cpu_time_ms, Some(1250));
}

#[test]
fn usage_is_bounded_to_retained_sessions_and_missing_is_not_zero() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(picochili::monitoring::tracked_usage(tmp.path()).is_none());
    let path = tmp.path().join("session-controls.json");
    let mut controls = picochili::session_controls::SessionControls::open(&path);
    controls
        .record_turn_usage("s1", 1, Some((57, 14)), Some(9))
        .unwrap();
    controls.record_turn_usage("s1", 1, None, None).unwrap();
    controls
        .record_turn_usage("s2", 1, Some((900, 800)), Some(999))
        .unwrap();
    let scoped = picochili::monitoring::tracked_usage_for_session(tmp.path(), "s1").unwrap();
    assert_eq!(scoped["input_tokens"], 57);
    assert_eq!(scoped["estimated_cost_micros_usd_for_priced_sessions"], 9);
    let brief = picochili::monitoring::status_brief_scoped(tmp.path(), "s1", "o");
    assert!(brief.contains("tokens_in=57"), "{brief}");
    assert!(
        !brief.contains("957"),
        "must not disclose other sessions: {brief}"
    );
    let usage = picochili::monitoring::tracked_usage(tmp.path()).unwrap();
    assert_eq!(usage["tracked_sessions"], 2);
    assert_eq!(usage["input_tokens"], 957);
    assert_eq!(usage["output_tokens"], 814);
    assert_eq!(usage["reported_calls"], 2);
    assert_eq!(usage["unreported_calls"], 1);
    assert_eq!(usage["estimated_cost_micros_usd_for_priced_sessions"], 1008);
    fs::write(path, b"not json").unwrap();
    assert!(picochili::monitoring::tracked_usage(tmp.path()).is_none());
}

#[test]
fn active_subagents_counts_only_running_and_blocked_records() {
    use picochili::agent_runs::{AgentRunRecord, AgentRunStatus, AgentRunStore};
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(picochili::monitoring::active_subagents(tmp.path()), Some(0));
    let run_dir = picochili::agent_runs::agents_dir(tmp.path());
    fs::create_dir(&run_dir).unwrap();
    assert_eq!(picochili::monitoring::active_subagents(tmp.path()), Some(0));
    assert!(
        !run_dir.join("results").exists(),
        "status must be read-only"
    );
    let store = AgentRunStore::new(tmp.path()).unwrap();
    for (id, status) in [
        ("a", AgentRunStatus::Running),
        ("b", AgentRunStatus::Blocked),
        ("c", AgentRunStatus::Completed),
    ] {
        store
            .put(&AgentRunRecord {
                id: id.into(),
                parent_id: None,
                session: "s".into(),
                owner: "o".into(),
                name: "test".into(),
                task_brief: "test".into(),
                status,
                created_at: 1,
                started_at: Some(1),
                updated_at: 1,
                finished_at: None,
                turns: 0,
                tool_calls: 0,
                last_tool: None,
                terminal_reason: None,
                result_ref: None,
                result_bytes: 0,
                attempts: 0,
                request_id: None,
                pending_steer: Vec::new(),
                last_steer_seq: 0,
                checkpoint_ref: None,
                resumed: 0,
                spec: None,
            })
            .unwrap();
    }
    assert_eq!(picochili::monitoring::active_subagents(tmp.path()), Some(2));
    assert_eq!(
        picochili::monitoring::active_subagents_for_session(tmp.path(), "s", "o"),
        Some(2)
    );
    assert_eq!(
        picochili::monitoring::active_subagents_for_session(tmp.path(), "s", "other"),
        Some(0)
    );
    fs::write(store.root().join("broken.json"), b"not json").unwrap();
    assert_eq!(picochili::monitoring::active_subagents(tmp.path()), None);
}

#[test]
fn agent_status_tool_uses_procfs_without_workspace_access() {
    use pico_agent::{ToolExecutor, ToolOutcome};
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let config_file = tmp.path().join("cfg.toml");
    fs::write(
        &config_file,
        format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://openrouter.ai/api/v1"
model = "test"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "{}"
owner_id = 1
chat_id = 1
"#,
            tmp.path().join("data").display(),
            workspace.display(),
            tmp.path().join("none-key").display(),
            tmp.path().join("none-token").display()
        ),
    )
    .unwrap();
    let config = picochili::Config::load(&config_file).unwrap();
    let paths = picochili::paths::RuntimePaths::from_config(&config);
    let mut tools = picochili::run::build_tool_workspace(&config, &paths).unwrap();
    let result = tools.execute("status", "{}");
    let ToolOutcome::Ok(text) = result else {
        panic!("status tool failed: {result:?}")
    };
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["pid"], std::process::id());
    assert!(json["ram_rss_kib"].as_u64().is_some());
    assert!(json["system_mem_available_kib"].as_u64().is_some());
    assert!(json["model_ram_note"]
        .as_str()
        .unwrap()
        .contains("Remote API"));
    assert!(!workspace.join("status.json").exists());
    let mut agent_tools = picochili::agent_tools::build_agent_tools(
        &config,
        &paths,
        picochili::approvals::WriteGate::Denied,
    )
    .unwrap();
    let ToolOutcome::Ok(agent_text) = agent_tools.execute("status", "{}") else {
        panic!("agent status tool was not reachable");
    };
    let agent_json: serde_json::Value = serde_json::from_str(&agent_text).unwrap();
    assert_eq!(agent_json["pid"], std::process::id());
    assert!(agent_json["token_usage"].is_null()); // No unscoped aggregate for a model.
    let mut usage = picochili::session_controls::SessionControls::open(
        paths.data_dir.join("session-controls.json"),
    );
    usage
        .record_turn_usage("s1", 1, Some((57, 14)), Some(9))
        .unwrap();
    usage
        .record_turn_usage("s2", 1, Some((900, 800)), Some(999))
        .unwrap();
    agent_tools.set_session("s1");
    let ToolOutcome::Ok(scoped_text) = agent_tools.execute("status", "{}") else {
        panic!("scoped status tool failed");
    };
    let scoped_json: serde_json::Value = serde_json::from_str(&scoped_text).unwrap();
    assert_eq!(scoped_json["token_usage"]["input_tokens"], 57);
    assert_eq!(
        scoped_json["token_usage"]["scope"],
        "current_main_daemon_session_only"
    );

    // The operator CLI sees the daemon's process metrics even though the
    // workspace cannot read the daemon's status file.
    let mut snapshot = picochili::status::StatusSnapshot::new(&config, &config_file);
    snapshot.pid = std::process::id();
    picochili::status::write_status(&paths.status_path, &snapshot).unwrap();
    let lines = picochili::status::status_lines(Some(&config_file), true).unwrap();
    let cli: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(cli["running"], true);
    assert_eq!(cli["resource_metrics"]["pid"], std::process::id());
    assert!(cli["resource_metrics"]["ram_rss_kib"].as_u64().is_some());
    snapshot.process_start_ticks = Some(0);
    picochili::status::write_status(&paths.status_path, &snapshot).unwrap();
    let stale = picochili::status::status_lines(Some(&config_file), true).unwrap();
    let stale: serde_json::Value = serde_json::from_str(&stale[0]).unwrap();
    assert!(
        stale["resource_metrics"].is_null(),
        "reused PID must not be sampled"
    );
}
