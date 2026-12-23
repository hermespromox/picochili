//! Optional `delegate` tool backed by `pico_agent::subagent::SubAgentRunner`.
//!
//! The sub-agent runs on its own thread with a private current-thread Tokio
//! runtime so the synchronous [`pico_agent::ToolExecutor`] surface can drive
//! the async runner without blocking the parent runtime. It reuses the same
//! provider/failover configuration and is restricted to read-only workspace
//! tools by default; delegation tools are always denied by
//! `FilteredToolExecutor`. No approval is required because the default tool set
//! is read-only.

use std::sync::{mpsc, Arc, Mutex};

use pico_agent::subagent::{
    is_delegation_tool_name, DelegationBudget, RunControl, SubAgentCheckpoint, SubAgentRunner,
    SubAgentSpec, SubAgentStop, DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES, MAX_SUBAGENT_TURNS,
};
use pico_agent::turn::bound_tool_output;
use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec};
use serde_json::{json, Value};

use crate::adapters::{build_model_client_for, http_client_with_ca};
use crate::agent_tools::build_agent_tools;
use crate::approvals::WriteGate;
use crate::config::Config;
use crate::paths::RuntimePaths;

/// Default read-only workspace tools exposed to a delegated sub-agent.
pub const DEFAULT_READ_ONLY_TOOLS: [&str; 4] =
    ["read_file", "list_dir", "session_search", "status"];

/// Maximum bytes of delegated output returned to the parent model.
pub const MAX_DELEGATE_OUTPUT_BYTES: usize = 8192;

const DELEGATE_SYSTEM_PROMPT: &str =
    "You are a delegated read-only sub-agent working for PicoChili. \
Complete the assigned task using only the provided tools, do not attempt to delegate further, and \
finish with a concise summary of findings.";

/// Tool specification for the `delegate` tool.
pub fn delegate_spec() -> ToolSpec {
    ToolSpec::new(
        "delegate",
        "Delegate a bounded read-only research task to a sub-agent and return its concise summary.",
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Optional sub-agent name"},
                "task": {"type": "string", "description": "Task for the sub-agent"}
            },
            "required": ["task"]
        }),
    )
}

/// Resolve the sub-agent tool allowlist and turn budget from config.
pub fn subagent_spec_from_config(config: &Config, name: &str) -> SubAgentSpec {
    let sub = &config.tools.subagent;
    let max_turns = sub.max_turns.clamp(1, MAX_SUBAGENT_TURNS);
    let allowed: Vec<String> = if sub.allowed_tools.is_empty() {
        DEFAULT_READ_ONLY_TOOLS
            .iter()
            .map(|tool| (*tool).to_string())
            .collect()
    } else {
        sub.allowed_tools
            .iter()
            .filter(|tool| !is_delegation_tool_name(tool))
            .cloned()
            .collect()
    };
    SubAgentSpec::new(name, DELEGATE_SYSTEM_PROMPT)
        .with_max_turns(max_turns)
        .with_allowed_tools(allowed)
        .with_max_output_bytes(DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES)
}

