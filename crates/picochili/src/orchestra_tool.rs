//! Optional `delegate_agents` tool backed by `pico_agent::orchestrator`.
//!
//! Each orchestrated agent runs through the existing sub-agent/turn pipeline
//! (`crate::subagent_tool::execute_subagent`) with read-only workspace tools and
//! bounded turns from `[tools.subagent]`. Configuration lives under
//! `[tools.orchestra]`.

use pico_agent::orchestrator::{
    admit_concurrency, AdmissionDecision, AgentRunner, ExecutionProfile, FailurePolicy,
    OrchestratedAgent, OrchestrationPlan, OrchestrationResult, Orchestrator, OrchestratorMode,
    CHILD_WALL_TIME_MS, MAX_ORCHESTRATED_AGENTS,
};
use pico_agent::resources::{Reservation, ResourceLimits, ResourcePool, UNLIMITED};
use pico_agent::subagent::{
    DelegationBudget, DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES, MAX_SUBAGENT_TURNS,
};
use pico_agent::{ToolOutcome, ToolSpec};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

use crate::approvals::WriteGate;
use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::subagent_tool::{execute_subagent, subagent_spec_from_config, DelegateRequest};

/// Maximum byte length of an orchestrated agent name.
pub const MAX_AGENT_NAME_BYTES: usize = 32;
/// Maximum byte length of an orchestrated agent prompt.
pub const MAX_AGENT_PROMPT_BYTES: usize = 2048;

