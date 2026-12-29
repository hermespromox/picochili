//! Executable demonstration of the **fully automatic** AIDV pipeline, without network.
//!
//! A fake model (`ModelClient` with canned JSON responses) plays the role of
//! the model; the git repository, the worktrees and the store are temporary; the
//! bwrap sandbox is real. Walkthrough covered:
//! 1. `auto_ask`: the model proposes questions, we answer them;
//! 2. `auto_itemize`: the model writes the contract (with an executable check
//!    `test -f hello.txt`) and the tickets → mission in phase `Do`;
//! 3. `auto_run_tickets_parallel` with `LlmCoder`: the model writes
//!    `hello.txt`, the sandbox executes the check, the mission is verified;
//! 4. final state of the mission (`Verified` expected).
//!
//! Exit code: 0 if the mission ends `Verified`, 1 otherwise (or on error,
//! with diagnosis on stderr).

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use pico_aidv::model::{AskAnswer, MissionState};
use pico_aidv_run::auto::ModelClient;
use pico_aidv_run::llmcoder::LlmCoder;
use pico_aidv_run::{MissionService, ServiceConfig};
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;
use tempfile::TempDir;

const MISSION: &str = "DEMO-AUTO";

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
    fs::write(repo.join("README.md"), "# automatic AIDV demo\n")
        .map_err(|e| format!("writing README.md: {e}"))?;
    git(repo, &["add", "-A"])?;
    git(repo, &["commit", "-q", "-m", "init"])?;
    Ok(())
}

/// Fake model client: canned JSON responses served in call order
/// (`Mutex<VecDeque<String>>` provides `Send + Sync` without network).
struct FakeModel {
    responses: Mutex<VecDeque<String>>,
}

impl FakeModel {
    fn new(responses: &[&str]) -> Self {
        Self {
            responses: Mutex::new(responses.iter().map(|r| r.to_string()).collect()),
        }
    }
}

impl ModelClient for FakeModel {
    fn complete(&self, _prompt: &str) -> Result<String, String> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "no canned response available".to_string())
    }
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

    // (2) Base SHA = HEAD of the temporary repository, then service opening.
    let git_cfg = GitWriteConfig::default();
    let base = GitWorkspace::new(&repo, git_cfg.clone())
        .head_sha()
        .map_err(|e| format!("reading HEAD: {e}"))?;

    let config = ServiceConfig {
        repo_root: repo.clone(),
        worktree_root: wt_root.clone(),
        git: git_cfg,
        sandbox: SandboxConfig {
            timeout_secs: 20,
            max_output_bytes: 4096,
        },
    };
    let service = MissionService::open(&store_root, config)
        .map_err(|e| format!("service opening: {e}"))?;

    // (3) Fake model: canned responses in the exact call order:
    // questions → contract (check `test -f hello.txt`) → tickets (T1) →
    // files written by the Coder (`hello.txt`).
    let model = FakeModel::new(&[
        r#"{"questions":[{"id":"Q1","text":"Which file name?"},{"id":"Q2","text":"Expected content?"}]}"#,
        r#"{"goal":"Add hello.txt","decisions":[{"id":"D1","text":"hello.txt file at the root"}],"exclusions":[],"assumptions":[],"criteria":[{"id":"AC-01","text":"hello.txt exists"}],"required_checks":[{"id":"tests","description":"check hello.txt","command":"test -f hello.txt"}]}"#,
        r#"{"tickets":[{"id":"T1","title":"Write hello.txt","depends_on":[],"criteria_ids":["AC-01"]}]}"#,
        r#"{"files":[{"path":"hello.txt","content":"hi\n"}]}"#,
    ]);

    // (4) Automatic Ask: the model asks the questions, we answer them.
    let questions = service
        .auto_ask(
            MISSION,
            "demo/repo",
            "demo",
            &base,
            "Add hello.txt",
            "demo repository",
            &model,
        )
        .map_err(|e| format!("auto_ask: {e}"))?;
    println!("1. Ask (model): {} questions", questions.len());
    for question in &questions {
        println!("   - {} : {}", question.id, question.text);
        service
            .record_answer(
                MISSION,
                &AskAnswer {
                    question_id: question.id.clone(),
                    answer: "yes".into(),
                },
            )
            .map_err(|e| format!("record_answer ({}): {e}", question.id))?;
    }

    // (5) Automatic Itemize: contract rev 1 + tickets → mission in phase Do.
    let record = service
        .auto_itemize(MISSION, "Add hello.txt", "demo repository", &model)
        .map_err(|e| format!("auto_itemize: {e}"))?;
    println!(
        "2. Itemize (model): contract rev {}, state = {:?}, tickets = {}",
        record.contract.as_ref().map(|c| c.revision).unwrap_or(0),
        record.state,
        record.tickets.len()
    );

    // (6) Parallel Do: LlmCoder writes hello.txt, the sandbox executes the check.
    let coder = LlmCoder::new(&model);
    let outcome = service
        .auto_run_tickets_parallel(MISSION, &coder, 2)
        .map_err(|e| format!("auto_run_tickets_parallel: {e}"))?;
    println!(
        "3. Parallel Do (LlmCoder + sandbox): {} wave(s)",
        outcome.waves.len()
    );
    for (index, wave) in outcome.waves.iter().enumerate() {
        println!(
            "   - wave {}: tickets = {:?}, accepted = {:?}, failed = {:?}, blocked = {:?}",
            index + 1,
            wave.ticket_ids,
            wave.accepted,
            wave.failed,
            wave.blocked
        );
    }
    println!(
        "   - verified = {}, next step = {:?}, final SHA = {:?}",
        outcome.verified, outcome.next_step, outcome.final_sha
    );
    println!("   - report excerpt:");
    for line in outcome.report_text.lines().take(5) {
        println!("     {line}");
    }

    // (7) Final state.
    let final_record = service
        .load(MISSION)
        .map_err(|e| format!("final reload: {e}"))?;
    println!("4. Final state: {:?}", final_record.state);

    Ok(outcome.verified && final_record.state == MissionState::Verified)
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