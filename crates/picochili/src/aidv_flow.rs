//! AIDV flow wired to Telegram: `/feature`, `/aidv answer`, `/aidv go`,
//! gates `/aidv draft|confirm|reject` and execution `/aidv run`.
//!
//! The real model goes through `ReadOnlyTurnRunner` (sync) via the adapter
//! [`TurnRunnerModel`] which implements `pico_aidv_run::auto::ModelClient`.
//! Contract/plan drafts live outside the journal in
//! `<store_root>/drafts/<mission_id>.json`; only confirmation writes the
//! events (`record_contract` / `record_tickets`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use pico_aidv::model::{AskAnswer, Contract, MissionState, Ticket};
use pico_aidv_run::auto::ModelClient;
use pico_aidv_run::draft::{
    ask_questions_prompt, contract_prompt, parse_contract, parse_questions, parse_tickets,
    tickets_prompt, DraftContext,
};
use pico_aidv_run::llmcoder::LlmCoder;
use pico_aidv_run::{MissionService, ServiceConfig};
use pico_store::missions::validate_mission_id;
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;

use crate::turn_runner::ReadOnlyTurnRunner;

/// Maximum number of attempts per ticket for `/aidv run`.
pub const AIDV_MAX_ATTEMPTS: u32 = 2;

/// Directory of drafts outside the journal (`<store_root>/drafts`).
fn drafts_dir(store_root: &Path) -> PathBuf {
    store_root.join("drafts")
}

/// Draft file of a mission: `{kind:"contract"|"tickets", ...}`.
fn draft_path(store_root: &Path, mission_id: &str) -> PathBuf {
    drafts_dir(store_root).join(format!("{mission_id}.json"))
}

/// File containing the last rejection reason for a draft.
fn reject_path(store_root: &Path, mission_id: &str) -> PathBuf {
    drafts_dir(store_root).join(format!("{mission_id}.reject"))
}

/// Atomic write of a JSON file (creates the parent directory if needed).
fn write_json_atomic(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("cannot encode JSON: {error}"))?;
    pico_store::fsutil::atomic_write(path, &bytes).map_err(|error| {
        format!(
            "cannot atomically write {}: {error}",
            path.display()
        )
    })
}

/// Atomic write of a text file (creates the parent directory if needed).
fn write_text_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create directory {}: {error}",
                parent.display()
            )
        })?;
    }
    pico_store::fsutil::atomic_write(path, text.as_bytes()).map_err(|error| {
        format!(
            "cannot atomically write {}: {error}",
            path.display()
        )
    })
}

/// Reads the JSON draft of a mission. Absent → error inviting to `/aidv draft`.
fn read_draft(store_root: &Path, mission_id: &str) -> Result<serde_json::Value, String> {
    let path = draft_path(store_root, mission_id);
    let text = fs::read_to_string(&path)
        .map_err(|_| format!("no draft: /aidv draft {mission_id}"))?;
    serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|error| format!("unreadable draft for {mission_id}: {error}"))
}

/// Renders a contract draft: goal, decisions, AC-xx criteria,
/// mandatory checks (without the gate line).
fn render_contract_body(contract: &Contract) -> String {
    let mut out = format!("Goal: {}\n", contract.goal);
    if contract.decisions.is_empty() {
        out.push_str("Decisions: none\n");
    } else {
        out.push_str("Decisions:\n");
        for decision in &contract.decisions {
            out.push_str(&format!("- {}: {}\n", decision.id, decision.text));
        }
    }
    if !contract.exclusions.is_empty() {
        out.push_str("Exclusions:\n");
        for exclusion in &contract.exclusions {
            out.push_str(&format!("- {exclusion}\n"));
        }
    }
    if !contract.assumptions.is_empty() {
        out.push_str("Assumptions:\n");
        for assumption in &contract.assumptions {
            out.push_str(&format!("- {assumption}\n"));
        }
    }
    out.push_str("Acceptance criteria:\n");
    for criterion in &contract.criteria {
        out.push_str(&format!("- {}: {}\n", criterion.id, criterion.text));
    }
    out.push_str("Mandatory checks:\n");
    for check in &contract.required_checks {
        let command = check.command.as_deref().unwrap_or("(none)");
        out.push_str(&format!(
            "- {}: {} (command: {})\n",
            check.id, check.description, command
        ));
    }
    out
}

