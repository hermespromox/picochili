//! End-to-end executable AIDV demonstration.
//!
//! Everything happens in temporary directories (git repository, worktrees,
//! store): the real working repository is never touched. The walkthrough covers:
//! 1. the Itemize gate (`start_mission`),
//! 2. the execution of a ticket in its sandbox (`run_ticket`),
//! 3. the decision table (`verify_mission`),
//! 4. the final state of the mission.
//!
//! Exit code: 0 if the mission ends `Verified`, 1 otherwise (or on error,
//! with diagnosis on stderr).

use std::fs;
use std::path::Path;
use std::process::Command;

use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    Criterion, MissionState, RequiredCheck, Ticket, TicketState,
};
use pico_aidv_run::{CheckRun, MissionService, ServiceConfig};
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;
use tempfile::TempDir;

const MISSION: &str = "DEMO-1";

/// Runs `git` in `dir` and fails if the command does not succeed.
fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Demo")
        .env("GIT_AUTHOR_EMAIL", "demo@example.com")
        .env("GIT_COMMITTER_NAME", "Demo")
        .env("GIT_COMMITTER_EMAIL", "demo@example.com")
        .output()
        .map_err(|e| format!("cannot launch git {args:?}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Prepares a small git repository in `repo` with an initial commit.
fn init_repo(repo: &Path) -> Result<(), String> {
    git(repo, &["init", "-q", "-b", "main"])?;
    git(repo, &["config", "user.email", "demo@example.com"])?;
    git(repo, &["config", "user.name", "Demo"])?;
    fs::write(repo.join("README.md"), "# AIDV demo\n")
        .map_err(|e| format!("writing README.md: {e}"))?;
    git(repo, &["add", "-A"])?;
    git(repo, &["commit", "-q", "-m", "init"])?;
    Ok(())
}

/// Runs the complete demonstration; returns `true` if the mission ends
/// `Verified`.
fn run() -> Result<bool, String> {
    // (1) Three temporary directories, automatically removed on exit.
    let repo_dir = TempDir::new().map_err(|e| format!("repo tempdir: {e}"))?;
    let wt_dir = TempDir::new().map_err(|e| format!("worktrees tempdir: {e}"))?;
    let store_dir = TempDir::new().map_err(|e| format!("store tempdir: {e}"))?;

    let repo = repo_dir.path().to_path_buf();
    let wt_root = wt_dir.path().to_path_buf();
    let store_root = store_dir.path().to_path_buf();

    init_repo(&repo)?;
    println!("Temporary repository initialized: {}", repo.display());

    // (2) Base SHA = HEAD of the temporary repository.
    let git_cfg = GitWriteConfig::default();
    let base = GitWorkspace::new(&repo, git_cfg.clone())
        .head_sha()
        .map_err(|e| format!("reading HEAD: {e}"))?;
    println!("Base SHA: {base}");

    // (3) Contract (1 criterion AC-01, 1 mandatory check "tests") and ticket T01.
    let contract = new_contract(
        MISSION,
        "Demonstrate a complete end-to-end AIDV cycle",
        vec![],
        vec!["no modification outside the temporary worktree".into()],
        vec![],
        vec![Criterion {
            id: "AC-01".into(),
            text: "README.md is present in the worktree".into(),
        }],
        vec![RequiredCheck {
            id: "tests".into(),
            description: "checks the presence of README.md".into(),
            command: None,
        }],
    )
    .map_err(|e| format!("invalid contract: {e}"))?;

    let tickets = vec![Ticket {
        id: "T01".into(),
        mission_id: MISSION.into(),
        title: "Verify the presence of README.md".into(),
        external_ref: None,
        depends_on: vec![],
        criteria_ids: vec!["AC-01".into()],
        state: TicketState::Planned,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }];

    // (4) Service opening and mission startup (Itemize gate).
    let config = ServiceConfig {
        repo_root: repo.clone(),
        worktree_root: wt_root.clone(),
        git: git_cfg.clone(),
        sandbox: SandboxConfig {
            timeout_secs: 20,
            max_output_bytes: 4096,
        },
    };
    let service = MissionService::open(&store_root, config)
        .map_err(|e| format!("service opening: {e}"))?;

    let record = service
        .start_mission(MISSION, "demo/repo", "demo", &base, &contract, &tickets)
        .map_err(|e| format!("start_mission : {e}"))?;
    println!(
        "1. Itemize gate crossed: state = {:?}, contract revision = {}, tickets = {}",
        record.state,
        record.contract.as_ref().map(|c| c.revision).unwrap_or(0),
        record.tickets.len()
    );

    // (5) Execution of ticket T01 in an isolated worktree under bwrap sandbox.
    let wt_path = wt_root.join("T01");
    let checks = vec![CheckRun {
        check_id: "tests".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "test -f README.md".into(),
        ],
        env: vec![],
        criteria_ids: vec!["AC-01".into()],
    }];
    let outcome = service
        .run_ticket(MISSION, "T01", "aidv-t01", &wt_path, &base, &checks)
        .map_err(|e| format!("run_ticket : {e}"))?;
    println!(
        "2. Ticket T01 executed in the sandbox: state = {:?}, passed = {}, blocked = {}, evidences = {:?}",
        outcome.ticket_state, outcome.passed, outcome.blocked, outcome.evidence_ids
    );

    // (6) Verification: candidate SHA re-read from the persisted record.
    let record = service
        .load(MISSION)
        .map_err(|e| format!("mission reload: {e}"))?;
    let candidate_sha = record
        .tickets
        .first()
        .and_then(|t| t.candidate_sha.clone())
        .or_else(|| record.evidences.last().map(|ev| ev.sha.clone()))
        .ok_or_else(|| "no candidate SHA or evidence in the record".to_string())?;

    let (evaluation, next_step) = service
        .verify_mission(MISSION, &candidate_sha)
        .map_err(|e| format!("verify_mission : {e}"))?;
    println!(
        "3. Decision: {:?} — covered criteria = {:?}, uncovered criteria = {:?}, missing checks = {:?}, failed checks = {:?}",
        next_step,
        evaluation.criteria_covered,
        evaluation.criteria_uncovered,
        evaluation.missing_checks,
        evaluation.failed_checks
    );

    // (7) Final state.
    let final_record = service
        .load(MISSION)
        .map_err(|e| format!("final reload: {e}"))?;
    println!("4. Final state: {:?}", final_record.state);

    Ok(final_record.state == MissionState::Verified)
}

fn main() {
    match run() {
        Ok(true) => std::process::exit(0),
        Ok(false) => {
            eprintln!("The mission did not end in state Verified");
            std::process::exit(1);
        }
        Err(err) => {
            eprintln!("AIDV error: {err}");
            std::process::exit(1);
        }
    }
}