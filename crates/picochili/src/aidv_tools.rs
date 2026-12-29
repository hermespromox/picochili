//! AIDV tools for the main agent LLM.
//!
//! In AIDV mode the normal LLM turn receives the Ask → Itemize → Do → Verify
//! protocol in its system prompt (`aidv_prompt`). These tools let the LLM drive
//! the deterministic AIDV engine (`pico-aidv-run`) from that same turn:
//! `aidv_status`, `aidv_start`, `aidv_contract`, `aidv_tickets`, `aidv_run`,
//! `aidv_verify` and `aidv_report`.
//!
//! Conversation identity mirrors the daemon AIDV turn context:
//! owner = `config.telegram.owner_id`, chat = `config.telegram.chat_id`,
//! repo key = `config.workspace` (fallback process cwd), store root =
//! `<data_dir>/aidv`, worktree root = `[aidv].worktree_root` or
//! `<data_dir>/aidv/worktrees`.
//!
//! Gating: the mutating tools (`aidv_start`, `aidv_contract`, `aidv_tickets`,
//! `aidv_run`, `aidv_verify`) are disabled by [`crate::agent_tools`] when the
//! turn's write gate is `WriteGate::Denied` (read-only turns). The read-only
//! tools (`aidv_status`, `aidv_report`) stay available and never create the
//! mission store on disk.
//!
//! Every error is a readable string returned as a tool error, so the LLM can
//! fix its arguments; no tool panics.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use pico_agent::{ToolOutcome, ToolSpec};
use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    Criterion, Decision, MissionRecord, MissionState, RequiredCheck, Ticket, TicketState,
};
use pico_aidv_run::llmcoder::LlmCoder;
use pico_aidv_run::MissionService;
use pico_store::missions::validate_mission_id;
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use serde_json::{json, Value};

use crate::aidv_flow::{build_service, AIDV_MAX_ATTEMPTS};
use crate::aidv_phase_model::TurnRunnerPhaseModel;
use crate::config::Config;
use crate::paths::RuntimePaths;

/// Tools that write the AIDV journal or execute the LLM Coder in worktrees.
/// Disabled on read-only (`WriteGate::Denied`) turns.
pub(crate) const MUTATING_TOOLS: [&str; 5] = [
    "aidv_start",
    "aidv_contract",
    "aidv_tickets",
    "aidv_run",
    "aidv_verify",
];

/// Every tool name handled by this module.
const ALL_TOOLS: [&str; 7] = [
    "aidv_status",
    "aidv_start",
    "aidv_contract",
    "aidv_tickets",
    "aidv_run",
    "aidv_verify",
    "aidv_report",
];

/// True when `name` belongs to the AIDV tool family (dispatched here, not by
/// the workspace tool executor).
pub(crate) fn is_tool(name: &str) -> bool {
    ALL_TOOLS.contains(&name)
}

