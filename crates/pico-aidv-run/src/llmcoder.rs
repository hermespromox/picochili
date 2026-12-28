//! Coder LLM minimal — **protocole « fichiers »** : le modèle reçoit le
//! contexte du ticket (objectif du contrat, titre du ticket, fichiers du
//! worktree, feedback de la tentative précédente) et rend un JSON
//! `{"files":[{"path":"relatif","content":"…"}]}` ; la façade écrit ces
//! fichiers dans le worktree (chemins relatifs sûrs uniquement), puis la boucle
//! `coder` (commit + contrôles) prend le relais.
//!
//! Ce n'est pas un agent à outils : v1 volontairement déterministe et auditable.

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::auto::ModelClient;
use crate::coder::{CoderContext, CoderReport, TicketCoder};
use crate::draft::DraftError;

/// Profondeur maximale de parcours du worktree.
const MAX_DEPTH: usize = 6;

/// Répertoires ignorés lors du parcours du worktree.
const IGNORED_DIRS: [&str; 3] = [".git", "target", "node_modules"];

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

/// Parcours récursif borné : ignore les symlinks et les répertoires techniques,
/// ne panique jamais sur une erreur I/O (l'entrée est simplement ignorée).
fn collect_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth == 0 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            if IGNORED_DIRS.contains(&name) {
                continue;
            }
            if depth > 1 {
                collect_files(root, &path, depth - 1, out);
            }
        } else if file_type.is_file() {
            if let Ok(relative) = path.strip_prefix(root) {
                let parts: Vec<&str> = relative
                    .components()
                    .filter_map(|component| component.as_os_str().to_str())
                    .collect();
                if !parts.is_empty() {
                    out.push(parts.join("/"));
                }
            }
        }
    }
}

/// Liste récursivement les fichiers du worktree (hors `.git`, `target`,
/// `node_modules`), chemins relatifs avec `/`, triés, bornée à `max_entries`
/// (profondeur raisonnable, symlinks non suivis).
pub fn list_worktree_files(worktree: &std::path::Path, max_entries: usize) -> Vec<String> {
    if max_entries == 0 {
        return Vec::new();
    }
    let mut files: Vec<String> = Vec::new();
    collect_files(worktree, worktree, MAX_DEPTH, &mut files);
    files.sort();
    files.truncate(max_entries);
    files
}

const CODER_SCHEMA: &str =
    r#"{"files":[{"path":"relatif","content":"contenu complet"}]}"#;

/// Prompt du Coder : contexte du ticket, feedback éventuel, fichiers existants
/// et schéma JSON strict.
pub fn coder_prompt(ctx: &CoderContext, files: &[String]) -> String {
    let goal_section = match &ctx.contract_goal {
        Some(goal) => format!("Objectif du contrat :\n{goal}\n\n"),
        None => String::new(),
    };
    let feedback_section = match &ctx.feedback {
        Some(feedback) => format!(
            "Retour d'échec de la tentative précédente :\n{feedback}\n\n"
        ),
        None => String::new(),
    };
    let mut file_list = String::new();
    if files.is_empty() {
        file_list.push_str("(aucun fichier)\n");
    } else {
        for file in files {
            file_list.push_str(&format!("- {file}\n"));
        }
    }

    format!(
        "Tu es l'agent Coder du protocole AIDV. Ta tâche : écrire dans le worktree les fichiers \
         nécessaires pour satisfaire le ticket.\n\
         \n\
         Mission : {mission_id}\n\
         Ticket : {ticket_id} — {title}\n\
         Tentative : {attempt}\n\
         \n\
         {goal_section}\
         {feedback_section}\
         Fichiers existants dans le worktree :\n\
         {file_list}\
         \n\
         Règles :\n\
         - écris des fichiers complets, jamais des patchs ;\n\
         - chemins relatifs uniquement, avec des « / », sans « .. », sans chemin absolu, \
         sans lettre de lecteur ni backslash ;\n\
         - n'écris que des fichiers utiles au ticket, rien hors du worktree ;\n\
         \n\
         Réponds UNIQUEMENT par un objet JSON strict, sans texte autour ni bloc de code, \
         au format exact :\n\
         {schema}\n",
        mission_id = ctx.mission_id,
        ticket_id = ctx.ticket_id,
        title = ctx.ticket.title,
        attempt = ctx.attempt,
        goal_section = goal_section,
        feedback_section = feedback_section,
        file_list = file_list,
        schema = CODER_SCHEMA,
    )
}

/// Extrait le contenu d'un bloc fencé ``` … ``` (la première fence ouvre, la
/// dernière ferme ; l'étiquette éventuelle `json` est ignorée).
fn fenced_block(text: &str) -> Option<String> {
    let first = text.find("```")?;
    let after = &text[first + 3..];
    let body_start = match after.find('\n') {
        Some(nl) => &after[nl + 1..],
        None => return None,
    };
    let end = body_start.rfind("```")?;
    let block = body_start[..end].trim();
    if block.is_empty() {
        None
    } else {
        Some(block.to_string())
    }
}