/// Renders a ticket plan (without the gate line).
fn render_tickets_body(mission_id: &str, tickets: &[Ticket]) -> String {
    let mut out = format!("AIDV mission {mission_id} — proposed plan (not recorded)\n");
    out.push_str("Tickets:\n");
    for ticket in tickets {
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
            "- {}: {}\n  depends on: {}\n  criteria: {}\n",
            ticket.id, ticket.title, depends_on, criteria
        ));
    }
    out
}

/// Builds the draft context (record repo, summary not provided) and
/// the request enriched with the eventual last rejection reason.
fn draft_context(
    store_root: &Path,
    mission_id: &str,
    record: &pico_aidv::model::MissionRecord,
    request: &str,
) -> (DraftContext, Option<PathBuf>) {
    let reject_file = reject_path(store_root, mission_id);
    let reject_reason = fs::read_to_string(&reject_file)
        .ok()
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty());
    let mut request_text = if request.trim().is_empty() {
        "(not provided)".to_string()
    } else {
        request.trim().to_string()
    };
    let pending_reject = if let Some(reason) = reject_reason {
        request_text.push_str(&format!(
            "\n\nRevision requested by the user: {reason}"
        ));
        Some(reject_file)
    } else {
        None
    };
    let ctx = DraftContext {
        mission_id: mission_id.to_string(),
        repo: record.repo.clone(),
        request: request_text,
        repo_summary: "(not provided)".to_string(),
    };
    (ctx, pending_reject)
}

/// Removes the reject file after it has been taken into account.
fn remove_reject_file(path: Option<PathBuf>) {
    if let Some(path) = path {
        let _ = fs::remove_file(path);
    }
}

/// Synchronous adapter: one read-only model turn per completion.
pub struct TurnRunnerModel {
    runner: Arc<dyn ReadOnlyTurnRunner>,
}

impl TurnRunnerModel {
    pub fn new(runner: Arc<dyn ReadOnlyTurnRunner>) -> Self {
        Self { runner }
    }
}

impl ModelClient for TurnRunnerModel {
    fn complete(&self, prompt: &str) -> Result<String, String> {
        self.runner.run(prompt)
    }
}

/// Opens the AIDV store and prepares the service with the default git
/// configuration and the bounded sandbox (120 s, 1 MiB of output).
pub fn build_service(
    store_root: &Path,
    repo_root: &Path,
    worktree_root: &Path,
) -> Result<MissionService, String> {
    let config = ServiceConfig {
        repo_root: repo_root.to_path_buf(),
        worktree_root: worktree_root.to_path_buf(),
        git: GitWriteConfig::default(),
        sandbox: SandboxConfig {
            timeout_secs: 120,
            max_output_bytes: 1_048_576,
        },
    };
    MissionService::open(store_root, config).map_err(|error| {
        format!(
            "cannot open AIDV store ({}): {error}",
            store_root.display()
        )
    })
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Valid mission identifier (`[A-Za-z0-9_-]{1,64}`): short slug of the
/// request followed by an epoch suffix in seconds.
pub fn mission_id_from_request(request: &str) -> String {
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
        if slug.len() >= 32 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("mission");
    }
    let suffix = format!("-{}", now_unix_secs());
    let max_slug = 64usize.saturating_sub(suffix.len());
    if slug.len() > max_slug {
        slug.truncate(max_slug);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    if slug.is_empty() {
        slug.push('m');
    }
    format!("{slug}{suffix}")
}

/// Simple repository summary: top-level entries (≤ 30, sorted) and
/// presence of `README*` / `Cargo.toml`.
fn repo_summary(repo_root: &Path) -> String {
    let mut entries: Vec<String> = Vec::new();
    if let Ok(read_dir) = fs::read_dir(repo_root) {
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".git" {
                continue;
            }
            entries.push(name);
        }
    }
    entries.sort();
    entries.truncate(30);
    let listing = if entries.is_empty() {
        "(empty)".to_string()
    } else {
        entries.join(", ")
    };
    let readme = ["README.md", "README", "README.txt"]
        .iter()
        .any(|name| repo_root.join(name).exists());
    let cargo = repo_root.join("Cargo.toml").exists();
    format!(
        "Root entries (max 30): {listing}\nREADME: {}\nCargo.toml: {}",
        if readme { "present" } else { "absent" },
        if cargo { "present" } else { "absent" }
    )
}