/// Tool schemas advertised to the LLM when configuration and paths are
/// available.
pub(crate) fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec::new(
            "aidv_status",
            "Read-only AIDV status of the active mission for this conversation: mission id, \
state, contract revision/goal and ticket summary. Returns 'no active AIDV mission' when none.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        ToolSpec::new(
            "aidv_start",
            "Open a new AIDV mission in phase Ask on the workspace git repository. Requires an \
initialized git workspace with at least one commit. Returns the mission_id, state Ask and next step.",
            json!({
                "type": "object",
                "properties": {
                    "request": {"type": "string", "description": "The user's request in plain text"}
                },
                "required": ["request"],
                "additionalProperties": false
            }),
        ),
        ToolSpec::new(
            "aidv_contract",
            "Record the AIDV acceptance contract for a mission in phase Ask (Ask -> Itemize). \
Requires goal, at least one AC-xx criterion and at least one mandatory check.",
            json!({
                "type": "object",
                "properties": {
                    "mission_id": {"type": "string"},
                    "goal": {"type": "string"},
                    "decisions": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string"},
                                "text": {"type": "string"}
                            },
                            "required": ["id", "text"]
                        }
                    },
                    "exclusions": {"type": "array", "items": {"type": "string"}},
                    "assumptions": {"type": "array", "items": {"type": "string"}},
                    "criteria": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string", "description": "AC-01, AC-02, ..."},
                                "text": {"type": "string"}
                            },
                            "required": ["id", "text"]
                        }
                    },
                    "required_checks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string"},
                                "description": {"type": "string"},
                                "command": {"type": "string"}
                            },
                            "required": ["id", "description"]
                        }
                    }
                },
                "required": ["mission_id", "goal", "criteria", "required_checks"],
                "additionalProperties": false
            }),
        ),
        ToolSpec::new(
            "aidv_tickets",
            "Record the AIDV ticket plan for a mission in phase Itemize (Itemize -> Do). Every \
criterion must be covered and dependencies must form a DAG.",
            json!({
                "type": "object",
                "properties": {
                    "mission_id": {"type": "string"},
                    "tickets": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string"},
                                "title": {"type": "string"},
                                "depends_on": {"type": "array", "items": {"type": "string"}},
                                "criteria_ids": {"type": "array", "items": {"type": "string"}}
                            },
                            "required": ["id", "title"]
                        }
                    }
                },
                "required": ["mission_id", "tickets"],
                "additionalProperties": false
            }),
        ),
        ToolSpec::new(
            "aidv_run",
            "Run the AIDV parallel Do for a mission in phase Do: the LLM Coder implements each \
ticket in an isolated worktree, checks run, evidences are journaled and verification is applied. \
Blocking; can take minutes. Returns waves summary, final SHA, verified flag and report text.",
            json!({
                "type": "object",
                "properties": {
                    "mission_id": {"type": "string"}
                },
                "required": ["mission_id"],
                "additionalProperties": false
            }),
        ),
        ToolSpec::new(
            "aidv_verify",
            "Apply the deterministic AIDV verification decision to a mission in phase Do or \
Verify using the last accepted ticket candidate SHA (or last evidence SHA). Returns the \
next_step and the mission report text.",
            json!({
                "type": "object",
                "properties": {
                    "mission_id": {"type": "string"}
                },
                "required": ["mission_id"],
                "additionalProperties": false
            }),
        ),
        ToolSpec::new(
            "aidv_report",
            "Read-only deterministic AIDV mission report (state, contract revision, tickets, \
evaluation, decision, delivery, evidence count).",
            json!({
                "type": "object",
                "properties": {
                    "mission_id": {"type": "string"}
                },
                "required": ["mission_id"],
                "additionalProperties": false
            }),
        ),
    ]
}

/// Executes one AIDV tool call. `Err` messages are readable by the LLM.
pub(crate) fn execute(
    name: &str,
    arguments_json: &str,
    config: &Config,
    paths: &RuntimePaths,
) -> ToolOutcome {
    match execute_result(name, arguments_json, config, paths) {
        Ok(text) => ToolOutcome::Ok(text),
        Err(message) => ToolOutcome::Err(message),
    }
}

fn execute_result(
    name: &str,
    arguments_json: &str,
    config: &Config,
    paths: &RuntimePaths,
) -> Result<String, String> {
    match name {
        "aidv_status" => {
            let _value = parse_object(arguments_json)?;
            execute_status(config)
        }
        "aidv_start" => {
            let value = parse_object(arguments_json)?;
            execute_start(config, &value)
        }
        "aidv_contract" => {
            let value = parse_object(arguments_json)?;
            execute_contract(config, &value)
        }
        "aidv_tickets" => {
            let value = parse_object(arguments_json)?;
            execute_tickets(config, &value)
        }
        "aidv_run" => {
            let value = parse_object(arguments_json)?;
            execute_run(config, paths, &value)
        }
        "aidv_verify" => {
            let value = parse_object(arguments_json)?;
            execute_verify(config, &value)
        }
        "aidv_report" => {
            let value = parse_object(arguments_json)?;
            execute_report(config, &value)
        }
        other => Err(format!("unknown AIDV tool `{other}`")),
    }
}