/// Tool specification for `delegate_agents`.
pub fn delegate_agents_spec() -> ToolSpec {
    ToolSpec::new(
        "delegate_agents",
        "Delegate a bounded set of read-only research tasks to multiple sub-agents and return their outcomes.",
        json!({
            "type": "object",
            "properties": {
                "agents": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_ORCHESTRATED_AGENTS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "Agent name ([a-z0-9_-]{1,32})"},
                            "prompt": {"type": "string", "description": "Task prompt (<= 2048 bytes)"},
                            "profile": {"type": "string", "description": "Optional named, versioned agent profile"},
                            "toolset": {"type": "string", "enum": ["read_only", "research", "reviewer", "engineering"]},
                            "model": {"type": "string", "description": "Optional authorized model override"},
                            "provider": {"type": "string", "description": "Optional authorized provider identity"},
                            "workspace_subdir": {"type": "string", "description": "Optional confined workspace subdirectory"},
                            "cwd": {"type": "string", "description": "Optional confined child working directory"},
                            "session_id": {"type": "string", "description": "Optional isolated child session id"}
                        },
                        "required": ["name", "prompt"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["agents"],
            "additionalProperties": false
        }),
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentEntry {
    name: String,
    prompt: String,
    #[serde(default)]
    toolset: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    workspace_subdir: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentsArgs {
    agents: Vec<AgentEntry>,
}

fn valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_AGENT_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn validate_agent_prompt(index: usize, prompt: &str) -> Result<(), String> {
    if prompt.trim().is_empty() {
        return Err(format!("agents[{index}].prompt must not be empty"));
    }
    if prompt.len() > MAX_AGENT_PROMPT_BYTES {
        return Err(format!(
            "agents[{index}].prompt is {} bytes, limit is {MAX_AGENT_PROMPT_BYTES}",
            prompt.len()
        ));
    }
    Ok(())
}

/// Parse and validate `delegate_agents` arguments, including typed per-run
/// toolset/provider/model/workspace fields.
pub fn parse_agents_requests(
    arguments_json: &str,
    max_agents: usize,
) -> Result<Vec<DelegateRequest>, String> {
    if arguments_json.len() > pico_tools::schema::MAX_ARGS_BYTES {
        return Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            arguments_json.len(),
            pico_tools::schema::MAX_ARGS_BYTES
        ));
    }
    let args: AgentsArgs = serde_json::from_str(arguments_json)
        .map_err(|err| format!("invalid delegate_agents arguments: {err}"))?;
    let max_agents = max_agents.min(MAX_ORCHESTRATED_AGENTS);
    if args.agents.is_empty() {
        return Err("delegate_agents requires at least one agent".to_string());
    }
    if args.agents.len() > max_agents {
        return Err(format!(
            "delegate_agents accepts at most {max_agents} agents (got {})",
            args.agents.len()
        ));
    }
    let mut parsed = Vec::with_capacity(args.agents.len());
    for (index, agent) in args.agents.into_iter().enumerate() {
        if !valid_agent_name(&agent.name) {
            return Err(format!(
                "agents[{index}].name must match [a-z0-9_-]{{1,{MAX_AGENT_NAME_BYTES}}}: {:?}",
                agent.name
            ));
        }
        validate_agent_prompt(index, &agent.prompt)?;
        let toolset = match agent.toolset.as_deref() {
            Some(value) => pico_agent::subagent::AgentToolset::parse(value)
                .ok_or_else(|| format!("agents[{index}].toolset `{value}` is not recognized"))?,
            None => pico_agent::subagent::AgentToolset::ReadOnly,
        };
        parsed.push(DelegateRequest {
            name: agent.name,
            task: agent.prompt,
            toolset,
            explicit_toolset: agent.toolset.is_some(),
            model: agent.model.filter(|value| !value.trim().is_empty()),
            provider: agent.provider.filter(|value| !value.trim().is_empty()),
            workspace_subdir: agent.workspace_subdir,
            cwd_subdir: agent.cwd,
            session_id: agent.session_id,
            profile: agent.profile.filter(|value| !value.trim().is_empty()),
        });
    }
    Ok(parsed)
}

/// Parse and validate `delegate_agents` arguments, returning `(name, prompt)`.
pub fn parse_agents_args(
    arguments_json: &str,
    max_agents: usize,
) -> Result<Vec<(String, String)>, String> {
    let requests = parse_agents_requests(arguments_json, max_agents)?;
    Ok(requests
        .into_iter()
        .map(|request| (request.name, request.task))
        .collect())
}

fn mode_from_config(config: &Config) -> OrchestratorMode {
    match config.tools.orchestra.mode.as_str() {
        "sequential" => OrchestratorMode::Sequential,
        _ => OrchestratorMode::Parallel,
    }
}

fn failure_policy_from_config(config: &Config) -> FailurePolicy {
    match config.tools.orchestra.failure_policy.as_str() {
        "fail_fast" => FailurePolicy::FailFast,
        _ => FailurePolicy::ContinueOnError,
    }
}

/// Build an orchestration plan from validated agents and configuration.
pub fn build_plan(config: &Config, agents: Vec<(String, String)>) -> OrchestrationPlan {
    let requests: Vec<DelegateRequest> = agents
        .into_iter()
        .map(|(name, task)| DelegateRequest {
            name,
            task,
            toolset: pico_agent::subagent::AgentToolset::ReadOnly,
            ..DelegateRequest::default()
        })
        .collect();
    build_plan_from_requests(config, requests.clone()).unwrap_or_else(|_| {
        let max_turns = config.tools.subagent.max_turns.clamp(1, MAX_SUBAGENT_TURNS);
        let max_calls = config.tools.subagent.max_total_tool_calls.max(1);
        let count = requests.len() as u32;
        let entries = requests
            .into_iter()
            .map(|request| {
                let spec = subagent_spec_from_config(config, &request.name);
                OrchestratedAgent::new(request.name, request.task, spec)
            })
            .collect();
        OrchestrationPlan::new(
            entries,
            mode_from_config(config),
            failure_policy_from_config(config),
            DelegationBudget::new(
                max_turns.saturating_mul(count),
                max_calls.saturating_mul(count),
            ),
        )
    })
}

/// Build a validated plan from typed per-run requests. Authorization failures
/// are returned before any child starts.
pub fn build_plan_from_requests(
    config: &Config,
    agents: Vec<DelegateRequest>,
) -> Result<OrchestrationPlan, String> {
    if agents.iter().any(|agent| agent.profile.is_some()) {
        return Err("profile-routed requests require runtime paths".to_string());
    }
    build_plan_resolved(
        config,
        agents.into_iter().map(|agent| (agent, None)).collect(),
    )
}

/// Build a validated plan resolving named profiles through the persistent
/// profile store. Disabled, unknown or invalid profiles fail closed before any
/// child starts; explicit request fields that conflict or widen are refused.
pub fn build_plan_from_requests_with_profiles(
    config: &Config,
    paths: &RuntimePaths,
    agents: Vec<DelegateRequest>,
) -> Result<OrchestrationPlan, String> {
    let store = if agents.iter().any(|agent| agent.profile.is_some()) {
        Some(crate::agent_profiles::ProfileStore::new(&paths.data_dir)?)
    } else {
        None
    };
    let mut resolved = Vec::with_capacity(agents.len());
    for request in agents {
        let (request, profile) = match &store {
            Some(store) => store.apply_to_request(config, &request)?,
            None => (request, None),
        };
        resolved.push((request, profile));
    }
    build_plan_resolved(config, resolved)
}

fn build_plan_resolved(
    config: &Config,
    agents: Vec<(
        DelegateRequest,
        Option<crate::agent_profiles::ResolvedProfile>,
    )>,
) -> Result<OrchestrationPlan, String> {
    let max_turns = config.tools.subagent.max_turns.clamp(1, MAX_SUBAGENT_TURNS);
    let max_calls = config.tools.subagent.max_total_tool_calls.max(1);
    let count = agents.len() as u32;
    let budget = DelegationBudget::new(
        max_turns.saturating_mul(count),
        max_calls.saturating_mul(count),
    );
    let mut entries = Vec::with_capacity(agents.len());
    for (request, profile) in agents {
        let spec = crate::subagent_tool::subagent_spec_from_resolved(
            config,
            &request,
            None,
            profile.as_ref(),
        )?;
        entries.push(OrchestratedAgent::new(request.name, request.task, spec));
    }
    Ok(OrchestrationPlan::new(
        entries,
        mode_from_config(config),
        failure_policy_from_config(config),
        budget,
    ))
}

/// Execute a plan with an injected runner and map outcomes to the tool JSON.
#[cfg(test)]
pub(crate) fn execute_plan_with_runner(
    plan: OrchestrationPlan,
    runner: &dyn AgentRunner,
) -> ToolOutcome {
    let result = Orchestrator::run(plan, runner);
    orchestration_result_to_outcome(&result, None, &[])
}

fn profile_for<'a>(profiles: &'a [(String, Option<String>)], name: &str) -> Option<&'a str> {
    profiles
        .iter()
        .find(|(agent, _)| agent == name)
        .and_then(|(_, profile)| profile.as_deref())
}

