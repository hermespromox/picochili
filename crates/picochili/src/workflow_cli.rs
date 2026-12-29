//! File-backed lightweight workflow DAG execution and `/tasks` board view.
//!
//! Workflow execution reuses the task turn pipeline (`execute_turn_streaming`
//! with the read-only `WriteGate::Denied` gate and the configured agent/tool
//! registry), with one durable session per step (`wf-<workflow>-<node>`).
//! There is no separate workflow runtime, queue or database: records are
//! small per-workflow JSON files under `<data_dir>/workflows`.
//!
//! Role/agent assignment is carried as a bounded prompt label; if named
//! agent-registry routing (PC-09/PC-10) is not merged yet, steps execute
//! through the same single agent turn runner rather than a named agent.

use std::fmt;
use std::path::Path;

use pico_store::tasks::TaskStore;
use pico_store::workflow::{
    NodeStatus, Workflow, WorkflowNode, WorkflowStatus, WorkflowStore, MAX_WORKFLOW_NODES,
    MAX_WORKFLOW_PAGE, MAX_WORKFLOW_PAGE_SIZE, MAX_WORKFLOW_PARALLEL,
};
use pico_store::StoreError;

use crate::approvals::WriteGate;
use crate::config::Config;
use crate::paths::{now_unix, RuntimePaths};
use crate::run::{execute_turn_streaming, RunError, TurnExtras};

/// Board entries shown per page.
pub const BOARD_PAGE_SIZE: usize = 10;
/// Maximum board page index.
pub const MAX_BOARD_PAGE: usize = MAX_WORKFLOW_PAGE;
/// Maximum bytes read for a workflow definition file.
pub const MAX_WORKFLOW_DEFINITION_BYTES: usize = 128 * 1024;

/// Error returned by workflow CLI/daemon operations.
#[derive(Debug)]
pub enum WorkflowError {
    Store(StoreError),
    Invalid(String),
    Turn(RunError),
}

impl fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkflowError::Store(err) => write!(f, "{err}"),
            WorkflowError::Invalid(message) => write!(f, "{message}"),
            WorkflowError::Turn(err) => write!(f, "{}: {}", err.kind, err.message),
        }
    }
}

impl From<StoreError> for WorkflowError {
    fn from(err: StoreError) -> Self {
        WorkflowError::Store(err)
    }
}

impl From<RunError> for WorkflowError {
    fn from(err: RunError) -> Self {
        WorkflowError::Turn(err)
    }
}

fn open_store(paths: &RuntimePaths) -> Result<WorkflowStore, StoreError> {
    WorkflowStore::new(&paths.workflows_dir)
}

fn bound_text(text: &str, max: usize) -> String {
    crate::tasks_cli::bound_text(text, max)
}

/// `workflow list [--page N]`: bounded paged listing.
pub fn list(paths: &RuntimePaths, page: usize) -> Result<Vec<String>, WorkflowError> {
    let store = open_store(paths)?;
    let page = store.list_page(page, MAX_WORKFLOW_PAGE_SIZE);
    let mut lines = vec![format!(
        "workflows page {} (total {}, page_size {})",
        page.page, page.total, page.page_size
    )];
    for workflow in &page.workflows {
        lines.push(format!(
            "{}\t{}\t{}/{}\t{}",
            workflow.id,
            workflow.status().as_str(),
            workflow
                .nodes
                .iter()
                .filter(|n| n.status == NodeStatus::Done)
                .count(),
            workflow.nodes.len(),
            bound_text(&workflow.title, 120)
        ));
    }
    if page.workflows.is_empty() {
        lines.push("no workflows".to_string());
    }
    Ok(lines)
}

/// `workflow show <id>`: bounded pretty JSON plus derived status.
pub fn show(paths: &RuntimePaths, id: &str) -> Result<Vec<String>, WorkflowError> {
    let store = open_store(paths)?;
    let workflow = store.get(id)?;
    let text = serde_json::to_string_pretty(&workflow)
        .map_err(|err| WorkflowError::Invalid(format!("cannot serialize workflow: {err}")))?;
    let mut lines = vec![format!(
        "workflow {} status={} nodes={}",
        workflow.id,
        workflow.status().as_str(),
        workflow.nodes.len()
    )];
    lines.extend(text.lines().map(str::to_string));
    Ok(lines)
}

