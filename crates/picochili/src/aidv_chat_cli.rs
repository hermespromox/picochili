//! Adaptation CLI de la conversation AIDV naturelle (`picochili aidv chat`).
//!
//! Un message texte libre = un tour de conversation (`aidv_chat::handle_text`)
//! avec la configuration courante : store `<data_dir>/aidv`, dépôt
//! `config.workspace`, worktrees `config.aidv.worktree_root` (relatif résolu
//! sous `data_dir`, sinon `<data_dir>/aidv/worktrees`), gates
//! `config.aidv.require_gates`. Le modèle par phase est celui de production
//! (`TurnRunnerPhaseModel`) avec un timeout de 300 s par phase.
//!
//! La commande est explicite : elle fonctionne même si le mode AIDV de la
//! conversation Telegram est inactif. L'état de la mission courante vit dans
//! `<store_root>/current.json` sous la clé `owner|cli` (propriétaire = `USER`,
//! repli `cli`), ce qui permet d'enchaîner les appels CLI successifs.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use pico_aidv_run::MissionService;

use crate::aidv_chat::{handle_text, ChatOptions, PhaseModel};
use crate::aidv_flow::{build_service, AIDV_MAX_ATTEMPTS};
use crate::aidv_phase_model::TurnRunnerPhaseModel;
use crate::config::Config;
use crate::paths::RuntimePaths;

/// Timeout par phase du modèle de production (secondes).
pub const CHAT_TIMEOUT_SECS: u64 = 300;

/// Nom de la conversation CLI (clé `owner|cli` dans `current.json`).
pub const CLI_CHAT: &str = "cli";

/// Wrapper mince et testable autour de `aidv_chat::handle_text` : un tour de
/// conversation avec le modèle et les options fournis par l'appelant.
pub fn chat_once(
    service: &MissionService,
    model: &dyn PhaseModel,
    opts: &ChatOptions,
    text: &str,
) -> Result<String, String> {
    handle_text(service, model, opts, text)
}

/// Racine des worktrees : `config.aidv.worktree_root` s'il est renseigné
/// (relatif → résolu sous `data_dir`), sinon `<store_root>/worktrees`.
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

/// Étiquette courte du dépôt : dernier composant du chemin, repli `repo`.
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

/// Effectue un tour de conversation AIDV naturelle (`picochili aidv chat`)
/// avec la configuration et les chemins fournis par l'appelant.
///
/// Le message vide est refusé avant tout appel modèle ; la mission courante
/// est persistée dans `<data_dir>/aidv/current.json`.
pub fn run_aidv_chat(
    config: &Config,
    paths: &RuntimePaths,
    data_dir: &Path,
    text: &str,
) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("message vide (usage: picochili aidv chat <texte>)".to_string());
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