fn orchestration_result_to_outcome(
    result: &OrchestrationResult,
    task_ref: Option<&str>,
    profiles: &[(String, Option<String>)],
) -> ToolOutcome {
    let outcomes: Vec<Value> = result
        .outcomes
        .iter()
        .map(|outcome| {
            let profile = profile_for(profiles, &outcome.name);
            let result_ref =
                task_ref.map(|task| crate::agent_profiles::result_reference(task, &outcome.name));
            json!({
                "name": outcome.name,
                "ok": outcome.ok,
                "summary": outcome.summary,
                "error": outcome.error,
                "profile": profile,
                "result_ref": result_ref,
            })
        })
        .collect();
    let skipped: Vec<Value> = result
        .skipped
        .iter()
        .map(|skipped| {
            let profile = profile_for(profiles, &skipped.name);
            let result_ref =
                task_ref.map(|task| crate::agent_profiles::result_reference(task, &skipped.name));
            json!({
                "name": skipped.name,
                "skipped": true,
                "reason": skipped.reason,
                "profile": profile,
                "result_ref": result_ref,
            })
        })
        .collect();
    ToolOutcome::Ok(
        json!({
            "outcomes": outcomes,
            "skipped": skipped,
            "running": result.running_at_end,
            "task_ref": task_ref,
        })
        .to_string(),
    )
}

/// Read available system RAM from `/proc/meminfo` (Linux). Returns `None` on
/// platforms without it so admission falls back to the configured profile.
pub fn available_ram_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