// ---------------------------------------------------------------------------
// Conversation identity / paths (mirrors daemon.rs and aidv_prompt.rs)
// ---------------------------------------------------------------------------

fn owner(config: &Config) -> String {
    config.telegram.owner_id.to_string()
}

fn chat(config: &Config) -> String {
    config.telegram.chat_id.to_string()
}

fn store_root(config: &Config) -> PathBuf {
    config.data_dir.join("aidv")
}

/// Same logic as `daemon::aidv_repo_root`: configured workspace, or the
/// process current directory when empty.
fn repo_root(config: &Config) -> PathBuf {
    if config.workspace.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        config.workspace.clone()
    }
}

fn repo_label(repo_root: &Path) -> String {
    repo_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("repo")
        .to_string()
}

fn repo_key(config: &Config) -> String {
    repo_root(config).to_string_lossy().to_string()
}

/// Same logic as `daemon::aidv_worktree_root`.
fn worktree_root(config: &Config) -> PathBuf {
    match config.aidv.worktree_root.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            if path.is_absolute() {
                path
            } else {
                config.data_dir.join(path)
            }
        }
        _ => config.data_dir.join("aidv").join("worktrees"),
    }
}

fn open_service(config: &Config) -> Result<MissionService, String> {
    build_service(
        &store_root(config),
        &repo_root(config),
        &worktree_root(config),
    )
}

fn validate_mission_arg(mission_id: &str) -> Result<(), String> {
    validate_mission_id(mission_id).map_err(|error| format!("invalid mission_id: {error}"))
}

// ---------------------------------------------------------------------------
// Argument parsing helpers
// ---------------------------------------------------------------------------

fn parse_object(arguments_json: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(arguments_json)
        .map_err(|error| format!("invalid JSON arguments: {error}"))?;
    if !value.is_object() {
        return Err("arguments must be a JSON object".to_string());
    }
    Ok(value)
}

fn required_string(value: &Value, field: &str) -> Result<String, String> {
    match value.get(field) {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(format!("field `{field}` must be a non-empty string"))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Some(_) => Err(format!("field `{field}` must be a string")),
        None => Err(format!("missing field `{field}`")),
    }
}

/// String field that may be empty: engine validation decides (e.g. `EmptyGoal`).
fn string_field(value: &Value, field: &str) -> Result<String, String> {
    match value.get(field) {
        Some(Value::String(raw)) => Ok(raw.trim().to_string()),
        Some(_) => Err(format!("field `{field}` must be a string")),
        None => Err(format!("missing field `{field}`")),
    }
}

fn optional_string_array(value: &Value, field: &str) -> Result<Vec<String>, String> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => Ok(text.trim().to_string()),
                _ => Err(format!("`{field}` must be an array of strings")),
            })
            .collect(),
        Some(_) => Err(format!("`{field}` must be an array")),
    }
}

/// Array of `{ "id", "text" }` objects (absent/null → empty; engine validation
/// rejects a missing/empty list when required).
fn id_text_items(value: &Value, field: &str) -> Result<Vec<(String, String)>, String> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                if !item.is_object() {
                    return Err(format!("`{field}` must be an array of objects"));
                }
                let id = required_string(item, "id")?;
                let text = required_string(item, "text")?;
                Ok((id, text))
            })
            .collect(),
        Some(_) => Err(format!("`{field}` must be an array")),
    }
}

fn required_checks_arg(value: &Value) -> Result<Vec<RequiredCheck>, String> {
    match value.get("required_checks") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                if !item.is_object() {
                    return Err("`required_checks` must be an array of objects".to_string());
                }
                let id = required_string(item, "id")?;
                let description = required_string(item, "description")?;
                let command = match item.get("command") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(raw)) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    Some(_) => return Err("`command` must be a string or null".to_string()),
                };
                Ok(RequiredCheck {
                    id,
                    description,
                    command,
                })
            })
            .collect(),
        Some(_) => Err("`required_checks` must be an array".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Mission id generation
// ---------------------------------------------------------------------------

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Short slug: `a-z0-9-`, at most 24 characters, fallback `mission`.
fn slug_from_request(request: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in request.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 24 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("mission");
    }
    slug
}

