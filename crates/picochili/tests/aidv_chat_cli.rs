//! Clap parsing tests and functional tests of `picochili aidv chat`
//! (natural AIDV conversation in one free-form text message): `chat_once`
//! wrapper with a canned model, `current.json` pointer persistence
//! between calls and config/worktrees resolution without network call.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command as ProcessCommand;
use std::sync::Mutex;

use clap::Parser;
use picochili::aidv_chat::{current_mission, ChatOptions, PhaseModel};
use picochili::aidv_chat_cli::{chat_once, resolve_worktree_root, run_aidv_chat};
use picochili::aidv_cli::execute_aidv_chat;
use picochili::aidv_flow::build_service;
use picochili::aidv_mode::AidvPhase;
use picochili::cli::AidvCommand;
use picochili::config::Config;
use picochili::paths::RuntimePaths;
use picochili::{Cli, Command};
use tempfile::TempDir;

const ASK_RESPONSE: &str = r#"{
  "questions": [
    {"id": "Q1", "text": "Which output format do you want?"},
    {"id": "Q2", "text": "Which filter scope?"}
  ]
}"#;

/// Canned per-phase model: each call consumes the next response and
/// records the seen phase.
struct FakeModel {
    responses: Mutex<VecDeque<String>>,
    calls: Mutex<Vec<(AidvPhase, String)>>,
}

