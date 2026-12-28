//! Coder LLM minimal — **protocole « fichiers »** : le modèle reçoit le
//! contexte du ticket (objectif du contrat, titre du ticket, fichiers du
//! worktree, feedback de la tentative précédente) et rend un JSON
//! `{"files":[{"path":"relatif","content":"…"}]}` ; la façade écrit ces
//! fichiers dans le worktree (chemins relatifs sûrs uniquement), puis la boucle
//! `coder` (commit + contrôles) prend le relais.
//!
//! Ce n'est pas un agent à outils : v1 volontairement déterministe et auditable.

use crate::auto::ModelClient;
use crate::coder::{CoderContext, CoderReport, TicketCoder};
use crate::draft::DraftError;

/// Implémentation `TicketCoder` s'appuyant sur un `ModelClient`.
pub struct LlmCoder<'a> {
    pub model: &'a dyn ModelClient,
    pub max_files: usize,
    pub max_file_bytes: usize,
}

impl<'a> LlmCoder<'a> {
    pub fn new(model: &'a dyn ModelClient) -> Self {
        Self {
            model,
            max_files: 24,
            max_file_bytes: 256 * 1024,
        }
    }
}

/// Liste récursivement les fichiers du worktree (hors `.git`), chemins relatifs
/// triés, bornée à `max_entries` (profondeur raisonnable).
pub fn list_worktree_files(worktree: &std::path::Path, max_entries: usize) -> Vec<String> {
    todo!("implémenté par le sous-agent llmcoder")
}

/// Prompt du Coder : titre/objectif, SHA ou base éventuel, feedback de la
/// tentative précédente, liste de fichiers existants, et schéma JSON strict
/// `{"files":[{"path":"…","content":"…"}]}` (fichiers complets, chemins
/// relatifs, pas de `..`, pas absolu).
pub fn coder_prompt(ctx: &CoderContext, files: &[String]) -> String {
    todo!("implémenté par le sous-agent llmcoder")
}

/// Parse la réponse du Coder (tolérant aux blocs ```json ```, même logique
/// que `draft` : vide → `EmptyResponse`, pas de JSON → `InvalidJson`, forme →
/// `Schema`). Chaque `path` doit être relatif, non vide, sans composant `..`
/// ni racine/lettre de lecteur ; `content` string. Retourne les éditions dans
/// l'ordre (dédoublonnées : la dernière pour un même `path` gagne).
pub fn parse_file_edits(response: &str) -> Result<Vec<(String, String)>, DraftError> {
    todo!("implémenté par le sous-agent llmcoder")
}

impl<'a> TicketCoder for LlmCoder<'a> {
    /// 1. `files = list_worktree_files(&ctx.worktree, 200)` ;
    /// 2. `coder_prompt(ctx, &files)` → `self.model.complete` → `parse_file_edits` ;
    /// 3. bornes : ≤ `max_files` éditions, chaque contenu ≤ `max_file_bytes`
    ///    (sinon `Err` explicite) ;
    /// 4. écrit chaque fichier sous `ctx.worktree.join(path)` en créant les
    ///    répertoires parents (échec I/O → `Err`) ;
    /// 5. `Ok(CoderReport { summary: format!("{} fichier(s) écrit(s)", n) })`.
    fn implement(&self, ctx: &CoderContext) -> Result<CoderReport, String> {
        todo!("implémenté par le sous-agent llmcoder")
    }
}