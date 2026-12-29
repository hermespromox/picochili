//! Integration tests of the AIDV tools exposed to the main agent LLM
//! (`aidv_status`, `aidv_start`, `aidv_contract`, `aidv_tickets`, `aidv_run`,
//! `aidv_verify`, `aidv_report`).

#![forbid(unsafe_code)]

use std::path::Path;

use pico_agent::{ToolExecutor, ToolOutcome};
use picochili::agent_tools::build_agent_tools;
use picochili::aidv_chat::current_mission;
use picochili::approvals::WriteGate;
use picochili::config::Config;
use picochili::paths::RuntimePaths;

const BASE_TOML: &str = r#"schema_version = 1
data_dir = "/tmp/picochili-aidv-tools-data"
workspace = "/tmp/picochili-aidv-tools-work"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "/nonexistent/token"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#;

fn test_config(root: &Path) -> Config {
    let text = BASE_TOML
        .replace(
            "/tmp/picochili-aidv-tools-data",
            &root.join("data").display().to_string(),
        )
        .replace(
            "/tmp/picochili-aidv-tools-work",
            &root.join("work").display().to_string(),
        );
    Config::parse_str(&text).expect("valid test config")
}

fn run_git(root: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", root)
        .status()
        .expect("git available for test");
    assert!(status.success(), "git {args:?} failed");
}

fn init_git_workspace(root: &Path) {
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    run_git(&work, &["init", "-q"]);
    run_git(&work, &["config", "user.email", "test@example.com"]);
    run_git(&work, &["config", "user.name", "Test"]);
    std::fs::write(work.join("README.md"), "# test\n").unwrap();
    run_git(&work, &["add", "README.md"]);
    run_git(&work, &["commit", "-q", "-m", "init"]);
}

fn ok_text(outcome: ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Ok(text) => text,
        other => panic!("expected Ok, got {other:?}"),
    }
}

fn err_text(outcome: ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Err(message) => message,
        other => panic!("expected Err, got {other:?}"),
    }
}

fn start_mission(tools: &mut picochili::agent_tools::AgentTools, request: &str) -> String {
    let args = serde_json::json!({"request": request}).to_string();
    let text = ok_text(tools.execute("aidv_start", &args));
    let value: serde_json::Value = serde_json::from_str(&text).expect("aidv_start returns JSON");
    assert_eq!(value["state"], "Ask");
    assert!(value["next"]
        .as_str()
        .unwrap_or_default()
        .contains("numbered questions"));
    value["mission_id"].as_str().unwrap().to_string()
}

#[test]
fn aidv_specs_are_registered_and_mutating_ones_gated_in_read_only_turns() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path());
    let paths = RuntimePaths::from_config(&config);

    let auto = build_agent_tools(&config, &paths, WriteGate::AutoApprove).unwrap();
    let names: Vec<String> = pico_agent::ToolExecutor::specs(&auto)
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    for expected in [
        "aidv_status",
        "aidv_start",
        "aidv_contract",
        "aidv_tickets",
        "aidv_run",
        "aidv_verify",
        "aidv_report",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing {expected}: {names:?}"
        );
    }

    let mut denied = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
    let denied_names: Vec<String> = pico_agent::ToolExecutor::specs(&denied)
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    for read_only in ["aidv_status", "aidv_report"] {
        assert!(
            denied_names.iter().any(|name| name == read_only),
            "read-only {read_only} must stay available: {denied_names:?}"
        );
    }
    for mutating in [
        "aidv_start",
        "aidv_contract",
        "aidv_tickets",
        "aidv_run",
        "aidv_verify",
    ] {
        assert!(
            !denied_names.iter().any(|name| name == mutating),
            "mutating {mutating} must be hidden in write-denied turns: {denied_names:?}"
        );
    }
    let outcome = denied.execute("aidv_start", r#"{"request":"x"}"#);
    assert!(
        matches!(outcome, ToolOutcome::Denied(_)),
        "expected denial, got {outcome:?}"
    );
}

#[test]
fn aidv_status_reports_no_active_mission_without_creating_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path());
    let paths = RuntimePaths::from_config(&config);
    let mut tools = build_agent_tools(&config, &paths, WriteGate::Denied).unwrap();
    let text = ok_text(tools.execute("aidv_status", "{}"));
    assert_eq!(text, "no active AIDV mission");
    assert!(
        !config.data_dir.join("aidv").exists(),
        "read-only status must not create the AIDV store"
    );
}