/// Build parent-wide resource limits from config for all delegate/child calls in
/// one turn. The pool caps total turns/calls/bytes/tokens/wall-time/concurrency.
pub fn pool_limits_from_config(config: &Config) -> ResourceLimits {
    let max_agents = config
        .tools
        .orchestra
        .max_agents
        .clamp(1, MAX_ORCHESTRATED_AGENTS) as u64;
    let per_child_turns = u64::from(config.tools.subagent.max_turns.clamp(1, MAX_SUBAGENT_TURNS));
    let per_child_calls = u64::from(config.tools.subagent.max_total_tool_calls.max(1));
    let max_turns = per_child_turns.saturating_mul(max_agents).max(1);
    ResourceLimits {
        max_turns,
        max_tool_calls: per_child_calls.saturating_mul(max_agents).max(1),
        max_output_bytes: (DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES as u64).saturating_mul(max_agents),
        max_estimated_tokens: max_turns.saturating_mul(512),
        max_actual_tokens: max_turns.saturating_mul(512),
        max_spend_micros: UNLIMITED,
        max_wall_time_ms: max_agents.saturating_mul(CHILD_WALL_TIME_MS).max(1),
        max_concurrency: config.tools.orchestra.max_parallel.max(1),
    }
}

/// Dynamic admission for one plan using the configured profile and available
/// RAM (injected for deterministic tests; production passes `/proc/meminfo`).
pub fn admission_for_ram(
    config: &Config,
    requested_concurrency: usize,
    available_ram: Option<u64>,
) -> Result<AdmissionDecision, String> {
    let profile = ExecutionProfile::from_max_parallel(config.tools.orchestra.max_parallel)?;
    Ok(admit_concurrency(
        profile,
        requested_concurrency,
        available_ram,
    ))
}

struct SubagentRunnerAdapter {
    config: Config,
    paths: RuntimePaths,
    gate: WriteGate,
}

impl AgentRunner for SubagentRunnerAdapter {
    fn run(&self, agent: &OrchestratedAgent) -> Result<String, String> {
        execute_subagent(
            &self.config,
            &self.paths,
            &agent.name,
            &agent.prompt,
            &agent.spec,
            &self.gate,
            None,
        )
    }

    fn run_reserved(
        &self,
        agent: &OrchestratedAgent,
        reservation: Option<Arc<Mutex<Reservation>>>,
    ) -> Result<String, String> {
        execute_subagent(
            &self.config,
            &self.paths,
            &agent.name,
            &agent.prompt,
            &agent.spec,
            &self.gate,
            reservation,
        )
    }
}

/// `ToolExecutor` exposing `delegate_agents`.
pub struct DelegateAgentsTool {
    config: Config,
    paths: RuntimePaths,
    gate: WriteGate,
    pool: Arc<ResourcePool>,
}

impl DelegateAgentsTool {
    pub fn new(config: &Config, paths: &RuntimePaths) -> Self {
        Self::new_with_gate(config, paths, WriteGate::Denied)
    }

    pub fn new_with_gate(config: &Config, paths: &RuntimePaths, gate: WriteGate) -> Self {
        let pool = Arc::new(ResourcePool::new(pool_limits_from_config(config)));
        Self {
            config: config.clone(),
            paths: paths.clone(),
            gate,
            pool,
        }
    }

    /// Shared parent-wide resource pool used across repeated delegate calls.
    pub fn pool(&self) -> Arc<ResourcePool> {
        Arc::clone(&self.pool)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        vec![delegate_agents_spec()]
    }

