//! Conversation AIDV **naturelle** : après `/AIDV`, chaque message texte de
//! l'utilisateur fait avancer la mission courante sans commandes techniques.
//!
//! Machine à états (dérivée du journal + des brouillons `.draft.json`) :
//! - pas de mission active → le texte ouvre une mission (Ask, modèle `ask`) et
//!   les questions sont posées **une par une** ;
//! - chaque message répond à la question en attente (`record_answer`) ; quand
//!   toutes sont répondues, le contrat est rédigé (`draft_start`) et présenté ;
//! - sur un brouillon (contrat ou plan) : intention `Confirm` → `confirm_start`
//!   (G1 puis G2), `Reject`/`Other` → `reject_start` (raison = texte) puis
//!   nouveau brouillon ;
//! - après G2 (état `Do`) : `run_start` (LlmCoder + Do parallèle) puis avis de
//!   vérification (modèle `verify`, consultatif) et rapport ; la mission est
//!   terminée (`Verified`) → pointeur de mission active effacé.

use std::path::{Path, PathBuf};

use pico_aidv_run::MissionService;

use crate::aidv_mode::AidvPhase;

/// Modèle par phase : production = turn runner par phase ; tests = réponses
/// canées. Permet d'utiliser un modèle différent pour A, I, D, V.
pub trait PhaseModel {
    fn complete(&self, phase: AidvPhase, prompt: &str) -> Result<String, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatIntent {
    Confirm,
    Reject,
    Other,
}

/// Intention sur texte libre : `oui`, `ok`, `d'accord`, `confirme`, `vas-y`,
/// `go`, `yes`, `parfait` (texte normalisé, ponctuation/accents ignorés en
/// début de message) → `Confirm` ; `non`, `no`, `rejette`, `annule`, `stop`,
/// `attends` → `Reject` ; sinon `Other` (considéré comme une révision).
pub fn detect_intent(text: &str) -> ChatIntent {
    todo!("implémenté par le sous-agent chat")
}

/// Options d'une conversation AIDV (fournies par l'appelant : daemon/CLI).
#[derive(Debug, Clone)]
pub struct ChatOptions {
    /// Racine du store de missions (ex. `<data_dir>/aidv`).
    pub store_root: PathBuf,
    /// Dépôt git de travail.
    pub repo_root: PathBuf,
    /// Racine des worktrees de tickets.
    pub worktree_root: PathBuf,
    /// Libellé du dépôt (affichage).
    pub repo_label: String,
    pub owner: String,
    /// Clé de conversation (chat id Telegram ou session).
    pub chat: String,
    /// Préfixe des ids de mission générés (ex. `M`).
    pub mission_prefix: String,
    pub max_attempts: u32,
    /// `false` → enchaîne les gates sans demander de confirmation.
    pub require_gates: bool,
    /// Horodatage (secondes epoch) fourni par l'appelant (pas d'horloge dans les tests).
    pub now_epoch_secs: u64,
}

/// Mission active pour `(owner, chat)` : `None` si aucune / mission terminée.
/// Stockée dans `<store_root>/current.json` (clé `owner|chat` → mission_id).
pub fn current_mission(store_root: &Path, owner: &str, chat: &str) -> Option<String> {
    todo!("implémenté par le sous-agent chat")
}

pub fn set_current_mission(
    store_root: &Path,
    owner: &str,
    chat: &str,
    mission_id: &str,
) -> Result<(), String> {
    todo!("implémenté par le sous-agent chat")
}

pub fn clear_current_mission(store_root: &Path, owner: &str, chat: &str) -> Result<(), String> {
    todo!("implémenté par le sous-agent chat")
}

/// Traite un message texte libre et renvoie la réponse à afficher.
/// Voir le comportement détaillé dans le doc du module et `docs/aidv-mode-design.md`.
pub fn handle_text(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    text: &str,
) -> Result<String, String> {
    todo!("implémenté par le sous-agent chat")
}