/// `M-<slug>-<epoch>` validated as `[A-Za-z0-9_-]{1,64}`.
fn new_mission_id(request: &str) -> Result<String, String> {
    let slug = slug_from_request(request);
    let mission_id = format!("M-{slug}-{}", now_epoch_secs());
    validate_mission_id(&mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;
    Ok(mission_id)
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

fn render_status(record: &MissionRecord) -> String {
    let answered = record
        .questions
        .iter()
        .filter(|question| {
            record
                .answers
                .iter()
                .any(|answer| answer.question_id == question.id)
        })
        .count();
    let mut out = format!(
        "mission_id: {}\nstate: {:?}\nquestions: {answered}/{}\n",
        record.id,
        record.state,
        record.questions.len()
    );
    match &record.contract {
        Some(contract) => out.push_str(&format!(
            "contract: revision {} (goal: {})\n",
            contract.revision, contract.goal
        )),
        None => out.push_str("contract: not drafted yet\n"),
    }
    if record.tickets.is_empty() {
        out.push_str("tickets: none yet\n");
    } else {
        out.push_str(&format!("tickets: {}\n", record.tickets.len()));
        for ticket in &record.tickets {
            let depends_on = if ticket.depends_on.is_empty() {
                "none".to_string()
            } else {
                ticket.depends_on.join(", ")
            };
            let criteria = if ticket.criteria_ids.is_empty() {
                "none".to_string()
            } else {
                ticket.criteria_ids.join(", ")
            };
            out.push_str(&format!(
                "- {}: {} [state {:?}, attempt {}; depends on: {}; criteria: {}]\n",
                ticket.id, ticket.title, ticket.state, ticket.attempt, depends_on, criteria
            ));
        }
    }
    out.trim_end().to_string()
}

fn execute_status(config: &Config) -> Result<String, String> {
    let root = store_root(config);
    let Some(mission_id) = crate::aidv_chat::current_mission(&root, &owner(config), &chat(config))
    else {
        return Ok("no active AIDV mission".to_string());
    };
    // Read-only: never create the mission store on disk.
    if !root.join("missions").is_dir() {
        return Err(format!(
            "active mission {mission_id} not found in the AIDV store ({})",
            root.display()
        ));
    }
    let service = open_service(config)?;
    let record = service
        .load(&mission_id)
        .map_err(|error| format!("cannot load mission {mission_id}: {error}"))?;
    Ok(render_status(&record))
}

fn execute_start(config: &Config, value: &Value) -> Result<String, String> {
    let request = required_string(value, "request")?;
    let root = repo_root(config);
    let base_sha = GitWorkspace::new(&root, GitWriteConfig::default())
        .head_sha()
        .map_err(|error| {
            format!(
                "workspace {} is not a usable git repository with at least one commit ({error}); \
the user must run `git init` in the workspace and make an initial commit before starting an \
AIDV mission",
                root.display()
            )
        })?;
    let mission_id = new_mission_id(&request)?;
    let service = open_service(config)?;
    let owner = owner(config);
    service
        .open_ask(&mission_id, &repo_label(&root), &owner, &base_sha)
        .map_err(|error| format!("cannot open mission {mission_id}: {error}"))?;
    crate::aidv_chat::set_current_mission(&store_root(config), &owner, &chat(config), &mission_id)
        .map_err(|error| format!("cannot persist the current mission pointer: {error}"))?;
    Ok(json!({
        "mission_id": mission_id,
        "state": "Ask",
        "next": "ask the user numbered questions in plain text"
    })
    .to_string())
}

fn execute_contract(config: &Config, value: &Value) -> Result<String, String> {
    let mission_id = required_string(value, "mission_id")?;
    validate_mission_arg(&mission_id)?;
    let goal = string_field(value, "goal")?;
    let decisions = id_text_items(value, "decisions")?
        .into_iter()
        .map(|(id, text)| Decision { id, text })
        .collect();
    let exclusions = optional_string_array(value, "exclusions")?;
    let assumptions = optional_string_array(value, "assumptions")?;
    let criteria = id_text_items(value, "criteria")?
        .into_iter()
        .map(|(id, text)| Criterion { id, text })
        .collect();
    let required_checks = required_checks_arg(value)?;

    let contract = new_contract(
        &mission_id,
        &goal,
        decisions,
        exclusions,
        assumptions,
        criteria,
        required_checks,
    )
    .map_err(|error| format!("invalid contract: {error}"))?;

    let service = open_service(config)?;
    let record = service
        .record_contract(&mission_id, &contract)
        .map_err(|error| format!("cannot record contract for mission {mission_id}: {error}"))?;
    Ok(json!({
        "mission_id": mission_id,
        "state": format!("{:?}", record.state),
        "contract": {
            "revision": contract.revision,
            "goal": contract.goal,
            "decisions": contract.decisions.len(),
            "criteria": contract.criteria.len(),
            "required_checks": contract.required_checks.len()
        },
        "next": "show the contract to the user and ask for explicit confirmation before recording tickets"
    })
    .to_string())
}

fn execute_tickets(config: &Config, value: &Value) -> Result<String, String> {
    let mission_id = required_string(value, "mission_id")?;
    validate_mission_arg(&mission_id)?;
    let items = match value.get("tickets") {
        Some(Value::Array(items)) => items,
        Some(_) => return Err("`tickets` must be an array".to_string()),
        None => return Err("missing field `tickets`".to_string()),
    };
    let mut tickets: Vec<Ticket> = Vec::with_capacity(items.len());
    for item in items {
        if !item.is_object() {
            return Err("`tickets` must be an array of objects".to_string());
        }
        let id = required_string(item, "id")?;
        let title = required_string(item, "title")?;
        let depends_on = optional_string_array(item, "depends_on")?;
        let criteria_ids = optional_string_array(item, "criteria_ids")?;
        tickets.push(Ticket {
            id,
            mission_id: mission_id.clone(),
            title,
            external_ref: None,
            depends_on,
            criteria_ids,
            state: TicketState::Planned,
            attempt: 0,
            worktree: None,
            candidate_sha: None,
        });
    }

    let service = open_service(config)?;
    let record = service
        .record_tickets(&mission_id, &tickets)
        .map_err(|error| format!("cannot record tickets for mission {mission_id}: {error}"))?;
    let plan: Vec<Value> = record
        .tickets
        .iter()
        .map(|ticket| {
            json!({
                "id": ticket.id,
                "title": ticket.title,
                "depends_on": ticket.depends_on,
                "criteria_ids": ticket.criteria_ids,
                "state": format!("{:?}", ticket.state)
            })
        })
        .collect();
    Ok(json!({
        "mission_id": mission_id,
        "state": format!("{:?}", record.state),
        "tickets": plan,
        "next": "show the plan to the user; after explicit confirmation, call aidv_run to execute the tickets"
    })
    .to_string())
}

/// Adapter `aidv_chat::PhaseModel` → `pico_aidv_run::auto::ModelClient` for
/// the Do phase (same freezing logic as `aidv_chat::Bound`, which is private).
struct DoPhaseModel<'a> {
    model: &'a TurnRunnerPhaseModel,
}

impl pico_aidv_run::auto::ModelClient for DoPhaseModel<'_> {
    fn complete(&self, prompt: &str) -> Result<String, String> {
        crate::aidv_chat::PhaseModel::complete(self.model, crate::aidv_mode::AidvPhase::Do, prompt)
    }
}

