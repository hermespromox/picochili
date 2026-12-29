//! CLI adaptation of the natural AIDV conversation (`picochili aidv chat`).
//!
//! One free-form text message = one conversation turn (`aidv_chat::handle_text`)
//! with the current configuration: store `<data_dir>/aidv`, repository
//! `config.workspace`, worktrees `config.aidv.worktree_root` (relative resolved
//! under `data_dir`, otherwise `<data_dir>/aidv/worktrees`), gates
//! `config.aidv.require_gates`. The per-phase model is the production one
//! (`TurnRunnerPhaseModel`) with a 300 s timeout per phase.
//!
//! The command is explicit: it works even if the AIDV mode of the Telegram
//! conversation is inactive. The current mission state lives in
//! `<store_root>/current.json` under the key `owner|cli` (owner = `USER`,
//! fallback `cli`), which allows chaining successive CLI calls.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use pico_aidv_run::MissionService;

use crate::aidv_chat::{handle_text, ChatOptions, PhaseModel};
use crate::aidv_flow::{build_service, AIDV_MAX_ATTEMPTS};
use crate::aidv_phase_model::TurnRunnerPhaseModel;
use crate::config::Config;
use crate::paths::RuntimePaths;

/// Per-phase timeout of the production model (seconds).
pub const CHAT_TIMEOUT_SECS: u64 = 300;

/// Name of the CLI conversation (key `owner|cli` in `current.json`).
pub const CLI_CHAT: &str = "cli";

/// Thin and testable wrapper around `aidv_chat::handle_text`: one
/// conversation turn with the model and options provided by the caller.
pub fn chat_once(
    service: &MissionService,
    model: &dyn PhaseModel,
    opts: &ChatOptions,
    text: &str,
) -> Result<String, String> {
    handle_text(service, model, opts, text)
}

/// Worktree root: `config.aidv.worktree_root` if set
/// (relative → resolved under `data_dir`), otherwise `<store_root>/worktrees`.
pub fn resolve_worktree_root(config: &Config, data_dir: &Path) -> PathBuf {
    match config.aidv.worktree_root.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            if path.is_absolute() {
                path
            } else {
                data_dir.join(path)
            }
        }
        _ => data_dir.join("aidv").join("worktrees"),
    }
}

/// Short repository label: last path component, fallback `repo`.
fn repo_label_for(repo_root: &Path) -> String {
    repo_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("repo")
        .to_string()
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Performs one natural AIDV conversation turn (`picochili aidv chat`)
/// with the configuration and paths provided by the caller.
///
/// An empty message is refused before any model call; the current mission
/// is persisted in `<data_dir>/aidv/current.json`.
pub fn run_aidv_chat(
    config: &Config,
    paths: &RuntimePaths,
    data_dir: &Path,
    text: &str,
) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty message (usage: picochili aidv chat <text>)".to_string());
    }

    let store_root = data_dir.join("aidv");
    let repo_root = config.workspace.clone();
    let worktree_root = resolve_worktree_root(config, data_dir);
    let repo_label = repo_label_for(&repo_root);
    let owner = std::env::var("USER").unwrap_or_else(|_| "cli".to_string());
    let chat = CLI_CHAT.to_string();
    let repo_string = repo_root.to_string_lossy().to_string();

    let service = build_service(&store_root, &repo_root, &worktree_root)?;
    let model = TurnRunnerPhaseModel::new(
        config.clone(),
        paths.clone(),
        data_dir,
        owner.clone(),
        chat.clone(),
        repo_string,
    )
    .with_timeout(CHAT_TIMEOUT_SECS);
    let opts = ChatOptions {
        store_root,
        repo_root,
        worktree_root,
        repo_label,
        owner,
        chat,
        mission_prefix: "M".to_string(),
        max_attempts: AIDV_MAX_ATTEMPTS,
        require_gates: config.aidv.require_gates,
        now_epoch_secs: now_epoch_secs(),
    };
    chat_once(&service, &model, &opts, text)
}