impl FakeModel {
    fn new(responses: &[&str]) -> Self {
        Self {
            responses: Mutex::new(responses.iter().map(|r| r.to_string()).collect()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn phases(&self) -> Vec<AidvPhase> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(phase, _)| *phase)
            .collect()
    }
}

impl PhaseModel for FakeModel {
    fn complete(&self, phase: AidvPhase, prompt: &str) -> Result<String, String> {
        self.calls.lock().unwrap().push((phase, prompt.to_string()));
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "no canned response available".to_string())
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = ProcessCommand::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .expect("launch git");
    assert!(status.success(), "git {args:?} failed");
}

fn init_repo(repo: &Path) {
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Test"]);
    fs::write(repo.join("README.md"), "# AIDV test repository\n").unwrap();
    git(repo, &["add", "README.md"]);
    git(repo, &["commit", "-q", "-m", "commit initial"]);
}

const BASE_TOML: &str = r#"schema_version = 1
data_dir = "{DATA}"
workspace = "{WORKSPACE}"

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

fn test_config(data_dir: &Path, workspace: &Path, extra: &str) -> Config {
    let toml = BASE_TOML
        .replace("{DATA}", &data_dir.display().to_string())
        .replace("{WORKSPACE}", &workspace.display().to_string());
    Config::parse_str(&format!("{toml}{extra}")).expect("config de test valide")
}

#[test]
fn clap_parse_aidv_chat_capture_le_texte_libre() {
    let cli = Cli::try_parse_from(["picochili", "aidv", "chat", "Ajoute", "un", "export", "CSV"])
        .expect("aidv chat avec texte libre");
    match cli.command {
        Command::Aidv {
            store,
            command: AidvCommand::Chat { text },
        } => {
            assert!(store.is_none());
            assert_eq!(text, vec!["Ajoute", "un", "export", "CSV"]);
        }
        other => panic!("commande unexpected: {other:?}"),
    }

    // A single argument (text already quoted by the shell) remains a single message.
    let cli = Cli::try_parse_from(["picochili", "aidv", "chat", "Ajoute un export CSV"])
        .expect("aidv chat with a quoted argument");
    match cli.command {
        Command::Aidv {
            command: AidvCommand::Chat { text },
            ..
        } => assert_eq!(text, vec!["Ajoute un export CSV"]),
        other => panic!("commande unexpected: {other:?}"),
    }

    // `--store` placed before the subcommand is still recognized as a flag.
    let cli = Cli::try_parse_from([
        "picochili",
        "aidv",
        "--store",
        "/tmp/x",
        "chat",
        "Ajoute",
        "un",
        "export",
        "CSV",
    ])
    .expect("--store avant chat");
    match cli.command {
        Command::Aidv {
            store,
            command: AidvCommand::Chat { text },
        } => {
            assert_eq!(store, Some(std::path::PathBuf::from("/tmp/x")));
            assert_eq!(text, vec!["Ajoute", "un", "export", "CSV"]);
        }
        other => panic!("commande unexpected: {other:?}"),
    }

    // Sans texte : erreur d'usage clap.
    assert!(Cli::try_parse_from(["picochili", "aidv", "chat"]).is_err());
}

#[test]
fn chat_once_ouvre_une_mission_puis_avance_et_persiste_current_json() {
    let repo = TempDir::new().unwrap();
    let worktree = TempDir::new().unwrap();
    let store = TempDir::new().unwrap();
    init_repo(repo.path());

    let opts = ChatOptions {
        store_root: store.path().to_path_buf(),
        repo_root: repo.path().to_path_buf(),
        worktree_root: worktree.path().to_path_buf(),
        repo_label: "demo/repo".to_string(),
        owner: "u1".to_string(),
        chat: "cli".to_string(),
        mission_prefix: "M".to_string(),
        max_attempts: 1,
        require_gates: true,
        now_epoch_secs: 42,
    };

    // First simulated CLI call: mission opening + first question.
    let service = build_service(store.path(), repo.path(), worktree.path()).expect("service AIDV");
    let model = FakeModel::new(&[ASK_RESPONSE]);
    let r1 = chat_once(&service, &model, &opts, "Ajoute un export CSV").expect("opening");
    assert!(r1.contains("Mission "), "text: {r1}");
    assert!(r1.contains("opened"), "text: {r1}");
    assert!(r1.contains("Question 1/2"), "text: {r1}");
    assert!(r1.contains("Which output format"), "text: {r1}");
    assert!(
        !r1.contains("Which filter scope"),
        "Q2 must not be displayed yet: {r1}"
    );
    assert_eq!(model.phases(), vec![AidvPhase::Ask]);

    // The current.json pointer is written to disk under the owner|chat key.
    let mission_id = current_mission(store.path(), "u1", "cli").expect("current mission");
    assert!(mission_id.starts_with("M-"), "id: {mission_id}");
    assert!(mission_id.ends_with("-42"), "id: {mission_id}");
    let raw = fs::read_to_string(store.path().join("current.json")).expect("current.json");
    let json: serde_json::Value = serde_json::from_str(&raw).expect("current.json valide");
    assert_eq!(
        json["u1|cli"],
        serde_json::Value::String(mission_id.clone())
    );

    // Second simulated CLI call: new service (no state in memory),
    // same store/current.json → the recorded answer advances to Q2.
    let service2 =
        build_service(store.path(), repo.path(), worktree.path()).expect("service AIDV 2");
    let model2 = FakeModel::new(&[]);
    let r2 = chat_once(&service2, &model2, &opts, "CSV UTF-8").expect("Q1 answer");
    assert!(r2.contains("Question 2/2"), "text: {r2}");
    assert!(r2.contains("Which filter scope"), "text: {r2}");
    assert!(
        model2.phases().is_empty(),
        "answering Q1 does not call the model again"
    );

    let record = service2.load(&mission_id).expect("Ask record");
    assert_eq!(record.answers.len(), 1);
    assert_eq!(record.answers[0].question_id, "Q1");
    assert_eq!(record.answers[0].answer, "CSV UTF-8");
    assert_eq!(
        current_mission(store.path(), "u1", "cli").as_deref(),
        Some(mission_id.as_str()),
        "pointer stable between calls"
    );
}

#[test]
fn run_aidv_chat_refuse_texte_empty_et_signale_depot_non_git_sans_reseau() {
    let data_dir = TempDir::new().unwrap();
    let not_a_repo = TempDir::new().unwrap();
    let config = test_config(data_dir.path(), not_a_repo.path(), "");
    let paths = RuntimePaths::from_config(&config);

    // Empty message: refused before any model resolution.
    let error = run_aidv_chat(&config, &paths, data_dir.path(), "   ").expect_err("empty message");
    assert!(error.contains("empty message"), "erreur: {error}");

    // Non-git repository: readable failure before the model call (no network).
    let error = run_aidv_chat(&config, &paths, data_dir.path(), "Ajoute un export CSV")
        .expect_err("non-git repository");
    assert!(error.contains("git repository"), "erreur: {error}");
    assert!(
        !data_dir.path().join("aidv").join("current.json").exists(),
        "no pointer set without complete mission"
    );
}

#[test]
fn worktree_root_resout_relatif_sous_data_dir_et_defaut_sous_aidv() {
    let data_dir = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();

    let config = test_config(data_dir.path(), workspace.path(), "");
    assert_eq!(
        resolve_worktree_root(&config, data_dir.path()),
        data_dir.path().join("aidv").join("worktrees")
    );

    let config = test_config(
        data_dir.path(),
        workspace.path(),
        "\n[aidv]\nworktree_root = \"wt-relatif\"\n",
    );
    assert_eq!(
        resolve_worktree_root(&config, data_dir.path()),
        data_dir.path().join("wt-relatif")
    );

    let config = test_config(
        data_dir.path(),
        workspace.path(),
        "\n[aidv]\nworktree_root = \"/srv/aidv-worktrees\"\n",
    );
    assert_eq!(
        resolve_worktree_root(&config, data_dir.path()),
        std::path::PathBuf::from("/srv/aidv-worktrees")
    );
}

#[test]
fn execute_aidv_chat_message_empty_renvoie_le_code_usage() {
    let outcome = execute_aidv_chat("   ");
    assert_eq!(outcome.exit_code, 2);
    assert!(outcome.stdout.is_empty(), "stdout: {}", outcome.stdout);
    assert!(
        outcome.stderr.contains("empty message"),
        "{}",
        outcome.stderr
    );

    // Without any text: clap usage error via the simulated binary.
    let code = picochili::run_with_args(["picochili", "aidv", "chat"]);
    assert_eq!(code, 2);
    let code = picochili::run_with_args(["picochili", "aidv", "chat", "   "]);
    assert_eq!(code, 2);
}
