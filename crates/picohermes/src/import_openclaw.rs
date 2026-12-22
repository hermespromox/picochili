//! `import-openclaw`: tolerant, bounded import of an exported OpenClaw/Claw
//! data directory into PicoHermes sessions and the memory store.
//!
//! Dry-run by default. `--apply` snapshots the pre-import state into a
//! rollback manifest under `<data_dir>/import-openclaw/`; `--rollback`
//! restores that snapshot and is safe to repeat.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use pico_store::fsutil::ensure_dir_700;
use pico_store::{MemoryFile, RecordKind, Store, StoreError, TerminalState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Config;
use crate::paths::{store_config, RuntimePaths};

/// Hard bounds on the source tree walk.
pub const MAX_SCAN_FILES: u64 = 5_000;
pub const MAX_SCAN_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum size of a memory source file that will be imported.
pub const MAX_MEMORY_FILE_BYTES: u64 = 64 * 1024;
/// Maximum size of a single JSONL conversation source file.
pub const MAX_JSONL_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Bound on the destination memory document (matches the importer bound).
const DEST_MEMORY_MAX_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageKind {
    User,
    Assistant,
    System,
    ToolResult,
}

impl MessageKind {
    fn record_kind(&self) -> RecordKind {
        match self {
            MessageKind::User => RecordKind::User,
            MessageKind::Assistant => RecordKind::Assistant,
            MessageKind::System => RecordKind::System,
            MessageKind::ToolResult => RecordKind::ToolResult,
        }
    }

    fn role(&self) -> &'static str {
        match self {
            MessageKind::User => "user",
            MessageKind::Assistant => "assistant",
            MessageKind::System => "system",
            MessageKind::ToolResult => "tool",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedMessage {
    pub kind: MessageKind,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSession {
    pub id: String,
    pub source: PathBuf,
    pub messages: Vec<ImportedMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedMemory {
    pub source: PathBuf,
    pub entries: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    pub files_scanned: u64,
    pub bytes_scanned: u64,
    pub limit_reached: bool,
    pub skipped_unknown: u64,
    pub skipped_binary: u64,
    pub skipped_oversized: u64,
    pub symlinks_refused: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ImportPlan {
    pub sessions: Vec<PlannedSession>,
    pub memories: Vec<PlannedMemory>,
    pub report: ScanReport,
}

impl ImportPlan {
    pub fn message_count(&self) -> usize {
        self.sessions.iter().map(|s| s.messages.len()).sum()
    }

    pub fn memory_entry_count(&self) -> usize {
        self.memories.iter().map(|m| m.entries.len()).sum()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestSession {
    id: String,
    messages: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    created_unix: u64,
    from: String,
    sessions: Vec<ManifestSession>,
    memory_entries: usize,
    backup_sessions_existed: bool,
    backup_memories_existed: bool,
}

struct WalkFile {
    relative: PathBuf,
    path: PathBuf,
    size: u64,
}

fn walk(
    root: &Path,
    dir: &Path,
    state: &mut ScanReport,
    out: &mut Vec<WalkFile>,
) -> Result<(), StoreError> {
    if state.limit_reached {
        return Ok(());
    }
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(_) => {
            state.skipped_unknown += 1;
            return Ok(());
        }
    };
    let mut entries: Vec<_> = read.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if state.limit_reached {
            break;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => {
                state.skipped_unknown += 1;
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            state.symlinks_refused += 1;
            continue;
        }
        if meta.is_dir() {
            walk(root, &path, state, out)?;
        } else if meta.is_file() {
            if state.files_scanned >= MAX_SCAN_FILES {
                state.limit_reached = true;
                break;
            }
            let size = meta.len();
            if state.bytes_scanned.saturating_add(size) > MAX_SCAN_BYTES {
                state.limit_reached = true;
                break;
            }
            state.files_scanned += 1;
            state.bytes_scanned += size;
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            out.push(WalkFile {
                relative,
                path,
                size,
            });
        } else {
            state.skipped_unknown += 1;
        }
    }
    Ok(())
}

/// Sanitize a conversation file stem into a safe session id.
pub fn sanitize_session_id(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            if ch == '.' && out.ends_with('.') {
                continue;
            }
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    let mut out: String = out.trim_matches(|c| c == '.' || c == '_').to_string();
    out.truncate(128);
    while out.ends_with('.') || out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        out = "session".to_string();
    }
    out
}

fn extract_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let mut texts = Vec::new();
            for part in parts {
                match part {
                    Value::String(text) => texts.push(text.clone()),
                    Value::Object(obj) => {
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            texts.push(text.to_string());
                        } else if let Some(text) = obj.get("content").and_then(Value::as_str) {
                            texts.push(text.to_string());
                        }
                    }
                    _ => {}
                }
            }
            if texts.is_empty() {
                None
            } else {
                Some(texts.join("\n"))
            }
        }
        Value::Object(obj) => obj.get("text").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

fn parse_jsonl(text: &str, report: &mut ScanReport) -> Vec<ImportedMessage> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => {
                report.skipped_unknown += 1;
                continue;
            }
        };
        let Some(obj) = value.as_object() else {
            report.skipped_unknown += 1;
            continue;
        };
        let message = obj
            .get("message")
            .filter(|value| value.is_object())
            .unwrap_or(&value);
        let Some(role) = message.get("role").and_then(Value::as_str) else {
            report.skipped_unknown += 1;
            continue;
        };
        let kind = match role.to_ascii_lowercase().as_str() {
            "user" | "human" => MessageKind::User,
            "assistant" | "ai" | "bot" => MessageKind::Assistant,
            "system" => MessageKind::System,
            "tool" | "function" => MessageKind::ToolResult,
            _ => {
                report.skipped_unknown += 1;
                continue;
            }
        };
        let Some(content) = message.get("content").and_then(extract_text) else {
            report.skipped_unknown += 1;
            continue;
        };
        if content.trim().is_empty() {
            report.skipped_unknown += 1;
            continue;
        }
        out.push(ImportedMessage { kind, content });
    }
    out
}

fn is_memory_file(relative: &Path) -> bool {
    let name = relative
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase())
        .unwrap_or_default();
    let ext = relative
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if name == "memory.md" {
        return true;
    }
    let in_memories = relative
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(|n| n.eq_ignore_ascii_case("memories"))
        .unwrap_or(false);
    in_memories && (ext == "md" || ext == "json")
}