    pub fn execute(&self, name: &str, arguments_json: &str) -> ToolOutcome {
        if name != "delegate_agents" {
            return ToolOutcome::Denied(format!("tool `{name}` is not available"));
        }
        if !self.config.tools.orchestra.enabled {
            return ToolOutcome::Denied("delegate_agents tool is disabled".to_string());
        }
        let requests =
            match parse_agents_requests(arguments_json, self.config.tools.orchestra.max_agents) {
                Ok(requests) => requests,
                Err(message) => return ToolOutcome::Err(message),
            };
        let plan = match build_plan_from_requests_with_profiles(&self.config, &self.paths, requests)
        {
            Ok(plan) => plan,
            Err(message) => return ToolOutcome::Denied(message),
        };
        if let Err(message) = plan.validate_for(self.config.tools.orchestra.max_agents) {
            return ToolOutcome::Err(message);
        }
        let requested = match plan.mode {
            OrchestratorMode::Sequential => 1,
            OrchestratorMode::Parallel => self.config.tools.orchestra.max_parallel.max(1),
        };
        let admission = match admission_for_ram(&self.config, requested, available_ram_bytes()) {
            Ok(admission) => admission,
            Err(message) => return ToolOutcome::Denied(message),
        };
        let runner = SubagentRunnerAdapter {
            config: self.config.clone(),
            paths: self.paths.clone(),
            gate: self.gate.clone(),
        };
        let task_ref = crate::agent_profiles::new_task_ref("plan");
        let profiles: Vec<(String, Option<String>)> = plan
            .agents
            .iter()
            .map(|agent| (agent.name.clone(), agent.spec.profile.clone()))
            .collect();
        let result = Orchestrator::run_admitted(plan, &runner, Arc::clone(&self.pool), admission);
        if let Ok(store) = crate::agent_profiles::ProfileStore::new(&self.paths.data_dir) {
            for outcome in &result.outcomes {
                if let Some(profile) = profile_for(&profiles, &outcome.name) {
                    let result_ref =
                        crate::agent_profiles::result_reference(&task_ref, &outcome.name);
                    let _ = store.record_link(
                        profile,
                        &task_ref,
                        "isolated",
                        &result_ref,
                        if outcome.ok { "completed" } else { "failed" },
                    );
                }
            }
            for skipped in &result.skipped {
                if let Some(profile) = profile_for(&profiles, &skipped.name) {
                    let result_ref =
                        crate::agent_profiles::result_reference(&task_ref, &skipped.name);
                    let _ =
                        store.record_link(profile, &task_ref, "isolated", &result_ref, "skipped");
                }
            }
        }
        orchestration_result_to_outcome(&result, Some(&task_ref), &profiles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pico_agent::orchestrator::{AgentOutcome, SkippedAgent};
    use pico_agent::subagent::SubAgentSpec;
    use std::collections::HashSet;

    fn config(extra: &str) -> Config {
        Config::parse_str(&format!(
            r#"schema_version = 1
data_dir = "/tmp/orchestra-data"
workspace = "/tmp/orchestra-work"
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
{extra}
"#
        ))
        .unwrap()
    }

    struct FakeRunner {
        fail: HashSet<String>,
    }

    impl AgentRunner for FakeRunner {
        fn run(&self, agent: &OrchestratedAgent) -> Result<String, String> {
            if self.fail.contains(&agent.name) {
                Err(format!("boom:{}", agent.name))
            } else {
                Ok(format!("ok:{}:{}", agent.name, agent.prompt))
            }
        }
    }

    #[test]
    fn args_validation_enforces_counts_names_and_prompts() {
        assert_eq!(
            parse_agents_args(r#"{"agents":[{"name":"alpha_1","prompt":"look"}]}"#, 4).unwrap(),
            vec![("alpha_1".to_string(), "look".to_string())]
        );
        for bad in [
            r#"{}"#,
            r#"{"agents":[]}"#,
            r#"{"agents":[{"name":"a","prompt":"x"}],"extra":1}"#,
            r#"{"agents":[{"name":"a","prompt":"x","extra":1}]}"#,
            r#"{"agents":[{"name":"UPPER","prompt":"x"}]}"#,
            r#"{"agents":[{"name":"has space","prompt":"x"}]}"#,
            r#"{"agents":[{"name":"","prompt":"x"}]}"#,
            r#"{"agents":[{"name":"abcdefghijklmnopqrstuvwxyz1234567","prompt":"x"}]}"#,
            r#"{"agents":[{"name":"a","prompt":"   "}]}"#,
            r#"{"agents":[{"name":"a"}]}"#,
            r#"not json"#,
        ] {
            assert!(parse_agents_args(bad, 4).is_err(), "accepted {bad}");
        }
        let too_long = format!(
            r#"{{"agents":[{{"name":"a","prompt":"{}"}}]}}"#,
            "x".repeat(2049)
        );
        assert!(parse_agents_args(&too_long, 4).is_err());
        let two = r#"{"agents":[{"name":"a","prompt":"x"},{"name":"b","prompt":"y"}]}"#;
        assert!(parse_agents_args(two, 1).is_err());
        assert_eq!(parse_agents_args(two, 2).unwrap().len(), 2);
    }

    #[test]
    fn plan_maps_config_mode_policy_and_read_only_spec() {
        let cfg = config(
            r#"[tools.orchestra]
enabled = true
max_agents = 3
mode = "sequential"
failure_policy = "fail_fast"
[tools.subagent]
max_turns = 2
max_total_tool_calls = 5
"#,
        );
        let plan = build_plan(
            &cfg,
            vec![
                ("a".to_string(), "one".to_string()),
                ("b".to_string(), "two".to_string()),
            ],
        );
        assert_eq!(plan.mode, OrchestratorMode::Sequential);
        assert_eq!(plan.failure_policy, FailurePolicy::FailFast);
        let mut budget = plan.budget.clone();
        // 2 agents * 2 turns = 4 shared turns; one turn is consumed per agent.
        assert!(budget.try_consume_turn());
        assert_eq!(plan.agents[0].name, "a");
        assert_eq!(plan.agents[0].prompt, "one");
        assert_eq!(plan.agents[0].spec, subagent_spec_from_config(&cfg, "a"));
        assert_eq!(
            plan.agents[0].spec.allowed_tools,
            crate::subagent_tool::DEFAULT_READ_ONLY_TOOLS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn fake_runner_outcomes_map_to_json() {
        let plan = OrchestrationPlan::new(
            vec![
                OrchestratedAgent::new("a", "one", SubAgentSpec::new("a", "sys")),
                OrchestratedAgent::new("b", "two", SubAgentSpec::new("b", "sys")),
            ],
            OrchestratorMode::Sequential,
            FailurePolicy::ContinueOnError,
            DelegationBudget::new(10, 10),
        );
        let runner = FakeRunner {
            fail: ["b".to_string()].into_iter().collect(),
        };
        let outcome = execute_plan_with_runner(plan, &runner);
        let ToolOutcome::Ok(text) = outcome else {
            panic!("expected Ok, got {outcome:?}");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        let outcomes = value["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0]["name"], "a");
        assert_eq!(outcomes[0]["ok"], true);
        assert_eq!(outcomes[0]["summary"], "ok:a:one");
        assert!(outcomes[0]["error"].is_null());
        assert_eq!(outcomes[1]["name"], "b");
        assert_eq!(outcomes[1]["ok"], false);
        assert_eq!(outcomes[1]["summary"], "");
        assert_eq!(outcomes[1]["error"], "boom:b");
    }

    #[test]
    fn disabled_tool_denies_and_spec_has_expected_shape() {
        let cfg = config("");
        assert!(!cfg.tools.orchestra.enabled);
        assert_eq!(cfg.tools.orchestra.max_agents, 4);
        assert_eq!(cfg.tools.orchestra.max_parallel, 1);
        assert_eq!(cfg.tools.orchestra.mode, "parallel");
        assert_eq!(cfg.tools.orchestra.failure_policy, "continue");
        let paths = RuntimePaths::from_config(&cfg);
        let tool = DelegateAgentsTool::new(&cfg, &paths);
        let outcome = tool.execute(
            "delegate_agents",
            r#"{"agents":[{"name":"a","prompt":"x"}]}"#,
        );
        assert!(matches!(outcome, ToolOutcome::Denied(_)), "{outcome:?}");
        let specs = tool.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "delegate_agents");
        assert_eq!(specs[0].parameters["required"], json!(["agents"]));
        assert_eq!(specs[0].parameters["additionalProperties"], json!(false));
    }

    #[test]
    fn pool_and_admission_follow_configured_profile_and_ram() {
        let minimal = config(
            r#"[tools.orchestra]
enabled = true
max_agents = 4
max_parallel = 1
mode = "parallel"
"#,
        );
        let limits = pool_limits_from_config(&minimal);
        assert_eq!(limits.max_concurrency, 1);
        assert_eq!(limits.max_turns, 16); // 4 agents * 4 turns
        assert_eq!(limits.max_tool_calls, 64);
        let admission = admission_for_ram(&minimal, 4, Some(1024 * 1024 * 1024)).unwrap();
        assert_eq!(admission.admitted_concurrency, 1);
        assert!(admission.sequential_fallback);

        let standard = config(
            r#"[tools.orchestra]
enabled = true
max_agents = 8
max_parallel = 4
mode = "parallel"
"#,
        );
        let limits = pool_limits_from_config(&standard);
        assert_eq!(limits.max_concurrency, 4);
        assert_eq!(limits.max_turns, 32);
        let admitted = admission_for_ram(&standard, 4, Some(1024 * 1024 * 1024)).unwrap();
        assert_eq!(admitted.admitted_concurrency, 4);
        let fallback = admission_for_ram(&standard, 4, Some(20 * 1024 * 1024)).unwrap();
        assert_eq!(fallback.admitted_concurrency, 1);
        assert!(fallback.sequential_fallback);
        let refused = admission_for_ram(&standard, 4, Some(4 * 1024 * 1024)).unwrap();
        assert_eq!(refused.admitted_concurrency, 0);
        assert!(refused.reason.as_deref().unwrap().contains("RAM"));
    }

    #[test]
    fn oversized_plan_is_refused_before_runner_starts() {
        let cfg = config(
            r#"[tools.orchestra]
enabled = true
max_agents = 2
max_parallel = 1
mode = "sequential"
"#,
        );
        let paths = RuntimePaths::from_config(&cfg);
        let tool = DelegateAgentsTool::new(&cfg, &paths);
        let outcome = tool.execute(
            "delegate_agents",
            r#"{"agents":[
                {"name":"a","prompt":"x"},
                {"name":"b","prompt":"y"},
                {"name":"c","prompt":"z"}
            ]}"#,
        );
        let ToolOutcome::Err(message) = outcome else {
            panic!("expected oversized plan error, got {outcome:?}");
        };
        assert!(message.contains("at most 2"), "{message}");
    }

    #[test]
    fn shared_pool_is_reused_across_delegate_calls() {
        let cfg = config(
            r#"[tools.orchestra]
enabled = true
max_agents = 2
max_parallel = 2
mode = "parallel"
"#,
        );
        let paths = RuntimePaths::from_config(&cfg);
        let tool = DelegateAgentsTool::new(&cfg, &paths);
        let pool = tool.pool();
        let reservation = pool
            .reserve(&pico_agent::resources::ResourceRequest {
                turns: 4,
                concurrency: 1,
                ..pico_agent::resources::ResourceRequest::default()
            })
            .unwrap();
        // The tool's shared pool observes the reservation.
        assert_eq!(pool.usage().turns, 4);
        drop(reservation);
        assert_eq!(pool.usage().turns, 0);
        assert_eq!(pool.usage().concurrency, 0);
    }

    #[test]
    fn profile_routed_outcomes_include_bounded_result_references() {
        let result = OrchestrationResult {
            outcomes: vec![
                AgentOutcome {
                    name: "r".to_string(),
                    ok: true,
                    summary: "short finding".to_string(),
                    error: None,
                },
                AgentOutcome {
                    name: "v".to_string(),
                    ok: false,
                    summary: String::new(),
                    error: Some("boom".to_string()),
                },
            ],
            skipped: vec![SkippedAgent {
                name: "s".to_string(),
                reason: "skipped after fail_fast failure at v".to_string(),
            }],
            running_at_end: 0,
        };
        let profiles = vec![
            ("r".to_string(), Some("researcher".to_string())),
            ("v".to_string(), Some("reviewer".to_string())),
            ("s".to_string(), Some("researcher".to_string())),
        ];
        let ToolOutcome::Ok(text) =
            orchestration_result_to_outcome(&result, Some("plan-1"), &profiles)
        else {
            panic!("expected Ok");
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["task_ref"], "plan-1");
        assert_eq!(value["outcomes"][0]["profile"], "researcher");
        assert_eq!(value["outcomes"][0]["result_ref"], "agent://plan-1/r");
        assert_eq!(value["outcomes"][1]["profile"], "reviewer");
        assert_eq!(value["skipped"][0]["name"], "s");
        assert_eq!(
            value["skipped"][0]["reason"],
            "skipped after fail_fast failure at v"
        );
        // Result references avoid copying logs and stay bounded.
        assert!(value["outcomes"][0]["result_ref"].as_str().unwrap().len() <= 160);
        assert!(!text.contains("transcript"));
    }
}
