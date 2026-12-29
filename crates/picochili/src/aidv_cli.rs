//! Consultation of AIDV missions (`picochili aidv ...`): `list`, `show`,
//! `tickets`, `verify` and `report` (read-only), plus `chat` (one natural
//! AIDV conversation turn via `aidv_chat_cli::run_aidv_chat`).
//!
//! This module reads the mission journal (`pico-store::missions`) and replays
//! the evidences with the `pico-aidv` engine (`evaluate_mission` + `decide`).
//! No consultation command writes to the journal and none triggers a state
//! transition: `verify` observes a decision, it does not apply it. Only `chat`
//! advances the current mission (questions, drafts, execution) by resolving
//! the current configuration.
//!
//! Exit codes:
//! - `0` success (and `Verified` decision for `verify`);
//! - `2` usage (invalid mission identifier, empty message, unreadable config);
//! - `3` (`ExitCode::Policy`) verification decision other than
//!   `Verified`, or verification impossible because of a missing contract;
//! - `6` (`ExitCode::StorageRecovery`) unreadable store/journal, mission
//!   not found or `chat` conversation failure.
//!
//! `run_aidv_command` returns the `i32` code directly, which allows tests to
//! call it without going through the binary.

use std::path::{Path, PathBuf};

use pico_aidv::model::MissionRecord;
use pico_aidv::model::Ticket;
use pico_aidv::verify::{decide, evaluate_mission, Evaluation, NextStep};
use pico_store::missions::{validate_mission_id, MissionStore};
use pico_store::StoreError;

use crate::cli::AidvCommand;
use crate::exit::ExitCode;

/// Textual result of an `aidv` subcommand (output + exit code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AidvOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Default root directory of the mission store: `<data_dir>/aidv`.
///
/// Follows the `paths` convention: default configuration if it is readable,
/// otherwise `paths::default_data_dir()` (overridable via
/// `PICOCHILI_DATA_DIR`).
pub fn default_store_dir() -> PathBuf {
    let config_path = crate::paths::resolve_config_path(None);
    let data_dir = if config_path.exists() {
        match crate::config::Config::load(&config_path) {
            Ok(config) => config.data_dir,
            Err(_) => crate::paths::default_data_dir(),
        }
    } else {
        crate::paths::default_data_dir()
    };
    data_dir.join("aidv")
}

/// Executes an `aidv` subcommand and returns its outputs and its exit code,
/// without writing to stdout/stderr (directly usable in tests).
pub fn execute_aidv(command: &AidvCommand, store_dir: Option<&Path>) -> AidvOutcome {
    let default_dir;
    let dir = match store_dir {
        Some(dir) => dir,
        None => {
            default_dir = default_store_dir();
            &default_dir
        }
    };
    match command {
        AidvCommand::List => list(dir),
        AidvCommand::Show { mission_id } => show(dir, mission_id),
        AidvCommand::Tickets { mission_id } => tickets(dir, mission_id),
        AidvCommand::Verify { mission_id, sha } => verify(dir, mission_id, sha),
        AidvCommand::Report { mission_id, sha } => report(dir, mission_id, sha.as_deref()),
        AidvCommand::Chat { text } => execute_aidv_chat(&text.join(" ")),
    }
}

/// One natural AIDV conversation turn (`picochili aidv chat <text>`):
/// resolves the current configuration and paths (like the other CLI commands:
/// `resolve_config_path`, `Config::load`, `RuntimePaths::from_config`), then
/// delegates to `aidv_chat_cli::run_aidv_chat`.
///
/// An empty message or unreadable config return usage code `2`; a
/// conversation failure (model, repository, store) returns storage code `6`.
pub fn execute_aidv_chat(text: &str) -> AidvOutcome {
    let text = text.trim();
    if text.is_empty() {
        return failure(
            ExitCode::UsageConfig,
            "aidv: empty message (usage: picochili aidv chat <text>)",
        );
    }
    let config_path = crate::paths::resolve_config_path(None);
    let config = match crate::config::Config::load(&config_path) {
        Ok(config) => config,
        Err(error) => return failure(ExitCode::UsageConfig, format!("aidv: {error}")),
    };
    let paths = crate::paths::RuntimePaths::from_config(&config);
    let data_dir = config.data_dir.clone();
    match crate::aidv_chat_cli::run_aidv_chat(&config, &paths, &data_dir, text) {
        Ok(reply) => ok_outcome(reply),
        Err(message) => failure(ExitCode::StorageRecovery, format!("aidv: {message}")),
    }
}