fn parse_memory_markdown(text: &str) -> Vec<String> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let entry = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .unwrap_or(trimmed)
            .trim();
        if !entry.is_empty() {
            entries.push(entry.to_string());
        }
    }
    entries
}

fn json_entry_strings(value: &Value, out: &mut Vec<String>) -> u64 {
    let mut unknown = 0u64;
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(text) => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed.to_string());
                        }
                    }
                    Value::Object(obj) => {
                        if let Some(text) = ["text", "content", "memory", "value"]
                            .iter()
                            .find_map(|key| obj.get(*key).and_then(Value::as_str))
                        {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                out.push(trimmed.to_string());
                            }
                        } else {
                            unknown += 1;
                        }
                    }
                    _ => unknown += 1,
                }
            }
        }
        Value::Object(obj) => {
            if let Some(Value::Array(items)) = ["memories", "entries", "items"]
                .iter()
                .find_map(|key| obj.get(*key).filter(|v| v.is_array()))
            {
                unknown += json_entry_strings(&Value::Array(items.clone()), out);
            } else if let Some(text) = ["text", "content", "memory"]
                .iter()
                .find_map(|key| obj.get(*key).and_then(Value::as_str))
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            } else {
                unknown += 1;
            }
        }
        _ => unknown += 1,
    }
    unknown
}

fn parse_memory_json(text: &str, report: &mut ScanReport) -> Vec<String> {
    let mut out = Vec::new();
    match serde_json::from_str::<Value>(text) {
        Ok(value) => {
            report.skipped_unknown += json_entry_strings(&value, &mut out);
        }
        Err(_) => report.skipped_unknown += 1,
    }
    out
}

fn bytes_to_utf8(bytes: &[u8], report: &mut ScanReport) -> Option<String> {
    if bytes.contains(&0) {
        report.skipped_binary += 1;
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_string()),
        Err(_) => {
            report.skipped_binary += 1;
            None
        }
    }
}