/// Add a workflow from a bounded JSON definition (validated before writing).
pub fn add_from_json(
    paths: &RuntimePaths,
    id_override: Option<&str>,
    title_override: Option<&str>,
    json: &str,
) -> Result<Vec<String>, WorkflowError> {
    if json.len() > MAX_WORKFLOW_DEFINITION_BYTES {
        return Err(WorkflowError::Invalid(format!(
            "workflow definition exceeds {MAX_WORKFLOW_DEFINITION_BYTES} bytes"
        )));
    }
    let mut workflow: Workflow = serde_json::from_str(json)
        .map_err(|e| WorkflowError::Invalid(format!("invalid workflow JSON: {e}")))?;
    if let Some(id) = id_override {
        workflow.id = id.to_string();
    }
    if let Some(title) = title_override {
        workflow.title = title.to_string();
    }
    let now = now_unix();
    if workflow.created_at == 0 {
        workflow.created_at = now;
    }
    if workflow.updated_at < workflow.created_at {
        workflow.updated_at = workflow.created_at;
    }
    workflow.normalize_approvals();
    let store = open_store(paths)?;
    // `put` validates the whole graph (cycles, limits, references) before any
    // file is created.
    store.put(&workflow)?;
    Ok(vec![
        format!(
            "added workflow {} ({} nodes, {} edges)",
            workflow.id,
            workflow.nodes.len(),
            workflow
                .nodes
                .iter()
                .map(|n| n.depends_on.len())
                .sum::<usize>()
        ),
        format!("status {}", workflow.status().as_str()),
    ])
}

/// Add a workflow from a JSON file.
pub fn add_from_file(
    paths: &RuntimePaths,
    id_override: Option<&str>,
    title_override: Option<&str>,
    file: &Path,
) -> Result<Vec<String>, WorkflowError> {
    let metadata = std::fs::metadata(file)
        .map_err(|e| WorkflowError::Invalid(format!("cannot read {}: {e}", file.display())))?;
    if metadata.len() > MAX_WORKFLOW_DEFINITION_BYTES as u64 {
        return Err(WorkflowError::Invalid(format!(
            "workflow definition exceeds {MAX_WORKFLOW_DEFINITION_BYTES} bytes"
        )));
    }
    let text = std::fs::read_to_string(file)
        .map_err(|e| WorkflowError::Invalid(format!("cannot read {}: {e}", file.display())))?;
    add_from_json(paths, id_override, title_override, &text)
}

pub fn remove(paths: &RuntimePaths, id: &str) -> Result<Vec<String>, WorkflowError> {
    let store = open_store(paths)?;
    store.remove(id)?;
    Ok(vec![format!("removed workflow {id}")])
}

pub fn block(
    paths: &RuntimePaths,
    id: &str,
    node: &str,
    reason: &str,
) -> Result<Vec<String>, WorkflowError> {
    let store = open_store(paths)?;
    let now = now_unix();
    let mut workflow = store.get(id)?;
    workflow.block_node(node, reason, now)?;
    store.put(&workflow)?;
    let node_state = workflow
        .nodes
        .iter()
        .find(|n| n.id == node)
        .ok_or_else(|| WorkflowError::Invalid(format!("unknown node {node:?}")))?;
    Ok(vec![format!(
        "blocked {id}/{node}: {}",
        node_state.blocked_reason.as_deref().unwrap_or("blocked")
    )])
}

pub fn unblock(paths: &RuntimePaths, id: &str, node: &str) -> Result<Vec<String>, WorkflowError> {
    let store = open_store(paths)?;
    let now = now_unix();
    // Validate on a copy first so failed transitions never persist.
    let mut workflow = store.get(id)?;
    workflow.unblock_node(node, now)?;
    store.put(&workflow)?;
    Ok(vec![format!("unblocked {id}/{node}")])
}

pub fn approve(
    paths: &RuntimePaths,
    id: &str,
    node: &str,
    approve: bool,
) -> Result<Vec<String>, WorkflowError> {
    let store = open_store(paths)?;
    let now = now_unix();
    let mut workflow = store.get(id)?;
    workflow.decide_approval(node, approve, now)?;
    store.put(&workflow)?;
    Ok(vec![format!(
        "{} approval for {id}/{node}",
        if approve { "granted" } else { "denied" }
    )])
}