/// Blocking call (minutes): runs the parallel Do with the per-phase Do model.
/// `AgentTools::execute` is synchronous (like the terminal/ssh/subagent
/// tools), and `DaemonTurnRunner` executes each model call on its own thread
/// and runtime, so calling it directly here is safe.
fn execute_run(config: &Config, paths: &RuntimePaths, value: &Value) -> Result<String, String> {
    let mission_id = required_string(value, "mission_id")?;
    validate_mission_arg(&mission_id)?;
    let service = open_service(config)?;
    let model = TurnRunnerPhaseModel::new(
        config.clone(),
        paths.clone(),
        config.data_dir.clone(),
        owner(config),
        chat(config),
        repo_key(config),
    )
    .with_timeout(300);
    let do_model = DoPhaseModel { model: &model };
    let coder = LlmCoder::new(&do_model);
    let outcome = service
        .auto_run_tickets_parallel(&mission_id, &coder, AIDV_MAX_ATTEMPTS)
        .map_err(|error| format!("AIDV run failed for mission {mission_id}: {error}"))?;

    let mut out = format!("mission_id: {mission_id}\nAIDV parallel Do\n");
    for (index, wave) in outcome.waves.iter().enumerate() {
        out.push_str(&format!(
            "wave {}: accepted [{}] failed [{}] blocked [{}]\n",
            index + 1,
            wave.accepted.join(", "),
            wave.failed.join(", "),
            wave.blocked.join(", ")
        ));
    }
    out.push_str(&format!(
        "final_sha: {}\nverified: {}\n",
        outcome.final_sha.as_deref().unwrap_or("-"),
        outcome.verified
    ));
    let decision = if outcome.verified {
        "Verified".to_string()
    } else if let Some(step) = &outcome.next_step {
        format!("{step:?}")
    } else {
        "not verified (not all tickets accepted)".to_string()
    };
    out.push_str(&format!("decision: {decision}\n\n"));
    out.push_str(&outcome.report_text);
    Ok(out)
}