/// Build a read-only plan from a source directory. Never writes to disk.
pub fn plan(from: &Path) -> Result<ImportPlan, StoreError> {
    let meta = fs::symlink_metadata(from)
        .map_err(|e| StoreError::invalid(format!("cannot read source {}: {e}", from.display())))?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::invalid(format!(
            "refusing symlinked source directory: {}",
            from.display()
        )));
    }
    if !meta.is_dir() {
        return Err(StoreError::invalid(format!(
            "source is not a directory: {}",
            from.display()
        )));
    }

    let mut report = ScanReport::default();
    let mut files = Vec::new();
    walk(from, from, &mut report, &mut files)?;

    let mut plan = ImportPlan {
        sessions: Vec::new(),
        memories: Vec::new(),
        report,
    };
    let mut used_ids: Vec<String> = Vec::new();

    for file in files {
        let ext = file
            .relative
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        let is_jsonl = ext == "jsonl";
        let is_memory = is_memory_file(&file.relative);
        if !is_jsonl && !is_memory {
            plan.report.skipped_unknown += 1;
            continue;
        }
        if is_memory && file.size > MAX_MEMORY_FILE_BYTES {
            plan.report.skipped_oversized += 1;
            continue;
        }
        if is_jsonl && file.size > MAX_JSONL_FILE_BYTES {
            plan.report.skipped_oversized += 1;
            continue;
        }
        let bytes = match fs::read(&file.path) {
            Ok(bytes) => bytes,
            Err(_) => {
                plan.report.skipped_unknown += 1;
                continue;
            }
        };
        let Some(text) = bytes_to_utf8(&bytes, &mut plan.report) else {
            continue;
        };

        if is_jsonl {
            let messages = parse_jsonl(&text, &mut plan.report);
            if messages.is_empty() {
                continue;
            }
            let stem = file
                .relative
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("session");
            let base = sanitize_session_id(stem);
            let mut id = base.clone();
            let mut suffix = 2u32;
            while used_ids.contains(&id) {
                id = format!("{base}-{suffix}");
                suffix += 1;
            }
            used_ids.push(id.clone());
            plan.sessions.push(PlannedSession {
                id,
                source: file.relative,
                messages,
            });
        } else {
            let entries = if ext == "json" {
                parse_memory_json(&text, &mut plan.report)
            } else {
                parse_memory_markdown(&text)
            };
            if entries.is_empty() {
                continue;
            }
            plan.memories.push(PlannedMemory {
                source: file.relative,
                entries,
            });
        }
    }
    Ok(plan)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), StoreError> {
    if !src.exists() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    let mut entries: Vec<_> = fs::read_dir(src)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_tree(&path, &target)?;
        } else if meta.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn restore_dir(dest: &Path, backup: &Path, existed: bool) -> Result<(), StoreError> {
    if dest.exists() {
        fs::remove_dir_all(dest)?;
    }
    if existed {
        copy_tree(backup, dest)?;
    }
    Ok(())
}

fn write_manifest(path: &Path, manifest: &Manifest) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec_pretty(manifest)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &bytes)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn report_lines(plan: &ImportPlan, prefix: &str) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "{}: sessions={} messages={} memory_files={} memory_entries={}",
        prefix,
        plan.sessions.len(),
        plan.message_count(),
        plan.memories.len(),
        plan.memory_entry_count()
    ));
    lines.push(format!(
        "scanned: files={} bytes={} limit_reached={}",
        plan.report.files_scanned, plan.report.bytes_scanned, plan.report.limit_reached
    ));
    lines.push(format!(
        "skipped: unknown={} binary={} oversized={} symlinks={}",
        plan.report.skipped_unknown,
        plan.report.skipped_binary,
        plan.report.skipped_oversized,
        plan.report.symlinks_refused
    ));
    for session in &plan.sessions {
        lines.push(format!(
            "session: {} messages={} source={}",
            session.id,
            session.messages.len(),
            session.source.display()
        ));
    }
    for memory in &plan.memories {
        lines.push(format!(
            "memory: {} entries={}",
            memory.source.display(),
            memory.entries.len()
        ));
    }
    lines
}