fn step_session(workflow_id: &str, node_id: &str) -> String {
    let raw = format!("wf-{workflow_id}-{node_id}");
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.len() > 128 {
        cleaned.truncate(128);
    }
    cleaned
}

fn step_prompt(workflow: &Workflow, node: &WorkflowNode) -> String {
    let mut prompt = Workflow::node_prompt(node, &workflow.title);
    for dep in &node.depends_on {
        if let Some(dep_node) = workflow.nodes.iter().find(|n| &n.id == dep) {
            if !dep_node.artifacts.is_empty() {
                prompt.push_str(&format!(
                    "\n[{} artifacts: {}]",
                    dep_node.id,
                    dep_node.artifacts.join(", ")
                ));
            }
            if let Some(checkpoint) = &dep_node.checkpoint {
                prompt.push_str(&format!(
                    "\n[{} result]: {}",
                    dep_node.id,
                    bound_text(checkpoint, 1024)
                ));
            }
        }
    }
    prompt.push_str(
        "\n[workflow step: read-only tools only; consequential actions require owner approval]",
    );
    bound_text(&prompt, 8192)
}

/// Execute eligible workflow steps (`workflow run` / `workflow resume` and
/// `/tasks run`). Bounded by node count, depth and parallel batch limit;
/// durable node status is persisted before and after every step. An approval
/// gate stops the run before any effect until approved.
pub async fn run(
    config: &Config,
    paths: &RuntimePaths,
    id: &str,
) -> Result<Vec<String>, WorkflowError> {
    let store = open_store(paths)?;
    let mut workflow = store.get(id)?;
    // Restart recovery: running nodes from a previous process become
    // interrupted and are eligible to resume.
    workflow.mark_interrupted();
    if workflow.status() == WorkflowStatus::Done {
        return Ok(vec![format!("workflow {id} is already done")]);
    }
    let mut lines = Vec::new();
    let mut max_iterations = MAX_WORKFLOW_NODES * 2 + 4;
    while max_iterations > 0 {
        max_iterations -= 1;
        let ready: Vec<(String, WorkflowNode)> = workflow
            .eligible_nodes(MAX_WORKFLOW_PARALLEL)
            .into_iter()
            .map(|node| (node.id.clone(), node.clone()))
            .collect();
        if ready.is_empty() {
            break;
        }
        let mut failed = false;
        for (node_id, ready_node) in ready {
            let now = now_unix();
            workflow.start_node(&node_id, now)?;
            store.put(&workflow)?;
            let node = workflow
                .nodes
                .iter()
                .find(|n| n.id == node_id)
                .cloned()
                .unwrap_or(ready_node);
            let session = step_session(&workflow.id, &node_id);
            let prompt = step_prompt(&workflow, &node);
            let extras = TurnExtras {
                attachments: None,
                mcp: None,
                preconnected_mcp: true,
                channel: "workflow".to_string(),
                refresh: None,
                step_hooks: None,
                agent_runs: None,
                steering: None,
                extra_system: None,
            };
            let result = execute_turn_streaming(
                config,
                paths,
                Some(&session),
                &prompt,
                None,
                WriteGate::Denied,
                extras,
                &mut |_| {},
            )
            .await;
            let finished = now_unix();
            match result {
                Ok(report) => {
                    let artifact = format!("session:{session}");
                    workflow.complete_node(
                        &node_id,
                        &report.final_text,
                        vec![artifact],
                        finished,
                    )?;
                    store.put(&workflow)?;
                    lines.push(format!("done {id}/{node_id}"));
                }
                Err(err) => {
                    let reason = format!("{}: {}", err.kind, err.message);
                    workflow.fail_node(&node_id, &reason, finished)?;
                    store.put(&workflow)?;
                    lines.push(format!(
                        "failed {id}/{node_id}: {}",
                        bound_text(&reason, 256)
                    ));
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            break;
        }
    }
    let status = workflow.status();
    let waiting: Vec<&str> = workflow
        .nodes
        .iter()
        .filter(|n| {
            n.status == NodeStatus::WaitingApproval
                || (n.approval_required
                    && n.approval == pico_store::workflow::ApprovalState::Pending
                    && n.status == NodeStatus::Pending)
        })
        .map(|n| n.id.as_str())
        .collect();
    if !waiting.is_empty() {
        lines.push(format!(
            "waiting approval: {} (use approve <id> <node>)",
            waiting.join(", ")
        ));
    }
    let blocked: Vec<&str> = workflow
        .nodes
        .iter()
        .filter(|n| n.status == NodeStatus::Blocked)
        .map(|n| n.id.as_str())
        .collect();
    if !blocked.is_empty() {
        lines.push(format!("blocked nodes: {}", blocked.join(", ")));
    }
    lines.push(format!("workflow {id} status={}", status.as_str()));
    Ok(lines)
}

/// Register interrupted workflow startup recovery (durable status).
pub fn recover_on_start(config: &Config) -> Result<usize, StoreError> {
    let paths = RuntimePaths::from_config(config);
    let store = open_store(&paths)?;
    let recovered = store.recover_interrupted()?;
    Ok(recovered.len())
}

/// Ids of workflows eligible for startup auto-resume (interrupted runs).
pub fn auto_resume_ids(paths: &RuntimePaths) -> Result<Vec<String>, StoreError> {
    let store = open_store(paths)?;
    let mut ids = Vec::new();
    let mut page = 0usize;
    loop {
        let listing = store.list_page(page, MAX_WORKFLOW_PAGE_SIZE);
        if listing.workflows.is_empty() {
            break;
        }
        for workflow in listing.workflows {
            if workflow.status() == WorkflowStatus::Interrupted {
                ids.push(workflow.id);
            }
        }
        page += 1;
        if page * MAX_WORKFLOW_PAGE_SIZE >= listing.total || page > MAX_WORKFLOW_PAGE {
            break;
        }
    }
    ids.sort();
    Ok(ids)
}

/// Sequentially resume interrupted workflows after daemon startup recovery.
pub async fn auto_resume(config: &Config, paths: &RuntimePaths) {
    if !config.tasks.auto_resume {
        return;
    }
    let ids = match auto_resume_ids(paths) {
        Ok(ids) => ids,
        Err(err) => {
            eprintln!("workflows: auto-resume scan failed: {err}");
            return;
        }
    };
    for id in ids {
        match run(config, paths, &id).await {
            Ok(_) => eprintln!("workflows: auto-resume done id={id}"),
            Err(err) => eprintln!("workflows: auto-resume failed id={id}: {err}"),
        }
    }
}

fn all_workflows(store: &WorkflowStore) -> Vec<Workflow> {
    let mut out = Vec::new();
    let mut page = 0usize;
    loop {
        let listing = store.list_page(page, MAX_WORKFLOW_PAGE_SIZE);
        if listing.workflows.is_empty() {
            break;
        }
        let fetched = listing.workflows.len();
        let total = listing.total;
        out.extend(listing.workflows);
        page += 1;
        if out.len() >= total || page > MAX_WORKFLOW_PAGE || fetched == 0 {
            break;
        }
    }
    out
}

/// Paged board entries over persistent tasks and workflows (bounded).
pub fn board_entries(
    paths: &RuntimePaths,
    page: usize,
    page_size: usize,
) -> Result<(Vec<String>, usize, usize, usize), WorkflowError> {
    let page = page.min(MAX_BOARD_PAGE);
    let page_size = page_size.clamp(1, BOARD_PAGE_SIZE);
    let tasks = TaskStore::new(crate::tasks_cli::tasks_dir(&paths.data_dir))?.list();
    let store = open_store(paths)?;
    let workflows = all_workflows(&store);
    let mut entries: Vec<(u64, String, String)> = Vec::new();
    for task in tasks {
        entries.push((
            task.updated_at,
            format!("task:{}", task.id),
            format!(
                "task\t{}\t{}\tattempts={}\t{}",
                task.id,
                match task.status {
                    pico_store::tasks::TaskStatus::Pending => "pending",
                    pico_store::tasks::TaskStatus::Running => "running",
                    pico_store::tasks::TaskStatus::Paused => "paused",
                    pico_store::tasks::TaskStatus::Done => "done",
                    pico_store::tasks::TaskStatus::Failed => "failed",
                    pico_store::tasks::TaskStatus::Interrupted => "interrupted",
                    pico_store::tasks::TaskStatus::Blocked => "blocked",
                },
                task.attempts,
                bound_text(&task.title, 100)
            ),
        ));
    }
    for workflow in workflows {
        let done = workflow
            .nodes
            .iter()
            .filter(|n| n.status == NodeStatus::Done)
            .count();
        let detail = workflow
            .nodes
            .iter()
            .find(|n| {
                matches!(
                    n.status,
                    NodeStatus::Blocked | NodeStatus::WaitingApproval | NodeStatus::Failed
                )
            })
            .map(|n| {
                format!(
                    "{}({})",
                    n.id,
                    n.blocked_reason
                        .as_deref()
                        .unwrap_or_else(|| n.status.as_str())
                )
            })
            .unwrap_or_else(|| "-".to_string());
        entries.push((
            workflow.updated_at,
            format!("workflow:{}", workflow.id),
            format!(
                "workflow\t{}\t{}\t{}/{}\t{}\t{}",
                workflow.id,
                workflow.status().as_str(),
                done,
                workflow.nodes.len(),
                bound_text(&workflow.title, 100),
                bound_text(&detail, 100)
            ),
        ));
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total = entries.len();
    let start = page.saturating_mul(page_size).min(total);
    let end = start.saturating_add(page_size).min(total);
    let lines = entries[start..end]
        .iter()
        .map(|(_, _, line)| line.clone())
        .collect();
    Ok((lines, page, page_size, total))
}

/// Format the paged `/tasks` board.
pub fn board_lines(paths: &RuntimePaths, page: usize) -> Result<Vec<String>, WorkflowError> {
    let (entries, page, page_size, total) = board_entries(paths, page, BOARD_PAGE_SIZE)?;
    let mut lines = vec![format!(
        "tasks board page {page} (page_size {page_size}, total {total})"
    )];
    if entries.is_empty() {
        lines.push("no tasks or workflows".to_string());
    } else {
        lines.extend(entries);
    }
    if (page + 1) * page_size < total {
        lines.push(format!("next page: /tasks board {}", page + 1));
    }
    Ok(lines)
}

/// Parsed `/tasks` action so daemon handlers can run model steps on a local
/// task (the turn future is not `Send`, while handler futures are).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TasksAction {
    Reply(Vec<String>),
    RunWorkflow(String),
    RunTask(String),
}

/// Parse a `/tasks ...` argument string without executing model work.
pub fn parse_tasks_command(
    config: &Config,
    paths: &RuntimePaths,
    args: &str,
) -> Result<TasksAction, String> {
    let tokens = crate::cron_cli::split_args(args)?;
    let Some(sub) = tokens.first().map(String::as_str) else {
        return board_lines(paths, 0)
            .map(TasksAction::Reply)
            .map_err(|e| e.to_string());
    };
    if let Ok(page) = sub.parse::<usize>() {
        return board_lines(paths, page)
            .map(TasksAction::Reply)
            .map_err(|e| e.to_string());
    }
    match sub {
        "board" | "list" => {
            let page = tokens
                .get(1)
                .and_then(|p| p.parse::<usize>().ok())
                .unwrap_or(0);
            board_lines(paths, page)
                .map(TasksAction::Reply)
                .map_err(|e| e.to_string())
        }
        "show" => {
            let id = tokens
                .get(1)
                .ok_or_else(|| "error: usage: /tasks show <id>".to_string())?;
            let store = open_store(paths).map_err(|e| e.to_string())?;
            if store.get(id).is_ok() {
                show(paths, id)
                    .map(TasksAction::Reply)
                    .map_err(|e| e.to_string())
            } else {
                crate::tasks_cli::show(&config.data_dir, id)
                    .map(TasksAction::Reply)
                    .map_err(|e| e.to_string())
            }
        }
        "run" => {
            let id = tokens
                .get(1)
                .ok_or_else(|| "error: usage: /tasks run <id>".to_string())?
                .clone();
            let store = open_store(paths).map_err(|e| e.to_string())?;
            if store.get(&id).is_ok() {
                Ok(TasksAction::RunWorkflow(id))
            } else {
                Ok(TasksAction::RunTask(id))
            }
        }
        "block" => {
            let (id, node, reason) = node_subject(&tokens, "block")?;
            block(paths, id, node, &reason)
                .map(TasksAction::Reply)
                .map_err(|e| e.to_string())
        }
        "unblock" => {
            let (id, node, _) = node_subject(&tokens, "unblock")?;
            unblock(paths, id, node)
                .map(TasksAction::Reply)
                .map_err(|e| e.to_string())
        }
        "approve" => {
            let (id, node, _) = node_subject(&tokens, "approve")?;
            approve(paths, id, node, true)
                .map(TasksAction::Reply)
                .map_err(|e| e.to_string())
        }
        "deny" => {
            let (id, node, _) = node_subject(&tokens, "deny")?;
            approve(paths, id, node, false)
                .map(TasksAction::Reply)
                .map_err(|e| e.to_string())
        }
        "remove" => {
            let id = tokens
                .get(1)
                .ok_or_else(|| "error: usage: /tasks remove <workflow-id>".to_string())?;
            remove(paths, id)
                .map(TasksAction::Reply)
                .map_err(|e| e.to_string())
        }
        "help" => Ok(TasksAction::Reply(vec![tasks_usage().to_string()])),
        other => Err(format!(
            "error: unknown /tasks subcommand {other:?}; try /tasks"
        )),
    }
}

/// Execute a parsed `/tasks` action (model steps go through the same task
/// runner and agent registry).
pub async fn execute_action(
    config: &Config,
    paths: &RuntimePaths,
    action: TasksAction,
) -> Result<Vec<String>, String> {
    match action {
        TasksAction::Reply(lines) => Ok(lines),
        TasksAction::RunWorkflow(id) => run(config, paths, &id).await.map_err(|e| e.to_string()),
        TasksAction::RunTask(id) => crate::tasks_cli::run_task(config, paths, &id, false)
            .await
            .map_err(|e| format!("error: {e}")),
    }
}

/// Execute a `/tasks ...` argument string (Telegram/chat handlers and tests).
pub async fn tasks_command(
    config: &Config,
    paths: &RuntimePaths,
    args: &str,
) -> Result<Vec<String>, String> {
    let action = parse_tasks_command(config, paths, args)?;
    execute_action(config, paths, action).await
}

/// Run model work for a `/tasks run` action on the current-thread local set
/// (the turn future is not `Send`) and await a `Send` result channel; keeps
/// gateway handler futures `Send` while preserving the reply.
pub async fn spawn_run_and_wait(
    config: Config,
    paths: RuntimePaths,
    action: TasksAction,
) -> Result<Vec<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let cfg = config;
        let p = paths;
        tokio::task::spawn_local(async move {
            let result = execute_action(&cfg, &p, action).await;
            let _ = tx.send(result);
        });
    }
    rx.await
        .unwrap_or_else(|_| Err("error: /tasks run worker failed".to_string()))
}