/// Executes an `aidv` subcommand, prints its outputs and returns the process
/// exit code.
pub fn run_aidv_command(command: &AidvCommand, store_dir: Option<&Path>) -> i32 {
    let outcome = execute_aidv(command, store_dir);
    if !outcome.stdout.is_empty() {
        println!("{}", outcome.stdout);
    }
    if !outcome.stderr.is_empty() {
        eprintln!("{}", outcome.stderr);
    }
    outcome.exit_code
}

fn ok_outcome(stdout: String) -> AidvOutcome {
    AidvOutcome {
        exit_code: ExitCode::Ok.as_i32(),
        stdout,
        stderr: String::new(),
    }
}

fn failure(exit: ExitCode, message: impl Into<String>) -> AidvOutcome {
    AidvOutcome {
        exit_code: exit.as_i32(),
        stdout: String::new(),
        stderr: message.into(),
    }
}

fn store_failure(error: StoreError) -> AidvOutcome {
    match error {
        StoreError::InvalidInput(message) => {
            failure(ExitCode::UsageConfig, format!("aidv: {message}"))
        }
        other => failure(ExitCode::StorageRecovery, format!("aidv: {other}")),
    }
}

/// Opens the store only if it already exists (`missions` directory present),
/// without creating directories: `aidv` commands stay read-only.
fn open_existing_store(store_dir: &Path) -> Result<Option<MissionStore>, StoreError> {
    if !store_dir.join("missions").is_dir() {
        return Ok(None);
    }
    MissionStore::open(store_dir).map(Some)
}

fn mission_not_found(mission_id: &str) -> AidvOutcome {
    failure(
        ExitCode::StorageRecovery,
        format!("aidv: mission not found: {mission_id}"),
    )
}

/// Loads and replays a mission. Nonexistent mission, invalid identifier or
/// corrupted journal produce a clear message (never a panic).
fn load_mission(store_dir: &Path, mission_id: &str) -> Result<MissionRecord, AidvOutcome> {
    if let Err(error) = validate_mission_id(mission_id) {
        return Err(store_failure(error));
    }
    let store = match open_existing_store(store_dir) {
        Ok(Some(store)) => store,
        Ok(None) => return Err(mission_not_found(mission_id)),
        Err(error) => return Err(store_failure(error)),
    };
    let path = match store.mission_path(mission_id) {
        Ok(path) => path,
        Err(error) => return Err(store_failure(error)),
    };
    if !path.is_file() {
        return Err(mission_not_found(mission_id));
    }
    store.replay(mission_id).map_err(|error| {
        failure(
            ExitCode::StorageRecovery,
            format!("aidv: unreadable journal for mission {mission_id}: {error}"),
        )
    })
}

fn list(store_dir: &Path) -> AidvOutcome {
    let store = match open_existing_store(store_dir) {
        Ok(Some(store)) => store,
        Ok(None) => return ok_outcome(format_list(&[])),
        Err(error) => return store_failure(error),
    };
    match store.list_missions() {
        Ok(missions) => ok_outcome(format_list(&missions)),
        Err(error) => store_failure(error),
    }
}

/// One line per mission, or "no mission" if the store is empty.
fn format_list(missions: &[String]) -> String {
    if missions.is_empty() {
        "no mission".to_string()
    } else {
        missions.join("\n")
    }
}

fn show(store_dir: &Path, mission_id: &str) -> AidvOutcome {
    match load_mission(store_dir, mission_id) {
        Ok(record) => ok_outcome(format_show(&record)),
        Err(outcome) => outcome,
    }
}