/// Nettoie une réponse modèle et retourne la première valeur JSON exploitable.
/// Ordre : bloc fencé ``` éventuel, texte brut, puis sous-chaîne du premier
/// `{` au dernier `}`. Vide/blanc → `EmptyResponse` ; aucun JSON valide →
/// `InvalidJson`.
fn extract_json(response: &str) -> Result<Value, DraftError> {
    if response.trim().is_empty() {
        return Err(DraftError::EmptyResponse);
    }
    let trimmed = response.trim();
    let mut candidates: Vec<String> = Vec::new();
    if let Some(block) = fenced_block(trimmed) {
        candidates.push(block);
    }
    candidates.push(trimmed.to_string());
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            candidates.push(trimmed[start..=end].to_string());
        }
    }

    let mut last_error = String::new();
    for candidate in &candidates {
        match serde_json::from_str::<Value>(candidate.trim()) {
            Ok(value) => return Ok(value),
            Err(error) => last_error = error.to_string(),
        }
    }
    Err(DraftError::InvalidJson(last_error))
}

/// Valide et normalise (trim) un chemin relatif sûr : non vide, sans backslash,
/// sans racine `/`, sans lettre de lecteur, sans composant `..`.
fn validate_path(raw: &str) -> Result<String, DraftError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DraftError::Schema("chemin de fichier vide".to_string()));
    }
    if trimmed.contains('\\') {
        return Err(DraftError::Schema(format!(
            "chemin avec backslash refusé: {trimmed}"
        )));
    }
    if trimmed.starts_with('/') {
        return Err(DraftError::Schema(format!(
            "chemin absolu refusé: {trimmed}"
        )));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return Err(DraftError::Schema(format!(
            "chemin avec lettre de lecteur refusé: {trimmed}"
        )));
    }
    for component in trimmed.split('/') {
        if component == ".." {
            return Err(DraftError::Schema(format!(
                "chemin avec « .. » refusé: {trimmed}"
            )));
        }
    }
    Ok(trimmed.to_string())
}

/// Parse la réponse du Coder (tolérant aux blocs ```json ```, même logique que
/// `draft` : vide → `EmptyResponse`, pas de JSON → `InvalidJson`, forme →
/// `Schema`). Chaque `path` doit être relatif, non vide, sans composant `..`
/// ni racine/lettre de lecteur ; `content` string. Retourne les éditions dans
/// l'ordre (dédoublonnées : la dernière pour un même `path` gagne).
pub fn parse_file_edits(response: &str) -> Result<Vec<(String, String)>, DraftError> {
    let root = extract_json(response)?;
    let object = root
        .as_object()
        .ok_or_else(|| DraftError::Schema("un objet JSON racine est attendu".to_string()))?;
    let items = match object.get("files") {
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(DraftError::Schema(
                "« files » doit être un tableau".to_string(),
            ))
        }
        None => return Err(DraftError::Schema("champ « files » manquant".to_string())),
    };
    if items.is_empty() {
        return Err(DraftError::Schema(
            "« files » doit contenir au moins un fichier".to_string(),
        ));
    }

    let mut edits: Vec<(String, String)> = Vec::with_capacity(items.len());
    for item in items {
        if !item.is_object() {
            return Err(DraftError::Schema(
                "« files » doit être un tableau d'objets".to_string(),
            ));
        }
        let path = match item.get("path") {
            Some(Value::String(raw)) => validate_path(raw)?,
            Some(_) => {
                return Err(DraftError::Schema(
                    "champ « path » doit être une chaîne".to_string(),
                ))
            }
            None => {
                return Err(DraftError::Schema(
                    "champ « path » manquant".to_string(),
                ))
            }
        };
        let content = match item.get("content") {
            Some(Value::String(raw)) => raw.clone(),
            Some(_) => {
                return Err(DraftError::Schema(
                    "champ « content » doit être une chaîne".to_string(),
                ))
            }
            None => {
                return Err(DraftError::Schema(
                    "champ « content » manquant".to_string(),
                ))
            }
        };
        if let Some(existing) = edits.iter_mut().find(|(known, _)| *known == path) {
            existing.1 = content;
        } else {
            edits.push((path, content));
        }
    }
    Ok(edits)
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
        let files = list_worktree_files(&ctx.worktree, 200);
        let prompt = coder_prompt(ctx, &files);
        let response = self
            .model
            .complete(&prompt)
            .map_err(|error| format!("modèle: {error}"))?;
        let edits = parse_file_edits(&response).map_err(|error| format!("coder: {error}"))?;

        if edits.len() > self.max_files {
            return Err(format!(
                "trop de fichiers: {} > max_files {}",
                edits.len(),
                self.max_files
            ));
        }
        for (path, content) in &edits {
            if content.len() > self.max_file_bytes {
                return Err(format!(
                    "fichier « {path} » trop grand: {} octets > max_file_bytes {}",
                    content.len(),
                    self.max_file_bytes
                ));
            }
        }

        for (path, content) in &edits {
            let relative = Path::new(path);
            let safe = relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)));
            if !safe {
                return Err(format!("chemin refusé hors worktree: {path}"));
            }
            let target: PathBuf = ctx.worktree.join(relative);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("création des répertoires de {path}: {error}"))?;
            }
            std::fs::write(&target, content)
                .map_err(|error| format!("écriture de {path}: {error}"))?;
        }

        Ok(CoderReport {
            summary: format!("{} fichier(s) écrit(s)", edits.len()),
        })
    }
}