fn tasks_usage() -> &'static str {
    "tasks commands: /tasks [board] [page] | show <id> | run <id> | block <workflow> <node> [reason] | unblock <workflow> <node> | approve <workflow> <node> | deny <workflow> <node> | remove <workflow>"
}

fn node_subject<'a>(tokens: &'a [String], sub: &str) -> Result<(&'a str, &'a str, String), String> {
    let id = tokens
        .get(1)
        .ok_or_else(|| format!("error: usage: /tasks {sub} <workflow> <node> [reason]"))?;
    let node = tokens
        .get(2)
        .ok_or_else(|| format!("error: usage: /tasks {sub} <workflow> <node> [reason]"))?;
    let reason = tokens
        .get(3..)
        .map(|rest| rest.join(" "))
        .unwrap_or_default();
    Ok((id.as_str(), node.as_str(), reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn test_config(root: &Path) -> Config {
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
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
"#,
            root.join("data").display(),
            root.join("work").display()
        );
        Config::parse_str(&text).expect("config")
    }

    fn spec_json(id: &str) -> String {
        format!(
            r#"{{
  "id": "{id}",
  "title": "Ship feature",
  "nodes": [
    {{"id": "research", "title": "Research"}},
    {{"id": "implementation", "title": "Implement", "depends_on": ["research"]}},
    {{"id": "review", "title": "Review", "depends_on": ["implementation"], "approval_required": true}}
  ]
}}"#
        )
    }

    #[test]
    fn add_validate_and_show_workflow() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let added = add_from_json(&paths, None, None, &spec_json("ship")).unwrap();
        assert!(
            added[0].contains("added workflow ship (3 nodes, 2 edges)"),
            "{added:?}"
        );
        let shown = show(&paths, "ship").unwrap().join("\n");
        assert!(shown.contains("status=pending"), "{shown}");
        assert!(shown.contains("research"));
        let listed = list(&paths, 0).unwrap();
        assert!(listed[0].contains("total 1"), "{listed:?}");
        assert!(listed[1].contains("ship"));
    }

    #[test]
    fn cyclic_workflow_is_rejected_before_any_file_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let cyclic = r#"{
          "id": "cycle",
          "title": "Cycle",
          "nodes": [
            {"id": "a", "title": "A", "depends_on": ["b"]},
            {"id": "b", "title": "B", "depends_on": ["a"]}
          ]
        }"#;
        let err = add_from_json(&paths, None, None, cyclic).unwrap_err();
        assert!(err.to_string().contains("cycle"), "{err}");
        let store = open_store(&paths).unwrap();
        assert!(store.get("cycle").is_err());
        assert_eq!(store.list_page(0, 10).total, 0);
        // Unknown dependency also rejected before effects.
        let unknown =
            r#"{"id":"u","title":"U","nodes":[{"id":"a","title":"A","depends_on":["nope"]}]}"#;
        assert!(add_from_json(&paths, None, None, unknown).is_err());
        assert_eq!(store.list_page(0, 10).total, 0);
    }

    #[test]
    fn block_unblock_approve_deny_and_board_paging() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        add_from_json(&paths, None, None, &spec_json("ship")).unwrap();
        block(&paths, "ship", "research", "waiting for data").unwrap();
        let shown = show(&paths, "ship").unwrap().join("\n");
        assert!(shown.contains("blocked"), "{shown}");
        unblock(&paths, "ship", "research").unwrap();
        approve(&paths, "ship", "review", false).unwrap();
        let denied = show(&paths, "ship").unwrap().join("\n");
        assert!(denied.contains("\"approval\": \"denied\""), "{denied}");
        approve(&paths, "ship", "review", true).unwrap();
        let approved = show(&paths, "ship").unwrap().join("\n");
        assert!(
            approved.contains("\"approval\": \"approved\""),
            "{approved}"
        );

        // Board combines tasks and workflows, paged and bounded.
        for i in 0..(BOARD_PAGE_SIZE + 2) {
            crate::tasks_cli::add(&config.data_dir, &format!("Task {i}")).unwrap();
        }
        let (entries, page, page_size, total) = board_entries(&paths, 0, 100).unwrap();
        assert_eq!(page, 0);
        assert_eq!(page_size, BOARD_PAGE_SIZE);
        assert_eq!(entries.len(), BOARD_PAGE_SIZE);
        assert!(total >= BOARD_PAGE_SIZE + 2);
        let (page1, _, _, _) = board_entries(&paths, 1, BOARD_PAGE_SIZE).unwrap();
        assert!(!page1.is_empty());
        let (_, bounded_page, _, _) = board_entries(&paths, 10_000, BOARD_PAGE_SIZE).unwrap();
        assert_eq!(bounded_page, MAX_BOARD_PAGE);
        let lines = board_lines(&paths, 0).unwrap();
        assert!(lines[0].contains("tasks board page 0"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tasks_command_board_and_actions() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        add_from_json(&paths, None, None, &spec_json("ship")).unwrap();
        let board = tasks_command(&config, &paths, "").await.unwrap();
        assert!(board[0].contains("tasks board page 0"));
        let blocked = tasks_command(&config, &paths, "block ship research nope")
            .await
            .unwrap();
        assert!(blocked[0].contains("blocked ship/research"), "{blocked:?}");
        let unblocked = tasks_command(&config, &paths, "unblock ship research")
            .await
            .unwrap();
        assert!(unblocked[0].contains("unblocked ship/research"));
        let listed = tasks_command(&config, &paths, "board 0").await.unwrap();
        assert!(listed.iter().any(|l| l.contains("workflow\tship")));
        // Cyclic definitions remain rejected through the command path too.
        assert!(tasks_command(&config, &paths, "run missing").await.is_err());
    }

    #[test]
    fn add_from_file_rejects_oversized_definition() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let file = tmp.path().join("big.json");
        std::fs::write(&file, "x".repeat(MAX_WORKFLOW_DEFINITION_BYTES + 1)).unwrap();
        assert!(add_from_file(&paths, None, None, &file).is_err());
    }
}