fn apply_plan(
    cfg: &Config,
    paths: &RuntimePaths,
    plan: &ImportPlan,
    from: &Path,
    force: bool,
) -> Result<Vec<String>, StoreError> {
    let root = paths.data_dir.join("import-openclaw");
    let manifest_path = root.join("manifest.json");
    if manifest_path.exists() && !force {
        return Err(StoreError::invalid(format!(
            "an import-openclaw rollback manifest already exists at {}; run --rollback first or pass --force",
            manifest_path.display()
        )));
    }
    // With --force on top of an unapplied manifest, keep the ORIGINAL backup
    // and manifest: re-importing must not lose the pre-first-import state that
    // --rollback restores.
    let existing_manifest = manifest_path.exists();
    if root.exists() && force && !existing_manifest {
        fs::remove_dir_all(&root)?;
    }
    ensure_dir_700(&paths.data_dir)?;
    ensure_dir_700(&root)?;
    let backup = root.join("backup");
    if !existing_manifest {
        let sessions_existed = paths.sessions_dir.exists();
        let memories_existed = paths.memory_dir.exists();
        if sessions_existed {
            copy_tree(&paths.sessions_dir, &backup.join("sessions"))?;
        }
        if memories_existed {
            copy_tree(&paths.memory_dir, &backup.join("memories"))?;
        }
        let manifest = Manifest {
            version: 1,
            created_unix: crate::paths::now_unix(),
            from: from.display().to_string(),
            sessions: plan
                .sessions
                .iter()
                .map(|session| ManifestSession {
                    id: session.id.clone(),
                    messages: session.messages.len(),
                })
                .collect(),
            memory_entries: plan.memory_entry_count(),
            backup_sessions_existed: sessions_existed,
            backup_memories_existed: memories_existed,
        };
        write_manifest(&manifest_path, &manifest)?;
    }

    let mut lines = Vec::new();
    if !plan.sessions.is_empty() {
        let mut store = Store::open(&paths.sessions_dir, store_config(cfg))?;
        let mut total_messages = 0usize;
        for session in &plan.sessions {
            let mut turn = 1u64;
            let mut turn_has_message = false;
            let mut used_turns: Vec<u64> = Vec::new();
            for message in &session.messages {
                if message.kind == MessageKind::User && turn_has_message {
                    turn += 1;
                    turn_has_message = false;
                }
                store.append(
                    &session.id,
                    turn,
                    message.kind.record_kind(),
                    json!({"role": message.kind.role(), "content": message.content}),
                )?;
                if !used_turns.contains(&turn) {
                    used_turns.push(turn);
                }
                turn_has_message = true;
                total_messages += 1;
            }
            for used in used_turns {
                store.commit_turn(&session.id, used, TerminalState::Completed)?;
            }
        }
        lines.push(format!(
            "sessions_written: sessions={} messages={}",
            plan.sessions.len(),
            total_messages
        ));
    }

    let mut written_entries = 0usize;
    let mut duplicate_entries = 0usize;
    let mut overflowed_entries = 0usize;
    let mut memory_full = false;
    let mut memory =
        MemoryFile::open(&paths.memory_md, DEST_MEMORY_MAX_BYTES).map_err(StoreError::from)?;
    for memory_plan in &plan.memories {
        for entry in &memory_plan.entries {
            if memory_full {
                overflowed_entries += 1;
                continue;
            }
            if memory
                .content()
                .lines()
                .any(|line| line.trim() == entry.as_str())
            {
                duplicate_entries += 1;
                continue;
            }
            match memory.add(entry, memory.revision()) {
                Ok(_) => written_entries += 1,
                Err(_) => {
                    memory_full = true;
                    overflowed_entries += 1;
                }
            }
        }
    }
    lines.push(format!(
        "memory_written: entries={} duplicates={} overflow_skipped={}",
        written_entries, duplicate_entries, overflowed_entries
    ));
    let (sessions_existed, memories_existed) = fs::read(&manifest_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Manifest>(&b).ok())
        .map(|m| (m.backup_sessions_existed, m.backup_memories_existed))
        .unwrap_or((false, false));
    lines.push(format!(
        "manifest: {} (backup sessions_existed={} memories_existed={})",
        manifest_path.display(),
        sessions_existed,
        memories_existed
    ));
    Ok(lines)
}