/// `/feature <request>`: creates the mission, has the model ask the Ask
/// questions and returns the mission id + the questions + the
/// `/aidv answer` / `/aidv go` instructions.
pub fn feature_start(
    service: &MissionService,
    model: &dyn ModelClient,
    repo_label: &str,
    owner: &str,
    repo_root: &Path,
    request: &str,
) -> Result<String, String> {
    let request = request.trim();
    if request.is_empty() {
        return Err("empty request: usage /feature <request>".to_string());
    }

    // Base SHA: requires a git repository with at least one commit.
    let base_sha = GitWorkspace::new(repo_root, GitWriteConfig::default())
        .head_sha()
        .map_err(|error| {
            format!(
                "git repository not found or without commit in {}: {error}",
                repo_root.display()
            )
        })?;

    let mission_id = mission_id_from_request(request);
    validate_mission_id(&mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;

    service
        .open_ask(&mission_id, repo_label, owner, &base_sha)
        .map_err(|error| format!("cannot open mission {mission_id}: {error}"))?;

    let ctx = DraftContext {
        mission_id: mission_id.clone(),
        repo: repo_label.to_string(),
        request: request.to_string(),
        repo_summary: repo_summary(repo_root),
    };
    let prompt = ask_questions_prompt(&ctx);
    let response = model
        .complete(&prompt)
        .map_err(|error| format!("Ask model call failed: {error}"))?;
    let questions =
        parse_questions(&response).map_err(|error| format!("invalid Ask response: {error}"))?;

    for question in &questions {
        service
            .ask_question(&mission_id, question)
            .map_err(|error| {
                format!(
                    "cannot record question {}: {error}",
                    question.id
                )
            })?;
    }

    let mut out = format!(
        "AIDV mission created: {mission_id}\nState: Ask\n\nQuestions:\n"
    );
    for question in &questions {
        out.push_str(&format!("{}. {}\n", question.id, question.text));
    }
    out.push_str(&format!(
        "\nAnswer: /aidv answer {mission_id} <Q-id> <answer>\nThen: /aidv go {mission_id}\n"
    ));
    Ok(out)
}

/// `/aidv answer <mission> <question_id> <text>`: records the answer
/// (no write if refused) then indicates the remaining questions.
pub fn answer_record(
    service: &MissionService,
    mission_id: &str,
    question_id: &str,
    answer: &str,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    let question_id = question_id.trim();
    let answer = answer.trim();
    if mission_id.is_empty() || question_id.is_empty() || answer.is_empty() {
        return Err("usage: /aidv answer <mission> <question_id> <answer>".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;

    service
        .record_answer(
            mission_id,
            &AskAnswer {
                question_id: question_id.to_string(),
                answer: answer.to_string(),
            },
        )
        .map_err(|error| {
            format!(
                "answer refused for mission {mission_id} / question {question_id}: {error}"
            )
        })?;

    let record = service
        .load(mission_id)
        .map_err(|error| format!("cannot reload mission {mission_id}: {error}"))?;
    let remaining: Vec<String> = record
        .questions
        .iter()
        .filter(|question| {
            !record
                .answers
                .iter()
                .any(|existing| existing.question_id == question.id)
        })
        .map(|question| question.id.clone())
        .collect();

    let mut out = format!(
        "Answer recorded for mission {mission_id} (question {question_id})."
    );
    if remaining.is_empty() {
        out.push_str(&format!(
            "\nAll questions are answered — /aidv go {mission_id}"
        ));
    } else {
        out.push_str(&format!("\nRemaining questions: {}", remaining.join(", ")));
    }
    Ok(out)
}

/// `/aidv go <mission> [rest]`: Itemize by the model (contract + tickets)
/// then `close_ask` → phase `Do`. No ticket is executed here.
pub fn itemize_start(
    service: &MissionService,
    model: &dyn ModelClient,
    mission_id: &str,
    request: &str,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv go <mission> [request]".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;

    let record = service
        .load(mission_id)
        .map_err(|error| format!("mission not found or unreadable ({mission_id}): {error}"))?;
    if record.state != MissionState::Ask {
        return Err(format!(
            "mission {mission_id} is not in phase Ask (state {:?}); /aidv go requires a mission in Ask",
            record.state
        ));
    }

    let request = if request.trim().is_empty() {
        "(not provided)"
    } else {
        request.trim()
    };
    let ctx = DraftContext {
        mission_id: mission_id.to_string(),
        repo: record.repo.clone(),
        request: request.to_string(),
        repo_summary: "(not provided)".to_string(),
    };

    let contract_response = model
        .complete(&contract_prompt(&ctx, &record.questions, &record.answers))
        .map_err(|error| format!("contract model call failed: {error}"))?;
    let contract = parse_contract(&contract_response, mission_id)
        .map_err(|error| format!("invalid contract response: {error}"))?;

    let tickets_response = model
        .complete(&tickets_prompt(&ctx, &contract))
        .map_err(|error| format!("tickets model call failed: {error}"))?;
    let tickets = parse_tickets(&tickets_response, mission_id, &contract)
        .map_err(|error| format!("invalid tickets response: {error}"))?;

    let record2 = service
        .close_ask(mission_id, &contract, &tickets)
        .map_err(|error| format!("cannot close Ask: {error}"))?;

    let mut out = format!(
        "AIDV mission {mission_id} — itemize finished\nGoal: {}\nRevision: {}\n\nTickets:",
        contract.goal, contract.revision
    );
    for ticket in &record2.tickets {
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
            "\n- {}: {}\n  depends on: {}\n  criteria: {}",
            ticket.id, ticket.title, depends_on, criteria
        ));
    }
    out.push_str(&format!("\n\nState: {:?}", record2.state));
    Ok(out)
}

/// `/aidv draft <mission> [request]`: generates a draft outside the journal.
///
/// - `Ask` without contract: requires at least one answer, writes the contract
///   (`contract_prompt` → `complete` → `parse_contract`) and writes it into
///   `<store_root>/drafts/<id>.json` (`kind: "contract"`) with gate G1;
/// - `Itemize` without tickets: splits the contract into tickets
///   (`tickets_prompt` → `complete` → `parse_tickets`) and writes it
///   (`kind: "tickets"`) with gate G2;
/// - later states: error indicating the step already crossed.
pub fn draft_start(
    service: &MissionService,
    store_root: &Path,
    model: &dyn ModelClient,
    mission_id: &str,
    request: &str,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv draft <mission> [request]".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;

    let record = service
        .load(mission_id)
        .map_err(|error| format!("mission not found or unreadable ({mission_id}): {error}"))?;

    match &record.state {
        MissionState::Ask => {
            if record.answers.is_empty() {
                return Err(format!(
                    "answer the mission {mission_id} questions first: /aidv answer {mission_id} <Q-id> <answer>"
                ));
            }
            let (ctx, pending_reject) = draft_context(store_root, mission_id, &record, request);
            let response = model
                .complete(&contract_prompt(&ctx, &record.questions, &record.answers))
                .map_err(|error| format!("contract model call failed: {error}"))?;
            let contract = parse_contract(&response, mission_id)
                .map_err(|error| format!("invalid contract response: {error}"))?;

            let value = serde_json::json!({"kind": "contract", "contract": contract});
            write_json_atomic(&draft_path(store_root, mission_id), &value)?;
            remove_reject_file(pending_reject);

            let mut out = format!(
                "AIDV mission {mission_id} — contract draft (not recorded)\n"
            );
            out.push_str(&render_contract_body(&contract));
            out.push_str(&format!(
                "GATE Ask→Itemize: /aidv confirm {mission_id} to record · /aidv reject {mission_id} <reason> to revise"
            ));
            Ok(out)
        }
        MissionState::Itemize => {
            if !record.tickets.is_empty() {
                return Err(format!(
                    "plan already recorded for mission {mission_id}: /aidv run {mission_id}"
                ));
            }
            let contract = record.contract.as_ref().ok_or_else(|| {
                format!("mission {mission_id} in phase Itemize without recorded contract")
            })?;
            let (ctx, pending_reject) = draft_context(store_root, mission_id, &record, request);
            let response = model
                .complete(&tickets_prompt(&ctx, contract))
                .map_err(|error| format!("tickets model call failed: {error}"))?;
            let tickets = parse_tickets(&response, mission_id, contract)
                .map_err(|error| format!("invalid tickets response: {error}"))?;

            let value = serde_json::json!({"kind": "tickets", "tickets": tickets});
            write_json_atomic(&draft_path(store_root, mission_id), &value)?;
            remove_reject_file(pending_reject);

            let mut out = render_tickets_body(mission_id, &tickets);
            out.push_str(&format!("GATE Itemize→Do: /aidv confirm {mission_id}"));
            Ok(out)
        }
        MissionState::Do => Err(format!(
            "plan already recorded for mission {mission_id}: /aidv run {mission_id}"
        )),
        MissionState::Verified => Err(format!(
            "mission {mission_id} already verified: step crossed (/aidv show {mission_id})"
        )),
        other => Err(format!(
            "step already crossed for mission {mission_id} (state {:?}): /aidv show {mission_id}",
            other
        )),
    }
}

/// `/aidv confirm <mission> [request]`: records the draft in the journal.
///
/// - `kind: "contract"`: `record_contract` (Ask → Itemize), removes the
///   draft, immediately prepares the plan draft and displays gate G2;
/// - `kind: "tickets"`: `record_tickets` (Itemize → Do), removes the
///   draft and invites to `/aidv run <id>`.
pub fn confirm_start(
    service: &MissionService,
    store_root: &Path,
    model: &dyn ModelClient,
    mission_id: &str,
    request: &str,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv confirm <mission> [request]".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;

    let draft = read_draft(store_root, mission_id)?;
    let kind = draft
        .get("kind")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let draft_file = draft_path(store_root, mission_id);
    let reject_file = reject_path(store_root, mission_id);

    match kind {
        "contract" => {
            let contract_value = draft
                .get("contract")
                .ok_or_else(|| format!("incomplete contract draft for {mission_id}"))?;
            let contract: Contract = serde_json::from_value(contract_value.clone())
                .map_err(|error| format!("invalid contract draft: {error}"))?;
            service
                .record_contract(mission_id, &contract)
                .map_err(|error| format!("cannot record contract: {error}"))?;
            let _ = fs::remove_file(&draft_file);
            let _ = fs::remove_file(&reject_file);

            // Immediately continues with the plan draft (Itemize).
            let record = service
                .load(mission_id)
                .map_err(|error| format!("cannot reload mission {mission_id}: {error}"))?;
            let contract_ref = record.contract.as_ref().unwrap_or(&contract);
            let (ctx, pending_reject) = draft_context(store_root, mission_id, &record, request);
            let response = model
                .complete(&tickets_prompt(&ctx, contract_ref))
                .map_err(|error| {
                    format!(
                        "contract recorded (phase Itemize) but tickets model call failed: {error}"
                    )
                })?;
            let tickets = parse_tickets(&response, mission_id, contract_ref).map_err(|error| {
                format!("contract recorded (phase Itemize) but invalid tickets response: {error}")
            })?;
            let value = serde_json::json!({"kind": "tickets", "tickets": tickets});
            write_json_atomic(&draft_file, &value)?;
            remove_reject_file(pending_reject);

            let mut out = String::from("Contract recorded (phase Itemize).\n\n");
            out.push_str(&render_tickets_body(mission_id, &tickets));
            out.push_str(&format!(
                "GATE Itemize→Do: /aidv confirm {mission_id} to start the Do"
            ));
            Ok(out)
        }
        "tickets" => {
            let tickets_value = draft
                .get("tickets")
                .ok_or_else(|| format!("incomplete plan draft for {mission_id}"))?;
            let tickets: Vec<Ticket> = serde_json::from_value(tickets_value.clone())
                .map_err(|error| format!("invalid plan draft: {error}"))?;
            service
                .record_tickets(mission_id, &tickets)
                .map_err(|error| format!("cannot record tickets: {error}"))?;
            let _ = fs::remove_file(&draft_file);
            let _ = fs::remove_file(&reject_file);
            Ok(format!(
                "Plan recorded (phase Do). Launch execution: /aidv run {mission_id}"
            ))
        }
        other => Err(format!(
            "unknown draft type ({other}) for mission {mission_id}"
        )),
    }
}

/// `/aidv reject <mission> [reason]`: removes the draft and records the
/// rejection reason so the next `/aidv draft` provides it to the model.
pub fn reject_start(store_root: &Path, mission_id: &str, reason: &str) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv reject <mission> [reason]".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;

    let path = draft_path(store_root, mission_id);
    if !path.exists() {
        return Err(format!(
            "no draft to reject for mission {mission_id}: /aidv draft {mission_id}"
        ));
    }
    fs::remove_file(&path)
        .map_err(|error| format!("cannot delete draft: {error}"))?;

    let reason = reason.trim();
    let reject_file = reject_path(store_root, mission_id);
    if reason.is_empty() {
        let _ = fs::remove_file(&reject_file);
        Ok(format!(
            "Draft rejected. Regenerate: /aidv draft {mission_id}"
        ))
    } else {
        write_text_atomic(&reject_file, reason)?;
        Ok(format!(
            "Draft rejected (reason: {reason}). Regenerate: /aidv draft {mission_id}"
        ))
    }
}

/// `/aidv run <mission>`: executes the parallel Do by waves with `LlmCoder`
/// (Do phase model provided by the caller via `model`).
pub fn run_start(
    service: &MissionService,
    model: &dyn ModelClient,
    mission_id: &str,
    max_attempts: u32,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv run <mission>".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;

    let coder = LlmCoder::new(model);
    let outcome = service
        .auto_run_tickets_parallel(mission_id, &coder, max_attempts)
        .map_err(|error| format!("{error}"))?;

    let mut out = format!("AIDV mission {mission_id} — parallel Do\n");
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
        "Final SHA: {}\n",
        outcome.final_sha.as_deref().unwrap_or("-")
    ));
    let decision = if outcome.verified {
        "Verified".to_string()
    } else if let Some(step) = &outcome.next_step {
        format!("{step:?}")
    } else {
        "not verified (not all tickets accepted)".to_string()
    };
    out.push_str(&format!("decision: {decision}\n"));
    out.push_str(&outcome.report_text);
    Ok(out)
}