fn execute_verify(config: &Config, value: &Value) -> Result<String, String> {
    let mission_id = required_string(value, "mission_id")?;
    validate_mission_arg(&mission_id)?;
    let service = open_service(config)?;
    let record = service
        .load(&mission_id)
        .map_err(|error| format!("cannot load mission {mission_id}: {error}"))?;
    match &record.state {
        MissionState::Do | MissionState::Verify => {}
        other => {
            return Err(format!(
                "aidv_verify requires a mission in phase Do or Verify, current state {other:?}"
            ))
        }
    }
    let sha = record
        .tickets
        .iter()
        .rev()
        .filter(|ticket| matches!(ticket.state, TicketState::Accepted | TicketState::Integrated))
        .find_map(|ticket| ticket.candidate_sha.clone())
        .or_else(|| record.evidences.last().map(|evidence| evidence.sha.clone()))
        .ok_or_else(|| {
            format!(
                "mission {mission_id}: no candidate SHA available (no accepted ticket and no recorded evidence)"
            )
        })?;
    let (_evaluation, next_step) = service
        .verify_mission(&mission_id, &sha)
        .map_err(|error| format!("verification failed for mission {mission_id}: {error}"))?;
    let report = service
        .report(&mission_id, Some(&sha))
        .map_err(|error| format!("cannot build report for mission {mission_id}: {error}"))?;
    let mut out =
        format!("mission_id: {mission_id}\ncandidate_sha: {sha}\nnext_step: {next_step:?}\n\n");
    out.push_str(&pico_aidv_run::report::render_text(&report));
    Ok(out)
}

fn execute_report(config: &Config, value: &Value) -> Result<String, String> {
    let mission_id = required_string(value, "mission_id")?;
    validate_mission_arg(&mission_id)?;
    let root = store_root(config);
    // Read-only: never create the mission store on disk.
    if !root.join("missions").is_dir() {
        return Err(format!("mission not found: {mission_id}"));
    }
    let service = open_service(config)?;
    let report = service
        .report(&mission_id, None)
        .map_err(|error| format!("cannot build report for mission {mission_id}: {error}"))?;
    Ok(pico_aidv_run::report::render_text(&report))
}