fn rollback_plan(paths: &RuntimePaths) -> Result<Vec<String>, StoreError> {
    let root = paths.data_dir.join("import-openclaw");
    let manifest_path = root.join("manifest.json");
    if !manifest_path.exists() {
        return Ok(vec![format!(
            "nothing to roll back: no manifest at {}",
            manifest_path.display()
        )]);
    }
    let manifest: Manifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    restore_dir(
        &paths.sessions_dir,
        &root.join("backup").join("sessions"),
        manifest.backup_sessions_existed,
    )?;
    restore_dir(
        &paths.memory_dir,
        &root.join("backup").join("memories"),
        manifest.backup_memories_existed,
    )?;
    fs::remove_dir_all(&root)?;
    Ok(vec![format!(
        "rolled back import-openclaw: restored sessions_existed={} memories_existed={} and removed {}",
        manifest.backup_sessions_existed,
        manifest.backup_memories_existed,
        root.display()
    )])
}

/// Execute `import-openclaw` in dry-run, apply, or rollback mode.
pub fn run(
    cfg: &Config,
    paths: &RuntimePaths,
    from: &Path,
    apply: bool,
    rollback: bool,
    force: bool,
) -> Result<Vec<String>, StoreError> {
    if rollback {
        return rollback_plan(paths);
    }
    let plan = plan(from)?;
    let mut lines = Vec::new();
    if apply {
        lines.push(format!("apply: source={}", from.display()));
        lines.extend(apply_plan(cfg, paths, &plan, from, force)?);
    } else {
        lines.push(format!(
            "dry-run: no changes made (source={})",
            from.display()
        ));
    }
    lines.extend(report_lines(&plan, "plan"));
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_config(root: &Path) -> Config {
        let data = root.join("data");
        let work = root.join("work");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        fs::write(&key, "k\n").unwrap();
        fs::write(&token, "t\n").unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
            data.display(),
            work.display(),
            key.display(),
            token.display()
        );
        Config::parse_str(&text).unwrap()
    }

    fn fixture(root: &Path) -> PathBuf {
        let src = root.join("openclaw");
        fs::create_dir_all(src.join("memories")).unwrap();
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(
            src.join("chat-1.jsonl"),
            concat!(
                "{\"role\":\"user\",\"content\":\"hello\"}\n",
                "{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"hi there\"}]}\n",
                "{\"message\":{\"role\":\"user\",\"content\":\"second\"}}\n",
                "not json\n",
                "{\"foo\":1}\n"
            ),
        )
        .unwrap();
        fs::write(
            src.join("nested").join("..evil.jsonl"),
            "{\"role\":\"user\",\"content\":\"traversal\"}\n",
        )
        .unwrap();
        fs::write(src.join("memory.md"), "# Notes\n- fact one\n\nfact two\n").unwrap();
        fs::write(
            src.join("memories").join("facts.json"),
            r#"["json fact", {"text":"object fact"}, {"bad":1}]"#,
        )
        .unwrap();
        fs::write(src.join("notes.txt"), "unknown file").unwrap();
        src
    }

    fn read_all_sessions(paths: &RuntimePaths, cfg: &Config) -> Vec<(String, String)> {
        let store = Store::open(&paths.sessions_dir, store_config(cfg)).unwrap();
        let cancel = pico_store::CancelFlag::new();
        let mut out = Vec::new();
        store
            .for_each_logical_event(&cancel, |event| {
                out.push((event.session.clone(), event.kind.as_str().to_string()));
                Ok(())
            })
            .unwrap();
        out
    }

    #[test]
    fn dry_run_reports_counts_and_writes_nothing() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&cfg);
        let src = fixture(tmp.path());
        let lines = run(&cfg, &paths, &src, false, false, false).unwrap();
        let joined = lines.join("\n");
        assert!(joined.contains("dry-run: no changes made"), "{joined}");
        assert!(
            joined.contains("sessions=2 messages=4 memory_files=2 memory_entries=4"),
            "{joined}"
        );
        // two unknown JSONL lines + unknown txt file, json entry unknown
        assert!(joined.contains("unknown=4"), "{joined}");
        assert!(!paths.sessions_dir.exists());
        assert!(!paths.memory_md.exists());
        assert!(!paths.data_dir.join("import-openclaw").exists());
    }

    #[test]
    fn apply_writes_sessions_and_memory_then_rollback_restores() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&cfg);
        let src = fixture(tmp.path());

        // Pre-existing memory must be restored byte-for-byte by rollback.
        fs::create_dir_all(&paths.memory_dir).unwrap();
        fs::write(&paths.memory_md, "existing fact\n").unwrap();

        let lines = run(&cfg, &paths, &src, true, false, false).unwrap();
        let joined = lines.join("\n");
        assert!(
            joined.contains("sessions_written: sessions=2 messages=4"),
            "{joined}"
        );
        assert!(joined.contains("memory_written: entries=4"), "{joined}");
        assert!(paths
            .data_dir
            .join("import-openclaw")
            .join("manifest.json")
            .exists());

        let sessions = read_all_sessions(&paths, &cfg);
        let ids: Vec<_> = sessions.iter().map(|(id, _)| id.clone()).collect();
        assert!(ids.iter().any(|id| id == "chat-1"), "{ids:?}");
        assert!(ids.iter().any(|id| id == "evil"), "{ids:?}");
        assert!(!ids.iter().any(|id| id.contains("..")), "{ids:?}");

        let memory = fs::read_to_string(&paths.memory_md).unwrap();
        assert!(memory.contains("existing fact"), "{memory}");
        assert!(memory.contains("fact one"), "{memory}");
        assert!(memory.contains("json fact"), "{memory}");
        assert!(memory.contains("object fact"), "{memory}");

        // Second apply refuses while manifest exists; --force succeeds.
        assert!(run(&cfg, &paths, &src, true, false, false).is_err());
        run(&cfg, &paths, &src, true, false, true).unwrap();

        let rolled = run(&cfg, &paths, &src, false, true, false).unwrap();
        assert!(rolled[0].contains("rolled back"), "{rolled:?}");
        assert_eq!(
            fs::read_to_string(&paths.memory_md).unwrap(),
            "existing fact\n"
        );
        assert!(!paths.sessions_dir.exists());
        assert!(!paths.data_dir.join("import-openclaw").exists());

        // Rollback is idempotent.
        let again = run(&cfg, &paths, &src, false, true, false).unwrap();
        assert!(again[0].contains("nothing to roll back"), "{again:?}");
    }

    #[test]
    fn unknown_binary_oversized_and_symlinks_are_skipped() {
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&cfg);
        let src = tmp.path().join("openclaw");
        fs::create_dir_all(src.join("memories")).unwrap();
        fs::write(src.join("bad.jsonl"), [0u8, 1, 2, 3]).unwrap();
        fs::write(src.join("weird.bin"), "unknown").unwrap();
        let big = "x".repeat((MAX_MEMORY_FILE_BYTES + 1) as usize);
        fs::write(src.join("memory.md"), &big).unwrap();
        fs::write(
            src.join("ok.jsonl"),
            "{\"role\":\"user\",\"content\":\"ok\"}\n",
        )
        .unwrap();
        let target = tmp.path().join("outside.txt");
        fs::write(&target, "outside").unwrap();
        std::os::unix::fs::symlink(&target, src.join("memories").join("linked.md")).unwrap();

        let lines = run(&cfg, &paths, &src, false, false, false).unwrap();
        let joined = lines.join("\n");
        assert!(joined.contains("binary=1"), "{joined}");
        assert!(joined.contains("oversized=1"), "{joined}");
        assert!(joined.contains("symlinks=1"), "{joined}");
        assert!(joined.contains("sessions=1 messages=1"), "{joined}");
        assert!(!joined.contains("outside"), "{joined}");
    }

    #[test]
    fn sanitize_session_id_handles_traversal_and_unicode() {
        assert_eq!(sanitize_session_id("..secret"), "secret");
        assert_eq!(sanitize_session_id("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_session_id("a b\tc"), "a_b_c");
        assert_eq!(sanitize_session_id(".."), "session");
        assert_eq!(sanitize_session_id("héllo"), "h_llo");
        assert!(sanitize_session_id(&"x".repeat(200)).len() <= 128);
    }
}
