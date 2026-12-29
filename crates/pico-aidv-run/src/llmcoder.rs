//! Minimal LLM Coder — **"files" protocol**: the model receives the
//! ticket context (contract goal, ticket title, worktree files, feedback from
//! the previous attempt) and returns a JSON
//! `{"files":[{"path":"relative","content":"..."}]}`; the facade writes these
//! files into the worktree (safe relative paths only), then the `coder` loop
//! (commit + checks) takes over.
//!
//! This is not a tool-using agent: v1 deliberately deterministic and auditable.

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::auto::ModelClient;
use crate::coder::{CoderContext, CoderReport, TicketCoder};
use crate::draft::DraftError;

/// Maximum traversal depth of the worktree.
const MAX_DEPTH: usize = 6;

/// Directories ignored when traversing the worktree.
const IGNORED_DIRS: [&str; 3] = [".git", "target", "node_modules"];

/// `TicketCoder` implementation backed by a `ModelClient`.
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

/// Bounded recursive traversal: ignores symlinks and technical directories,
/// never panics on an I/O error (the entry is simply ignored).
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

/// Recursively lists the worktree files (excluding `.git`, `target`,
/// `node_modules`), relative paths with `/`, sorted, bounded to `max_entries`
/// (reasonable depth, symlinks not followed).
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
    r#"{"files":[{"path":"relative","content":"full content"}]}"#;

/// Coder prompt: ticket context, eventual feedback, existing files
/// and strict JSON schema.
pub fn coder_prompt(ctx: &CoderContext, files: &[String]) -> String {
    let goal_section = match &ctx.contract_goal {
        Some(goal) => format!("Contract goal:\n{goal}\n\n"),
        None => String::new(),
    };
    let feedback_section = match &ctx.feedback {
        Some(feedback) => format!(
            "Failure feedback from the previous attempt:\n{feedback}\n\n"
        ),
        None => String::new(),
    };
    let mut file_list = String::new();
    if files.is_empty() {
        file_list.push_str("(no file)\n");
    } else {
        for file in files {
            file_list.push_str(&format!("- {file}\n"));
        }
    }

    format!(
        "You are the Coder agent of the AIDV protocol. Your task: write in the worktree the files \
         necessary to satisfy the ticket.\n\
         \n\
         Mission: {mission_id}\n\
         Ticket: {ticket_id} — {title}\n\
         Attempt: {attempt}\n\
         \n\
         {goal_section}\
         {feedback_section}\
         Existing files in the worktree:\n\
         {file_list}\n\
         \n\
         Rules:\n\
         - write complete files, never patches;\n\
         - relative paths only, with \"/\", no \"..\", no absolute path, \
         no drive letter or backslash;\n\
         - write only files useful to the ticket, nothing outside the worktree;\n\
         \n\
         Respond ONLY with a strict JSON object, no surrounding text or code block, \
         in the exact format:\n\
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

/// Extracts the content of a fenced ``` ... ``` block (the first fence opens,
/// the last closes; an eventual `json` label is ignored).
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

/// Cleans a model response and returns the first usable JSON value.
/// Order: eventual fenced ``` block, raw text, then substring from the first
/// `{` to the last `}`. Empty/blank → `EmptyResponse`; no valid JSON →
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

/// Validates and normalizes (trim) a safe relative path: non-empty, no
/// backslash, no `/` root, no drive letter, no `..` component.
fn validate_path(raw: &str) -> Result<String, DraftError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DraftError::Schema("empty file path".to_string()));
    }
    if trimmed.contains('\\') {
        return Err(DraftError::Schema(format!(
            "path with backslash refused: {trimmed}"
        )));
    }
    if trimmed.starts_with('/') {
        return Err(DraftError::Schema(format!(
            "absolute path refused: {trimmed}"
        )));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return Err(DraftError::Schema(format!(
            "path with drive letter refused: {trimmed}"
        )));
    }
    for component in trimmed.split('/') {
        if component == ".." {
            return Err(DraftError::Schema(format!(
                "path with \"..\" refused: {trimmed}"
            )));
        }
    }
    Ok(trimmed.to_string())
}

/// Parses the Coder response (tolerant to ```json ``` blocks, same logic as
/// `draft`: empty → `EmptyResponse`, no JSON → `InvalidJson`, shape →
/// `Schema`). Each `path` must be relative, non-empty, without `..` component
/// or root/drive letter; `content` string. Returns the edits in
/// order (deduplicated: the last one for a same `path` wins).
pub fn parse_file_edits(response: &str) -> Result<Vec<(String, String)>, DraftError> {
    let root = extract_json(response)?;
    let object = root
        .as_object()
        .ok_or_else(|| DraftError::Schema("a JSON root object is expected".to_string()))?;
    let items = match object.get("files") {
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(DraftError::Schema(
                "\"files\" must be an array".to_string(),
            ))
        }
        None => return Err(DraftError::Schema("missing field \"files\"".to_string())),
    };
    if items.is_empty() {
        return Err(DraftError::Schema(
            "\"files\" must contain at least one file".to_string(),
        ));
    }

    let mut edits: Vec<(String, String)> = Vec::with_capacity(items.len());
    for item in items {
        if !item.is_object() {
            return Err(DraftError::Schema(
                "\"files\" must be an array of objects".to_string(),
            ));
        }
        let path = match item.get("path") {
            Some(Value::String(raw)) => validate_path(raw)?,
            Some(_) => {
                return Err(DraftError::Schema(
                    "field \"path\" must be a string".to_string(),
                ))
            }
            None => {
                return Err(DraftError::Schema(
                    "missing field \"path\"".to_string(),
                ))
            }
        };
        let content = match item.get("content") {
            Some(Value::String(raw)) => raw.clone(),
            Some(_) => {
                return Err(DraftError::Schema(
                    "field \"content\" must be a string".to_string(),
                ))
            }
            None => {
                return Err(DraftError::Schema(
                    "missing field \"content\"".to_string(),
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
    /// 1. `files = list_worktree_files(&ctx.worktree, 200)`;
    /// 2. `coder_prompt(ctx, &files)` → `self.model.complete` → `parse_file_edits`;
    /// 3. bounds: ≤ `max_files` edits, each content ≤ `max_file_bytes`
    ///    (otherwise explicit `Err`);
    /// 4. writes each file under `ctx.worktree.join(path)` creating the
    ///    parent directories (I/O failure → `Err`);
    /// 5. `Ok(CoderReport { summary: format!("{} file(s) written", n) })`.
    fn implement(&self, ctx: &CoderContext) -> Result<CoderReport, String> {
        let files = list_worktree_files(&ctx.worktree, 200);
        let prompt = coder_prompt(ctx, &files);
        let response = self
            .model
            .complete(&prompt)
            .map_err(|error| format!("model: {error}"))?;
        let edits = parse_file_edits(&response).map_err(|error| format!("coder: {error}"))?;

        if edits.len() > self.max_files {
            return Err(format!(
                "too many files: {} > max_files {}",
                edits.len(),
                self.max_files
            ));
        }
        for (path, content) in &edits {
            if content.len() > self.max_file_bytes {
                return Err(format!(
                    "file \"{path}\" too large: {} bytes > max_file_bytes {}",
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
                return Err(format!("path refused outside worktree: {path}"));
            }
            let target: PathBuf = ctx.worktree.join(relative);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("creating directories for {path}: {error}"))?;
            }
            std::fs::write(&target, content)
                .map_err(|error| format!("writing {path}: {error}"))?;
        }

        Ok(CoderReport {
            summary: format!("{} file(s) written", edits.len()),
        })
    }
}
