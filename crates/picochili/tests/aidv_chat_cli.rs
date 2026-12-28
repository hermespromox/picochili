//! Tests de parsing clap et tests fonctionnels de `picochili aidv chat`
//! (conversation AIDV naturelle en un message texte libre) : wrapper
//! `chat_once` avec un modèle cané, persistance du pointeur `current.json`
//! entre appels et résolution config/worktrees sans appel réseau.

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
    {"id": "Q1", "text": "Quel format de sortie veux-tu ?"},
    {"id": "Q2", "text": "Quel périmètre de filtres ?"}
  ]
}"#;

/// Modèle par phase cané : chaque appel consomme la prochaine réponse et
/// enregistre la phase vue.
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
        self.calls
            .lock()
            .unwrap()
            .push((phase, prompt.to_string()));
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "aucune réponse canée disponible".to_string())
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
        .expect("lancer git");
    assert!(status.success(), "git {args:?} a échoué");
}

fn init_repo(repo: &Path) {
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Test"]);
    fs::write(repo.join("README.md"), "# dépôt de test AIDV\n").unwrap();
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
    let cli = Cli::try_parse_from([
        "picochili",
        "aidv",
        "chat",
        "Ajoute",
        "un",
        "export",
        "CSV",
    ])
    .expect("aidv chat avec texte libre");
    match cli.command {
        Command::Aidv {
            store,
            command: AidvCommand::Chat { text },
        } => {
            assert!(store.is_none());
            assert_eq!(text, vec!["Ajoute", "un", "export", "CSV"]);
        }
        other => panic!("commande inattendue: {other:?}"),
    }

    // Un seul argument (texte déjà cité par le shell) reste un message unique.
    let cli = Cli::try_parse_from(["picochili", "aidv", "chat", "Ajoute un export CSV"])
        .expect("aidv chat avec un argument cité");
    match cli.command {
        Command::Aidv {
            command: AidvCommand::Chat { text },
            ..
        } => assert_eq!(text, vec!["Ajoute un export CSV"]),
        other => panic!("commande inattendue: {other:?}"),
    }

    // `--store` placé avant la sous-commande reste reconnu comme drapeau.
    let cli = Cli::try_parse_from([
        "picochili", "aidv", "--store", "/tmp/x", "chat", "Ajoute", "un", "export", "CSV",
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
        other => panic!("commande inattendue: {other:?}"),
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

    // Premier appel CLI simulé : ouverture de mission + première question.
    let service = build_service(store.path(), repo.path(), worktree.path()).expect("service AIDV");
    let model = FakeModel::new(&[ASK_RESPONSE]);
    let r1 = chat_once(&service, &model, &opts, "Ajoute un export CSV").expect("ouverture");
    assert!(r1.contains("Mission "), "texte: {r1}");
    assert!(r1.contains("ouverte"), "texte: {r1}");
    assert!(r1.contains("Question 1/2"), "texte: {r1}");
    assert!(r1.contains("Quel format de sortie"), "texte: {r1}");
    assert!(
        !r1.contains("Quel périmètre de filtres"),
        "Q2 ne doit pas encore être affichée: {r1}"
    );
    assert_eq!(model.phases(), vec![AidvPhase::Ask]);

    // Le pointeur current.json est écrit sur disque sous la clé owner|chat.
    let mission_id = current_mission(store.path(), "u1", "cli").expect("mission courante");
    assert!(mission_id.starts_with("M-"), "id: {mission_id}");
    assert!(mission_id.ends_with("-42"), "id: {mission_id}");
    let raw = fs::read_to_string(store.path().join("current.json")).expect("current.json");
    let json: serde_json::Value = serde_json::from_str(&raw).expect("current.json valide");
    assert_eq!(json["u1|cli"], serde_json::Value::String(mission_id.clone()));

    // Deuxième appel CLI simulé : nouveau service (aucun état en mémoire),
    // même store/current.json → la réponse enregistrée fait avancer à Q2.
    let service2 =
        build_service(store.path(), repo.path(), worktree.path()).expect("service AIDV 2");
    let model2 = FakeModel::new(&[]);
    let r2 = chat_once(&service2, &model2, &opts, "CSV UTF-8").expect("réponse Q1");
    assert!(r2.contains("Question 2/2"), "texte: {r2}");
    assert!(r2.contains("Quel périmètre de filtres"), "texte: {r2}");
    assert!(
        model2.phases().is_empty(),
        "répondre à Q1 ne rappelle pas le modèle"
    );

    let record = service2.load(&mission_id).expect("record Ask");
    assert_eq!(record.answers.len(), 1);
    assert_eq!(record.answers[0].question_id, "Q1");
    assert_eq!(record.answers[0].answer, "CSV UTF-8");
    assert_eq!(
        current_mission(store.path(), "u1", "cli").as_deref(),
        Some(mission_id.as_str()),
        "pointeur stable entre appels"
    );
}

#[test]
fn run_aidv_chat_refuse_texte_vide_et_signale_depot_non_git_sans_reseau() {
    let data_dir = TempDir::new().unwrap();
    let not_a_repo = TempDir::new().unwrap();
    let config = test_config(data_dir.path(), not_a_repo.path(), "");
    let paths = RuntimePaths::from_config(&config);

    // Message vide : refusé avant toute résolution de modèle.
    let error = run_aidv_chat(&config, &paths, data_dir.path(), "   ")
        .expect_err("message vide");
    assert!(error.contains("message vide"), "erreur: {error}");

    // Dépôt non git : échec lisible avant l'appel modèle (aucun réseau).
    let error = run_aidv_chat(&config, &paths, data_dir.path(), "Ajoute un export CSV")
        .expect_err("dépôt non git");
    assert!(error.contains("dépôt git"), "erreur: {error}");
    assert!(
        !data_dir.path().join("aidv").join("current.json").exists(),
        "aucun pointeur posé sans mission complète"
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
fn execute_aidv_chat_message_vide_renvoie_le_code_usage() {
    let outcome = execute_aidv_chat("   ");
    assert_eq!(outcome.exit_code, 2);
    assert!(outcome.stdout.is_empty(), "stdout: {}", outcome.stdout);
    assert!(outcome.stderr.contains("message vide"), "{}", outcome.stderr);

    // Sans texte du tout : erreur d'usage clap via le binaire simulé.
    let code = picochili::run_with_args(["picochili", "aidv", "chat"]);
    assert_eq!(code, 2);
    let code = picochili::run_with_args(["picochili", "aidv", "chat", "   "]);
    assert_eq!(code, 2);
}