/// Readable summary of a replayed mission.
fn format_show(record: &MissionRecord) -> String {
    let revision = match &record.contract {
        Some(contract) => contract.revision.to_string(),
        None => "none".to_string(),
    };
    [
        format!("id: {}", record.id),
        format!("state: {:?}", record.state),
        format!("phase: {:?}", record.state.phase()),
        format!("contract revision: {revision}"),
        format!("tickets: {}", record.tickets.len()),
        format!("evidences: {}", record.evidences.len()),
    ]
    .join("\n")
}

fn tickets(store_dir: &Path, mission_id: &str) -> AidvOutcome {
    match load_mission(store_dir, mission_id) {
        Ok(record) => ok_outcome(format_tickets(&record.tickets)),
        Err(outcome) => outcome,
    }
}

/// One block per ticket (id, state, dependencies, criteria, attempt).
fn format_tickets(tickets: &[Ticket]) -> String {
    if tickets.is_empty() {
        return "no ticket".to_string();
    }
    tickets
        .iter()
        .map(format_ticket)
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_ticket(ticket: &Ticket) -> String {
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
    format!(
        "ticket: {}\n  state: {:?}\n  dependencies: {}\n  criteria: {}\n  attempt: {}",
        ticket.id, ticket.state, depends_on, criteria, ticket.attempt
    )
}

/// Deterministic text report of a mission (read-only): built by
/// `pico_aidv_run::report::build_report` then rendered by `render_text`.
fn report(store_dir: &Path, mission_id: &str, sha: Option<&str>) -> AidvOutcome {
    let record = match load_mission(store_dir, mission_id) {
        Ok(record) => record,
        Err(outcome) => return outcome,
    };
    let mission_report = pico_aidv_run::report::build_report(&record, sha);
    ok_outcome(pico_aidv_run::report::render_text(&mission_report))
}

fn verify(store_dir: &Path, mission_id: &str, sha: &str) -> AidvOutcome {
    let record = match load_mission(store_dir, mission_id) {
        Ok(record) => record,
        Err(outcome) => return outcome,
    };
    let contract = match &record.contract {
        Some(contract) => contract,
        None => {
            return failure(
                ExitCode::Policy,
                format!("aidv: mission {mission_id} has no contract: verification impossible"),
            )
        }
    };
    let evaluation = evaluate_mission(contract, &record.evidences, sha);
    let decision = decide(&evaluation);
    let stdout = format_verify(&evaluation, &decision);
    if decision == NextStep::Verified {
        ok_outcome(stdout)
    } else {
        // Non-conclusive decision: report on stdout, code distinct from 0.
        AidvOutcome {
            exit_code: ExitCode::Policy.as_i32(),
            stdout,
            stderr: String::new(),
        }
    }
}

fn format_list_items(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_string()
    } else {
        items.join(", ")
    }
}

fn format_decision(decision: &NextStep) -> String {
    match decision {
        NextStep::Verified => "Verified".to_string(),
        NextStep::ReturnToDo { reason } => format!("ReturnToDo (reason: {reason})"),
        NextStep::ReturnToItemize { reason } => format!("ReturnToItemize (reason: {reason})"),
        NextStep::ReturnToAsk { reason } => format!("ReturnToAsk (reason: {reason})"),
        NextStep::Blocked { reason } => format!("Blocked (reason: {reason})"),
    }
}

/// Verification report: evaluation lists then deterministic decision.
/// The word `Verified` appears only when the decision is `Verified`.
fn format_verify(evaluation: &Evaluation, decision: &NextStep) -> String {
    [
        format!("candidate: {}", evaluation.candidate_sha),
        format!("contract revision: {}", evaluation.contract_revision),
        format!(
            "criteria_covered: {}",
            format_list_items(&evaluation.criteria_covered)
        ),
        format!(
            "criteria_uncovered: {}",
            format_list_items(&evaluation.criteria_uncovered)
        ),
        format!(
            "failed_checks: {}",
            format_list_items(&evaluation.failed_checks)
        ),
        format!(
            "missing_checks: {}",
            format_list_items(&evaluation.missing_checks)
        ),
        format!(
            "not_run_checks: {}",
            format_list_items(&evaluation.not_run_checks)
        ),
        format!("decision: {}", format_decision(decision)),
    ]
    .join("\n")
}