#[test]
fn aidv_tools_drive_a_mission_from_ask_to_do() {
    let tmp = tempfile::tempdir().unwrap();
    init_git_workspace(tmp.path());
    let config = test_config(tmp.path());
    let paths = RuntimePaths::from_config(&config);
    let mut tools = build_agent_tools(&config, &paths, WriteGate::AutoApprove).unwrap();

    let mission_id = start_mission(&mut tools, "Add CSV export");
    assert!(mission_id.starts_with("M-"), "{mission_id}");
    let store_root = config.data_dir.join("aidv");
    assert_eq!(
        current_mission(&store_root, "42", "77").as_deref(),
        Some(mission_id.as_str())
    );
    let status = ok_text(tools.execute("aidv_status", "{}"));
    assert!(status.contains(&mission_id), "{status}");
    assert!(status.contains("state: Ask"), "{status}");

    let contract_args = serde_json::json!({
        "mission_id": mission_id,
        "goal": "Export data to CSV",
        "decisions": [{"id": "D1", "text": "Comma separator"}],
        "exclusions": [],
        "assumptions": ["UTF-8 input"],
        "criteria": [{"id": "AC-01", "text": "A CSV export is produced"}],
        "required_checks": [{"id": "tests", "description": "Run tests", "command": "true"}]
    })
    .to_string();
    let contract_text = ok_text(tools.execute("aidv_contract", &contract_args));
    let contract: serde_json::Value =
        serde_json::from_str(&contract_text).expect("aidv_contract returns JSON");
    assert_eq!(contract["state"], "Itemize");
    assert_eq!(contract["contract"]["criteria"], 1);
    let status = ok_text(tools.execute("aidv_status", "{}"));
    assert!(status.contains("state: Itemize"), "{status}");
    assert!(status.contains("Export data to CSV"), "{status}");

    let tickets_args = serde_json::json!({
        "mission_id": mission_id,
        "tickets": [{
            "id": "T1",
            "title": "Implement CSV export",
            "depends_on": [],
            "criteria_ids": ["AC-01"]
        }]
    })
    .to_string();
    let tickets_text = ok_text(tools.execute("aidv_tickets", &tickets_args));
    let tickets: serde_json::Value =
        serde_json::from_str(&tickets_text).expect("aidv_tickets returns JSON");
    assert_eq!(tickets["state"], "Do");
    assert_eq!(tickets["tickets"][0]["id"], "T1");
    let status = ok_text(tools.execute("aidv_status", "{}"));
    assert!(status.contains("state: Do"), "{status}");
    assert!(status.contains("T1"), "{status}");
}

#[test]
fn aidv_contract_validation_errors_leave_the_mission_in_ask() {
    let tmp = tempfile::tempdir().unwrap();
    init_git_workspace(tmp.path());
    let config = test_config(tmp.path());
    let paths = RuntimePaths::from_config(&config);
    let mut tools = build_agent_tools(&config, &paths, WriteGate::AutoApprove).unwrap();
    let mission_id = start_mission(&mut tools, "Contract validation");

    let empty_goal = serde_json::json!({
        "mission_id": mission_id,
        "goal": "",
        "criteria": [{"id": "AC-01", "text": "criterion"}],
        "required_checks": [{"id": "tests", "description": "Run tests", "command": "true"}]
    })
    .to_string();
    let error = err_text(tools.execute("aidv_contract", &empty_goal));
    assert!(error.contains("EmptyGoal"), "{error}");
    assert!(ok_text(tools.execute("aidv_status", "{}")).contains("state: Ask"));

    let duplicate_criterion = serde_json::json!({
        "mission_id": mission_id,
        "goal": "Some goal",
        "criteria": [
            {"id": "AC-01", "text": "first"},
            {"id": "AC-01", "text": "second"}
        ],
        "required_checks": [{"id": "tests", "description": "Run tests", "command": "true"}]
    })
    .to_string();
    let error = err_text(tools.execute("aidv_contract", &duplicate_criterion));
    assert!(error.contains("DuplicateCriterionId"), "{error}");
    assert!(ok_text(tools.execute("aidv_status", "{}")).contains("state: Ask"));
}

#[test]
fn aidv_start_requires_a_git_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("work")).unwrap();
    let config = test_config(tmp.path());
    let paths = RuntimePaths::from_config(&config);
    let mut tools = build_agent_tools(&config, &paths, WriteGate::AutoApprove).unwrap();
    let error = err_text(tools.execute("aidv_start", r#"{"request":"No git here"}"#));
    assert!(error.contains("git init"), "{error}");
}

#[test]
fn aidv_report_renders_the_mission_state() {
    let tmp = tempfile::tempdir().unwrap();
    init_git_workspace(tmp.path());
    let config = test_config(tmp.path());
    let paths = RuntimePaths::from_config(&config);
    let mut tools = build_agent_tools(&config, &paths, WriteGate::AutoApprove).unwrap();
    let mission_id = start_mission(&mut tools, "Report mission");

    let args = serde_json::json!({"mission_id": mission_id}).to_string();
    let report = ok_text(tools.execute("aidv_report", &args));
    assert!(report.contains(&mission_id), "{report}");
    assert!(report.contains("State: Ask"), "{report}");
}