fn parse_delegate_args(arguments_json: &str) -> Result<(String, String), String> {
    let value: Value = serde_json::from_str(arguments_json)
        .map_err(|e| format!("invalid delegate arguments JSON: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "delegate arguments must be a JSON object".to_string())?;
    let task = object
        .get("task")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|task| !task.is_empty())
        .ok_or_else(|| "delegate requires a non-empty `task` string".to_string())?;
    if task.len() > pico_agent::context::MAX_USER_INPUT_BYTES {
        return Err("delegate `task` exceeds the user input limit".to_string());
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("subagent")
        .to_string();
    Ok((name, task.to_string()))
}

pub(crate) struct WorkerOutcome {
    pub(crate) summary: String,
    pub(crate) turns: u32,
    pub(crate) tool_calls: u32,
    pub(crate) stopped: SubAgentStop,
}

/// Real durable-registry backend: runs one sub-agent job through the existing
/// sub-agent/turn pipeline with read-only tools and the configured bounds.
pub struct RealAgentRunBackend {
    config: Config,
    paths: RuntimePaths,
}

impl RealAgentRunBackend {
    pub fn new(config: Config, paths: RuntimePaths) -> Self {
        Self { config, paths }
    }
}

impl crate::agent_runs::AgentRunBackend for RealAgentRunBackend {
    fn run(&self, job: crate::agent_runs::AgentRunJob) -> crate::agent_runs::AgentRunOutcome {
        let crate::agent_runs::AgentRunJob {
            name,
            task,
            spec,
            cancel,
            steer,
            resume,
            timeout_secs,
            progress,
            on_checkpoint,
            on_steer_applied,
            ..
        } = job;
        let max_turns = self
            .config
            .tools
            .subagent
            .max_turns
            .clamp(1, MAX_SUBAGENT_TURNS);
        let max_calls = self.config.tools.subagent.max_total_tool_calls.max(1);
        let control = RunControl {
            cancel,
            steer,
            deadline: None,
            resume,
        };
        let mut on_checkpoint_hook = |checkpoint: &SubAgentCheckpoint| {
            progress(crate::agent_runs::AgentProgress {
                turns: checkpoint.turns,
                tool_calls: checkpoint.tool_calls,
                last_tool: checkpoint.last_tool.clone(),
                blocked: false,
            });
            on_checkpoint(checkpoint.clone());
        };
        let mut on_steer_hook = |seq: u64| on_steer_applied(seq);
        match run_subagent_controlled(
            &self.config,
            &self.paths,
            &spec,
            &task,
            max_turns,
            max_calls,
            control,
            Some(timeout_secs),
            &mut on_checkpoint_hook,
            &mut on_steer_hook,
        ) {
            Ok(outcome) => crate::agent_runs::AgentRunOutcome::from_subagent(
                pico_agent::subagent::SubAgentResult {
                    name,
                    summary: outcome.summary,
                    turns: outcome.turns,
                    tool_calls: outcome.tool_calls,
                    stopped: outcome.stopped,
                },
            ),
            Err(message) => crate::agent_runs::AgentRunOutcome {
                status: crate::agent_runs::AgentRunStatus::Failed,
                summary: String::new(),
                turns: 0,
                tool_calls: 0,
                last_tool: None,
                terminal_reason: Some(message),
            },
        }
    }
}

/// Run a sub-agent task synchronously through the existing sub-agent/turn
/// pipeline with read-only tools, returning the bounded formatted summary.
pub(crate) fn execute_subagent(
    config: &Config,
    paths: &RuntimePaths,
    name: &str,
    task: &str,
    spec: &SubAgentSpec,
) -> Result<String, String> {
    let max_turns = config.tools.subagent.max_turns.clamp(1, MAX_SUBAGENT_TURNS);
    let max_calls = config.tools.subagent.max_total_tool_calls.max(1);
    let spec = spec.clone();

    let mut worker_config = config.clone();
    worker_config.tools.subagent.enabled = false;
    worker_config.tools.orchestra.enabled = false;
    worker_config.mcp.servers.clear();

    let (tx, rx) = mpsc::sync_channel::<Result<WorkerOutcome, String>>(1);
    let thread_name = format!("picochili-subagent-{name}");
    let paths_owned = paths.clone();
    let task = task.to_string();
    let spawned = std::thread::Builder::new()
        .name(thread_name.chars().take(32).collect())
        .spawn(move || {
            let outcome = run_subagent_job(
                &worker_config,
                &paths_owned,
                &spec,
                &task,
                max_turns,
                max_calls,
                None,
            );
            let _ = tx.send(outcome);
        });
    if let Err(err) = spawned {
        return Err(format!("cannot spawn sub-agent thread: {err}"));
    }
    let outcome = match rx.recv() {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(message)) => return Err(message),
        Err(_) => return Err("sub-agent thread exited unexpectedly".to_string()),
    };
    if let SubAgentStop::Error(message) = &outcome.stopped {
        return Err(format!("sub-agent failed: {message}"));
    }
    let mut text = outcome.summary.clone();
    if !matches!(outcome.stopped, SubAgentStop::Completed) {
        text.push_str(&format!("\n[stopped: {}]", outcome.stopped));
    }
    text.push_str(&format!(
        "\n[turns={} tool_calls={} agent={}]",
        outcome.turns, outcome.tool_calls, name
    ));
    Ok(bound_tool_output(&text, MAX_DELEGATE_OUTPUT_BYTES))
}

/// Run the `delegate` tool synchronously and return a bounded result.
pub fn run_delegate(config: &Config, paths: &RuntimePaths, arguments_json: &str) -> ToolOutcome {
    let (name, task) = match parse_delegate_args(arguments_json) {
        Ok(parsed) => parsed,
        Err(message) => return ToolOutcome::Err(message),
    };
    let spec = subagent_spec_from_config(config, &name);
    match execute_subagent(config, paths, &name, &task, &spec) {
        Ok(text) => ToolOutcome::Ok(text),
        Err(message) => ToolOutcome::Err(message),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_subagent_job(
    config: &Config,
    paths: &RuntimePaths,
    spec: &SubAgentSpec,
    task: &str,
    max_turns: u32,
    max_calls: u32,
    cancel: Option<pico_agent::CancelToken>,
) -> Result<WorkerOutcome, String> {
    let mut on_checkpoint = |_checkpoint: &SubAgentCheckpoint| {};
    let mut on_steer = |_seq: u64| {};
    run_subagent_controlled(
        config,
        paths,
        spec,
        task,
        max_turns,
        max_calls,
        RunControl::new(cancel.unwrap_or_default()),
        None,
        &mut on_checkpoint,
        &mut on_steer,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_subagent_controlled(
    config: &Config,
    paths: &RuntimePaths,
    spec: &SubAgentSpec,
    task: &str,
    max_turns: u32,
    max_calls: u32,
    mut control: RunControl,
    timeout_secs: Option<u64>,
    on_checkpoint: &mut dyn FnMut(&SubAgentCheckpoint),
    on_steer: &mut dyn FnMut(u64),
) -> Result<WorkerOutcome, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot create sub-agent runtime: {e}"))?;
    let http = http_client_with_ca(config.provider.ca_file.as_deref())?;
    let model = runtime.block_on(build_model_client_for(config, &http, None))?;
    let mut tools = build_agent_tools(config, paths, WriteGate::Denied)
        .map_err(|e| format!("cannot build sub-agent tools: {}", e.message))?;
    // A fresh bounded budget is created for every run, including continuations.
    let budget = Arc::new(Mutex::new(DelegationBudget::new(max_turns, max_calls)));
    let runner = SubAgentRunner::new(budget);
    let result = runtime.block_on(async move {
        if let Some(secs) = timeout_secs {
            control.deadline =
                Some(tokio::time::Instant::now() + std::time::Duration::from_secs(secs.max(1)));
        }
        runner
            .run_controlled(
                spec,
                task,
                model.as_ref(),
                &mut tools as &mut dyn ToolExecutor,
                &control,
                on_checkpoint,
                on_steer,
                &mut |_| {},
            )
            .await
    });
    Ok(WorkerOutcome {
        summary: result.summary,
        turns: result.turns,
        tool_calls: result.tool_calls,
        stopped: result.stopped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config(_extra: &str) -> Config {
        let _ = _extra;
        Config::parse_str(
            r#"schema_version = 1
data_dir = "/tmp/picochili-subagent-data"
workspace = "/tmp/picochili-subagent-work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
        )
        .unwrap()
    }

    #[test]
    fn delegate_spec_requires_task_and_is_not_exposed_by_default() {
        let config = base_config("");
        assert!(!config.tools.subagent.enabled);
        let spec = delegate_spec();
        assert_eq!(spec.name, "delegate");
        assert_eq!(spec.parameters["required"], json!(["task"]));
        let sub = subagent_spec_from_config(&config, "worker");
        assert_eq!(sub.max_turns, 4);
        assert_eq!(sub.allowed_tools, DEFAULT_READ_ONLY_TOOLS);
        assert_eq!(sub.max_output_bytes, MAX_DELEGATE_OUTPUT_BYTES);
    }

    #[test]
    fn subagent_config_clamps_turns_and_filters_delegation_tools() {
        let _ = base_config("");
        let config = Config::parse_str(
            r#"schema_version = 1
data_dir = "/tmp/d"
workspace = "/tmp/w"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[tools.subagent]
enabled = true
max_turns = 99
max_total_tool_calls = 7
allowed_tools = ["read_file", "delegate", "spawn_subagent", "status"]
"#,
        )
        .unwrap();
        let spec = subagent_spec_from_config(&config, "worker");
        assert_eq!(spec.max_turns, MAX_SUBAGENT_TURNS);
        assert_eq!(
            spec.allowed_tools,
            vec!["read_file".to_string(), "status".to_string()]
        );
    }

    #[test]
    fn delegate_arguments_require_non_empty_task() {
        assert!(parse_delegate_args(r#"{"task":"do it"}"#).is_ok());
        assert_eq!(
            parse_delegate_args(r#"{"task":" do it ","name":"n"}"#).unwrap(),
            ("n".to_string(), "do it".to_string())
        );
        assert!(parse_delegate_args("{}").is_err());
        assert!(parse_delegate_args(r#"{"task":"  "}"#).is_err());
        assert!(parse_delegate_args("not json").is_err());
        assert!(parse_delegate_args("[]").is_err());
    }
}
