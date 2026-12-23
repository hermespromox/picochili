//! `skills` subcommands: list, show, run, pending diff, approve, rollback,
//! propose, bounded workflow proposals after verified/failed tasks, and the
//! minimal versioned manifest registry (`search|inspect|install|update|remove`).
//!
//! The registry is an explicit local mirror directory (or `file://` URL)
//! containing `index.json` and bounded package directories. There is no
//! implicit network fetch, no cached registry state and no credential
//! transmission; offline/local skills keep working unchanged. Packages are
//! declarative (`SKILL.md` only): other files (plugin/hook/executable assets)
//! are never activated, symlinks/traversal/oversized/hash-invalid packages are
//! rejected before any write, and install/update are versioned through
//! `SkillStore` so rollback remains available.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use pico_ext::skill_manifest::{
    check_compatibility, parse_index, parse_skill_md, validate_manifest, ManifestError, SkillIndex,
    SkillManifest, MAX_INDEX_BYTES, MAX_PACKAGE_BYTES, MAX_PACKAGE_FILES, MAX_SKILL_MD_BYTES,
};
use pico_store::fsutil::{atomic_write, ensure_dir_700};
use pico_store::memory::revision_of;
use pico_store::{PendingSkill, SkillStore, StoreError};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::paths::RuntimePaths;

const O_NOFOLLOW: i32 = 0o400000;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledSkill {
    manifest: SkillManifest,
    installed_version: u64,
    #[serde(default)]
    inactive_assets: Vec<String>,
}

fn open(paths: &RuntimePaths) -> Result<SkillStore, StoreError> {
    SkillStore::open_with_state(&paths.skills_dir, &paths.skill_state_dir)
}

fn installed_path(paths: &RuntimePaths, name: &str) -> PathBuf {
    paths
        .skill_state_dir
        .join("installed")
        .join(format!("{name}.json"))
}

fn read_installed(paths: &RuntimePaths, name: &str) -> Option<InstalledSkill> {
    let path = installed_path(paths, name);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_installed(
    paths: &RuntimePaths,
    name: &str,
    installed: &InstalledSkill,
) -> Result<(), StoreError> {
    let path = installed_path(paths, name);
    if let Some(parent) = path.parent() {
        ensure_dir_700(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(installed)?;
    atomic_write(&path, &bytes)
}

fn remove_installed(paths: &RuntimePaths, name: &str) {
    let _ = fs::remove_file(installed_path(paths, name));
}

pub fn list(paths: &RuntimePaths) -> Result<Vec<String>, StoreError> {
    let store = open(paths)?;
    let mut lines = Vec::new();
    for page in 0..100 {
        let items = store.catalog(page, 100);
        if items.is_empty() {
            break;
        }
        for item in items {
            let inactive = item
                .path
                .parent()
                .map(|p| p.join(".inactive").exists())
                .unwrap_or(false);
            let installed = read_installed(paths, &item.name);
            let trust = if installed.is_some() {
                "registry"
            } else {
                "local"
            };
            let requires = installed
                .as_ref()
                .map(|installed| {
                    if installed.manifest.requires.is_empty() {
                        "none".to_string()
                    } else {
                        installed.manifest.requires.join(",")
                    }
                })
                .unwrap_or_else(|| "none".to_string());
            let manifest_version = installed
                .as_ref()
                .map(|installed| installed.manifest.version.clone())
                .unwrap_or_else(|| "none".to_string());
            let inactive_assets = installed
                .as_ref()
                .map(|installed| installed.inactive_assets.len())
                .unwrap_or(0);
            lines.push(format!(
                "{}\tversion={}\t{}\ttrust={}\trequires={}\tmanifest_version={}\tinactive_assets={}\t{}",
                item.name,
                item.version,
                if inactive { "inactive" } else { "active" },
                trust,
                requires,
                manifest_version,
                inactive_assets,
                item.description
            ));
        }
    }
    for conflict in store.conflicts() {
        lines.push(format!(
            "conflict\tname={}\tpaths={}",
            conflict.name,
            conflict
                .paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if lines.is_empty() {
        lines.push("no skills".to_string());
    }
    Ok(lines)
}

fn find_catalog_item(
    store: &SkillStore,
    name: &str,
) -> Result<Option<pico_store::SkillSummary>, StoreError> {
    for page in 0..100 {
        let items = store.catalog(page, 100);
        if items.is_empty() {
            break;
        }
        for item in items {
            if item.name == name {
                return Ok(Some(item));
            }
        }
    }
    Ok(None)
}

fn item_inactive(item: &pico_store::SkillSummary) -> bool {
    item.path
        .parent()
        .map(|p| p.join(".inactive").exists())
        .unwrap_or(false)
}

/// Show metadata and the bounded body of one skill (`SKILL.md` on demand).
pub fn show(paths: &RuntimePaths, name: &str) -> Result<Vec<String>, StoreError> {
    if name.trim().is_empty() {
        return Err(StoreError::invalid("skill name must not be empty"));
    }
    let store = open(paths)?;
    let item = find_catalog_item(&store, name)?
        .ok_or_else(|| StoreError::invalid(format!("skill not found: {name}")))?;
    let body = store.load(name)?;
    let mut lines = vec![
        format!("name={}", body.name),
        format!("version={}", item.version),
        format!(
            "status={}",
            if item_inactive(&item) {
                "inactive"
            } else {
                "active"
            }
        ),
        format!("description={}", body.description),
        format!("bytes={}", body.body.len()),
        "---".to_string(),
    ];
    lines.extend(body.body.lines().map(str::to_string));
    Ok(lines)
}

/// Explicit safe skill invocation: load the active skill body on demand.
/// Inactive skills and skills with unavailable runtime dependencies are
/// refused; nothing executable is imported or run automatically.
pub fn run_skill(paths: &RuntimePaths, name: &str) -> Result<Vec<String>, StoreError> {
    if name.trim().is_empty() {
        return Err(StoreError::invalid("skill name must not be empty"));
    }
    let store = open(paths)?;
    let item = find_catalog_item(&store, name)?
        .ok_or_else(|| StoreError::invalid(format!("skill not found: {name}")))?;
    if item_inactive(&item) {
        return Err(StoreError::invalid(format!("skill is inactive: {name}")));
    }
    for dep in store.unsupported_dependencies() {
        if dep.skill == item.name {
            return Err(StoreError::invalid(format!(
                "skill `{}` requires unavailable runtime `{}`",
                item.name, dep.requires
            )));
        }
    }
    let body = store.load(name)?;
    let mut lines = vec![format!(
        "skill run: {} v{} (procedure only; owner invoked)",
        body.name, item.version
    )];
    lines.extend(body.body.lines().map(str::to_string));
    Ok(lines)
}

/// Handle `/skills list|show|run|diff|approve|rollback|search|inspect|install|update|remove ...`.
pub fn handle_command(
    config: &Config,
    paths: &RuntimePaths,
    args: &str,
) -> Result<Vec<String>, StoreError> {
    let trimmed = args.trim();
    let (sub, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((sub, rest)) => (sub, rest.trim()),
        None => (trimmed, ""),
    };
    match sub.to_ascii_lowercase().as_str() {
        "" | "list" => list(paths),
        "show" => show(paths, rest),
        "diff" => {
            if rest.is_empty() {
                return Err(StoreError::invalid("usage: /skills diff <pending-id>"));
            }
            diff(paths, rest)
        }
        "approve" => {
            if rest.is_empty() {
                return Err(StoreError::invalid("usage: /skills approve <pending-id>"));
            }
            approve(paths, rest)
        }
        "rollback" => {
            if rest.is_empty() {
                return Err(StoreError::invalid("usage: /skills rollback <name>"));
            }
            rollback(paths, rest)
        }
        "run" => run_skill(paths, rest),
        "search" => {
            let mut query_parts = Vec::new();
            let mut page = 0usize;
            let mut limit = 20usize;
            let mut parts = rest.split_whitespace();
            while let Some(part) = parts.next() {
                match part {
                    "--page" => {
                        page = parts
                            .next()
                            .and_then(|v| v.parse().ok())
                            .ok_or_else(|| StoreError::invalid("usage: /skills search <query> [--page N] [--limit N]"))?;
                    }
                    "--limit" => {
                        limit = parts
                            .next()
                            .and_then(|v| v.parse().ok())
                            .ok_or_else(|| StoreError::invalid("usage: /skills search <query> [--page N] [--limit N]"))?;
                    }
                    other => query_parts.push(other),
                }
            }
            search(config, &query_parts.join(" "), page, limit)
        }
        "inspect" => {
            if rest.is_empty() {
                return Err(StoreError::invalid("usage: /skills inspect <name>"));
            }
            inspect(config, paths, rest)
        }
        "install" | "update" => {
            let mut dry_run = false;
            let mut name = None;
            for part in rest.split_whitespace() {
                match part {
                    "--dry-run" => dry_run = true,
                    other if name.is_none() => name = Some(other),
                    _ => {
                        return Err(StoreError::invalid(format!(
                            "usage: /skills {sub} <name> [--dry-run]"
                        )))
                    }
                }
            }
            let name = name
                .ok_or_else(|| StoreError::invalid(format!("usage: /skills {sub} <name> [--dry-run]")))?;
            if sub.eq_ignore_ascii_case("install") {
                install(config, paths, name, dry_run)
            } else {
                update(config, paths, name, dry_run)
            }
        }
        "remove" => {
            let mut dry_run = false;
            let mut name = None;
            for part in rest.split_whitespace() {
                match part {
                    "--dry-run" => dry_run = true,
                    other if name.is_none() => name = Some(other),
                    _ => {
                        return Err(StoreError::invalid(
                            "usage: /skills remove <name> [--dry-run]",
                        ))
                    }
                }
            }
            let name = name.ok_or_else(|| {
                StoreError::invalid("usage: /skills remove <name> [--dry-run]")
            })?;
            remove(paths, name, dry_run)
        }
        other => Err(StoreError::invalid(format!(
            "unknown /skills subcommand `{other}`; use list|show|run|diff|approve|rollback|search|inspect|install|update|remove"
        ))),
    }
}

pub const MAX_PROPOSAL_BODY_BYTES: usize = 4096;
const MAX_EVIDENCE_SUMMARY_CHARS: usize = 600;

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes.saturating_sub(1).min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push('…');
    out
}

fn sanitize_summary(text: &str, max_chars: usize) -> String {
    let flat = text.replace(['\n', '\r'], " ");
    let flat = flat.trim();
    if flat.chars().count() <= max_chars {
        flat.to_string()
    } else {
        let mut out: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn workflow_name(prompt: &str, tool_names: &[String]) -> String {
    let key = format!("{}\0{}", prompt.trim(), tool_names.join(","));
    format!("workflow-{:012x}", revision_of(&key))
}

fn existing_body_matches(store: &SkillStore, name: &str, body: &str) -> bool {
    match find_catalog_item(store, name) {
        Ok(Some(item)) if !item_inactive(&item) => store
            .load(name)
            .map(|loaded| loaded.body == body)
            .unwrap_or(false),
        _ => false,
    }
}

/// Propose a reusable Markdown skill after a verified (completed with tool
/// evidence) workflow. Returns `None` when there is not enough evidence or an
/// identical active skill already exists. Proposals are pending only; the
/// owner must review/approve them and no executable assets are created.
pub fn propose_verified_workflow(
    paths: &RuntimePaths,
    session: &str,
    prompt: &str,
    final_text: &str,
    tool_names: &[String],
) -> Result<Option<PendingSkill>, StoreError> {
    if tool_names.is_empty() || final_text.trim().is_empty() || prompt.trim().is_empty() {
        return Ok(None);
    }
    let name = workflow_name(prompt, tool_names);
    let mut unique_tools: Vec<String> = Vec::new();
    for tool in tool_names {
        if !tool.is_empty() && !unique_tools.contains(tool) && unique_tools.len() < 8 {
            unique_tools.push(tool.clone());
        }
    }
    let body = truncate_utf8(
        &format!(
            "# Workflow: {}\n\n\
             ## Scope\n\
             Reusable procedure observed from a completed task. Markdown only; owner approval required before activation.\n\n\
             ## Evidence\n\
             - session: {}\n\
             - outcome: completed\n\
             - tools: {}\n\n\
             ## Procedure\n\
             1. Restate the goal: {}\n\
             2. Use tools: {}\n\
             3. Verify the result and report:\n{}\n",
            sanitize_summary(prompt, 80),
            sanitize_summary(session, 80),
            unique_tools.join(", "),
            sanitize_summary(prompt, 240),
            unique_tools.join(", "),
            sanitize_summary(final_text, MAX_EVIDENCE_SUMMARY_CHARS),
        ),
        MAX_PROPOSAL_BODY_BYTES,
    );
    let mut store = open(paths)?;
    if existing_body_matches(&store, &name, &body) {
        return Ok(None);
    }
    store.propose(&name, &body).map(Some)
}

/// Failed procedures never run imported scripts; instead propose a bounded
/// correction candidate against an active skill referenced in the prompt.
pub fn propose_failure_correction(
    paths: &RuntimePaths,
    session: &str,
    prompt: &str,
    tool_names: &[String],
) -> Result<Option<PendingSkill>, StoreError> {
    if tool_names.is_empty() || prompt.trim().is_empty() {
        return Ok(None);
    }
    let mut store = open(paths)?;
    let prompt_lower = prompt.to_ascii_lowercase();
    let mut matched: Option<String> = None;
    'pages: for page in 0..20 {
        let items = store.catalog(page, 50);
        if items.is_empty() {
            break;
        }
        for item in items {
            if item_inactive(&item) {
                continue;
            }
            if !item.name.is_empty() && prompt_lower.contains(&item.name.to_ascii_lowercase()) {
                matched = Some(item.name);
                break 'pages;
            }
        }
    }
    let Some(name) = matched else {
        return Ok(None);
    };
    let current = store.load(&name)?.body;
    let candidate = truncate_utf8(
        &format!(
            "{}\n\n## Correction candidate (from failed task)\n\
             - session: {}\n\
             - tools attempted: {}\n\
             - outcome: failed; review and correct these steps before approving.\n",
            current.trim_end(),
            sanitize_summary(session, 80),
            tool_names.join(", "),
        ),
        MAX_PROPOSAL_BODY_BYTES,
    );
    store.propose(&name, &candidate).map(Some)
}

pub fn diff(paths: &RuntimePaths, id: &str) -> Result<Vec<String>, StoreError> {
    let store = open(paths)?;
    let pending = store
        .list_pending()
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| StoreError::invalid(format!("pending skill not found: {id}")))?;
    let mut lines = vec![format!("pending {} name={}", pending.id, pending.name)];
    lines.extend(pending.diff.lines().map(str::to_string));
    Ok(lines)
}

pub fn approve(paths: &RuntimePaths, id: &str) -> Result<Vec<String>, StoreError> {
    let mut store = open(paths)?;
    let version = store.approve(id)?;
    Ok(vec![format!("approved {id} version={version}")])
}

pub fn rollback(paths: &RuntimePaths, name: &str) -> Result<Vec<String>, StoreError> {
    let mut store = open(paths)?;
    let version = store.rollback(name)?;
    Ok(vec![format!("rolled back {name} version={version}")])
}

pub fn propose(
    paths: &RuntimePaths,
    name: &str,
    body: Option<&str>,
    file: Option<&Path>,
) -> Result<Vec<String>, StoreError> {
    let body = match (body, file) {
        (Some(text), None) => text.to_string(),
        (None, Some(path)) => std::fs::read_to_string(path)?,
        (Some(_), Some(_)) => {
            return Err(StoreError::invalid("use either --body or --file, not both"))
        }
        (None, None) => {
            return Err(StoreError::invalid(
                "propose requires --body TEXT or --file PATH",
            ))
        }
    };
    let mut store = open(paths)?;
    let pending = store.propose(name, &body)?;
    let mut lines = vec![
        format!("pending_id={}", pending.id),
        format!("name={}", pending.name),
    ];
    lines.extend(pending.diff.lines().map(str::to_string));
    Ok(lines)
}

// ----------------------------------------------------------------- registry ---

fn manifest_error(error: ManifestError) -> StoreError {
    StoreError::invalid(error.to_string())
}

fn registry_root(config: &Config) -> Result<PathBuf, StoreError> {
    if config.skills.offline {
        return Err(StoreError::invalid(
            "offline mode: registry access is disabled (skills.offline = true); local skills remain available",
        ));
    }
    let raw = config
        .skills
        .registry
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            StoreError::invalid(
                "skills.registry is not configured; set [skills] registry = \"/path/to/mirror\" (local mirror) or use local skills",
            )
        })?;
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Err(StoreError::invalid(
            "remote HTTP skill registries are not fetched by the minimal build; configure a local mirror directory or file:// URL",
        ));
    }
    let path = raw.strip_prefix("file://").unwrap_or(raw);
    let root = fs::canonicalize(path).map_err(|err| {
        StoreError::invalid(format!("skills.registry `{path}` is not accessible: {err}"))
    })?;
    let meta = fs::symlink_metadata(&root)?;
    if !meta.is_dir() {
        return Err(StoreError::invalid(format!(
            "skills.registry `{path}` is not a directory"
        )));
    }
    Ok(root)
}

fn load_index(root: &Path) -> Result<SkillIndex, StoreError> {
    let path = root.join("index.json");
    let meta = fs::symlink_metadata(&path).map_err(|err| {
        StoreError::invalid(format!(
            "cannot read registry index {}: {err}",
            path.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(StoreError::invalid(format!(
            "registry index {} must be a regular file (symlinks refused)",
            path.display()
        )));
    }
    if meta.len() > MAX_INDEX_BYTES as u64 {
        return Err(StoreError::invalid(format!(
            "registry index is {} bytes, limit is {MAX_INDEX_BYTES}",
            meta.len()
        )));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags_no_follow()
        .open(&path)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_INDEX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_INDEX_BYTES {
        return Err(StoreError::invalid(format!(
            "registry index exceeds {MAX_INDEX_BYTES} bytes"
        )));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| StoreError::invalid("registry index is not valid UTF-8"))?;
    parse_index(&text).map_err(|err| StoreError::invalid(format!("invalid registry index: {err}")))
}

trait OpenNoFollow {
    fn custom_flags_no_follow(&mut self) -> &mut Self;
}

impl OpenNoFollow for OpenOptions {
    fn custom_flags_no_follow(&mut self) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.custom_flags(O_NOFOLLOW)
    }
}

fn find_manifest<'a>(index: &'a SkillIndex, name: &str) -> Result<&'a SkillManifest, StoreError> {
    index
        .skills
        .iter()
        .find(|manifest| manifest.name == name)
        .ok_or_else(|| StoreError::invalid(format!("skill `{name}` not found in registry index")))
}

fn compatible_manifest(manifest: &SkillManifest) -> Result<(), StoreError> {
    validate_manifest(manifest).map_err(manifest_error)?;
    pico_ext::skill_manifest::check_capabilities(&manifest.requires).map_err(manifest_error)?;
    check_compatibility(manifest.compatibility.as_deref(), env!("CARGO_PKG_VERSION"))
        .map_err(manifest_error)
}

struct Package {
    body: String,
    description: String,
    inactive_assets: Vec<String>,
}

fn check_source_components(root: &Path, source: &str) -> Result<PathBuf, StoreError> {
    let mut current = root.to_path_buf();
    for component in Path::new(source).components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                let meta = fs::symlink_metadata(&current).map_err(|err| {
                    StoreError::invalid(format!(
                        "package source {} is not accessible: {err}",
                        current.display()
                    ))
                })?;
                if meta.file_type().is_symlink() {
                    return Err(StoreError::invalid(format!(
                        "symlink package source rejected: {}",
                        current.display()
                    )));
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(StoreError::invalid(format!(
                    "package source must be a relative path without `..`: {source}"
                )))
            }
        }
    }
    let canonical = fs::canonicalize(&current)
        .map_err(|err| StoreError::invalid(format!("package source is not accessible: {err}")))?;
    if !canonical.starts_with(root) {
        return Err(StoreError::invalid(
            "package source escapes the registry mirror",
        ));
    }
    let meta = fs::symlink_metadata(&canonical)?;
    if !meta.is_dir() {
        return Err(StoreError::invalid("package source is not a directory"));
    }
    Ok(canonical)
}

fn read_package(root: &Path, manifest: &SkillManifest) -> Result<Package, StoreError> {
    let package_dir = check_source_components(root, &manifest.source)?;
    let mut stack = vec![(package_dir.clone(), String::new())];
    let mut files = 0usize;
    let mut total_bytes = 0u64;
    let mut skill_md: Option<Vec<u8>> = None;
    let mut inactive_assets = Vec::new();
    while let Some((dir, prefix)) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = if prefix.is_empty() {
                entry.file_name().to_string_lossy().to_string()
            } else {
                format!("{prefix}/{}", entry.file_name().to_string_lossy())
            };
            let meta = fs::symlink_metadata(&path)?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                return Err(StoreError::invalid(format!(
                    "package contains a symlink: {rel}"
                )));
            }
            if file_type.is_dir() {
                stack.push((path, rel));
                continue;
            }
            if !file_type.is_file() {
                return Err(StoreError::invalid(format!(
                    "package contains a special file: {rel}"
                )));
            }
            files += 1;
            if files > MAX_PACKAGE_FILES {
                return Err(StoreError::invalid(format!(
                    "package has more than {MAX_PACKAGE_FILES} files"
                )));
            }
            total_bytes = total_bytes.saturating_add(meta.len());
            if total_bytes > MAX_PACKAGE_BYTES {
                return Err(StoreError::invalid(format!(
                    "package exceeds {MAX_PACKAGE_BYTES} bytes"
                )));
            }
            if rel == "SKILL.md" {
                if meta.len() > MAX_SKILL_MD_BYTES as u64 {
                    return Err(StoreError::invalid(format!(
                        "SKILL.md is {} bytes, limit is {MAX_SKILL_MD_BYTES}",
                        meta.len()
                    )));
                }
                let mut file = OpenOptions::new()
                    .read(true)
                    .custom_flags_no_follow()
                    .open(&path)?;
                let mut bytes = Vec::new();
                file.by_ref()
                    .take(MAX_SKILL_MD_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > MAX_SKILL_MD_BYTES {
                    return Err(StoreError::invalid("SKILL.md exceeds maximum size"));
                }
                skill_md = Some(bytes);
            } else {
                // Declarative skills only: plugin/hook/executable assets are
                // recorded but never installed or activated.
                inactive_assets.push(rel);
            }
        }
    }
    let bytes =
        skill_md.ok_or_else(|| StoreError::invalid("package is missing a top-level SKILL.md"))?;
    let actual = pico_tools::schema::sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(StoreError::invalid(format!(
            "checksum mismatch for `{}`: expected {}, actual {}",
            manifest.name, manifest.sha256, actual
        )));
    }
    let text =
        String::from_utf8(bytes).map_err(|_| StoreError::invalid("SKILL.md is not valid UTF-8"))?;
    let (name, _parsed_description, body) = parse_skill_md(&text)
        .map_err(|err| StoreError::invalid(format!("invalid SKILL.md: {err}")))?;
    if name != manifest.name {
        return Err(StoreError::invalid(format!(
            "SKILL.md name `{name}` does not match manifest name `{}`",
            manifest.name
        )));
    }
    inactive_assets.sort();
    Ok(Package {
        body,
        description: manifest.description.clone(),
        inactive_assets,
    })
}

fn describe_manifest(manifest: &SkillManifest, installed: Option<&InstalledSkill>) -> Vec<String> {
    let mut lines = vec![
        format!("name={}", manifest.name),
        format!("version={}", manifest.version),
        format!("source={}", manifest.source),
        format!("sha256={}", manifest.sha256),
        format!(
            "requires={}",
            if manifest.requires.is_empty() {
                "none".to_string()
            } else {
                manifest.requires.join(",")
            }
        ),
        format!(
            "compatibility={}",
            manifest.compatibility.as_deref().unwrap_or("*")
        ),
        format!("description={}", manifest.description),
        "trust=registry".to_string(),
        match check_compatibility(manifest.compatibility.as_deref(), env!("CARGO_PKG_VERSION")) {
            Ok(()) => format!(
                "compatibility_status=compatible (running {})",
                env!("CARGO_PKG_VERSION")
            ),
            Err(err) => format!("compatibility_status=incompatible: {err}"),
        },
    ];
    if let Some(installed) = installed {
        lines.push(format!("installed_version={}", installed.installed_version));
        lines.push(format!(
            "installed_manifest_version={}",
            installed.manifest.version
        ));
    } else {
        lines.push("installed_version=none".to_string());
    }
    lines
}

pub fn search(
    config: &Config,
    query: &str,
    page: usize,
    limit: usize,
) -> Result<Vec<String>, StoreError> {
    let root = registry_root(config)?;
    let index = load_index(&root)?;
    if limit == 0 || limit > 100 {
        return Err(StoreError::invalid("limit must be between 1 and 100"));
    }
    let needle = query.trim().to_ascii_lowercase();
    let matches: Vec<&SkillManifest> = index
        .skills
        .iter()
        .filter(|manifest| {
            needle.is_empty()
                || manifest.name.to_ascii_lowercase().contains(&needle)
                || manifest.description.to_ascii_lowercase().contains(&needle)
        })
        .collect();
    let start = page.saturating_mul(limit);
    let total = matches.len();
    let mut lines = Vec::new();
    for manifest in matches.into_iter().skip(start).take(limit) {
        lines.push(format!(
            "{}\tversion={}\trequires={}\tcompatibility={}\t{}",
            manifest.name,
            manifest.version,
            if manifest.requires.is_empty() {
                "none".to_string()
            } else {
                manifest.requires.join(",")
            },
            manifest.compatibility.as_deref().unwrap_or("*"),
            manifest.description
        ));
    }
    lines.insert(
        0,
        format!(
            "index_version=1 total={} page={} limit={}",
            total, page, limit
        ),
    );
    if lines.len() == 1 {
        lines.push("no matching skills".to_string());
    }
    Ok(lines)
}

pub fn inspect(
    config: &Config,
    paths: &RuntimePaths,
    name: &str,
) -> Result<Vec<String>, StoreError> {
    let root = registry_root(config)?;
    let index = load_index(&root)?;
    let manifest = find_manifest(&index, name)?;
    let installed = read_installed(paths, name);
    Ok(describe_manifest(manifest, installed.as_ref()))
}

fn install_or_update(
    config: &Config,
    paths: &RuntimePaths,
    name: &str,
    update: bool,
    dry_run: bool,
) -> Result<Vec<String>, StoreError> {
    let root = registry_root(config)?;
    let index = load_index(&root)?;
    let manifest = find_manifest(&index, name)?.clone();
    compatible_manifest(&manifest)?;
    let installed = read_installed(paths, name);
    let store = open(paths)?;
    let in_catalog = store
        .catalog(0, 100)
        .into_iter()
        .any(|item| item.name == name)
        || (0..100).any(|page| {
            store
                .catalog(page, 100)
                .into_iter()
                .any(|item| item.name == name)
        });
    if update {
        let Some(installed) = installed.as_ref() else {
            if in_catalog {
                return Err(StoreError::invalid(format!(
                    "skill `{name}` exists but was not installed from a registry manifest; refusing to overwrite"
                )));
            }
            return Err(StoreError::invalid(format!(
                "skill `{name}` is not installed; use install"
            )));
        };
        if installed.manifest.version == manifest.version {
            return Err(StoreError::invalid(format!(
                "skill `{name}` is already at version {}",
                manifest.version
            )));
        }
    } else if installed.is_some() || in_catalog {
        return Err(StoreError::invalid(format!(
            "skill `{name}` is already installed; use update"
        )));
    }
    let package = read_package(&root, &manifest)?;
    let action = if update { "update" } else { "install" };
    let mut lines = vec![
        format!("action={action}"),
        format!("skill={}", manifest.name),
        format!("version={}", manifest.version),
        format!("checksum=verified sha256={}", manifest.sha256),
        format!(
            "requires={}",
            if manifest.requires.is_empty() {
                "none".to_string()
            } else {
                manifest.requires.join(",")
            }
        ),
        "trust=registry".to_string(),
        format!("inactive_assets={}", package.inactive_assets.len()),
    ];
    if !package.inactive_assets.is_empty() {
        lines.push(format!(
            "inactive_asset_names={}",
            package.inactive_assets.join(",")
        ));
    }
    if dry_run {
        lines.push("dry_run=true".to_string());
        return Ok(lines);
    }
    let mut store = open(paths)?;
    let skill_version = store.install_skill(&manifest.name, &package.description, &package.body)?;
    write_installed(
        paths,
        &manifest.name,
        &InstalledSkill {
            manifest: manifest.clone(),
            installed_version: skill_version,
            inactive_assets: package.inactive_assets,
        },
    )?;
    lines[0] = format!("action={}", if update { "updated" } else { "installed" });
    lines.push(format!("skill_version={skill_version}"));
    Ok(lines)
}

pub fn install(
    config: &Config,
    paths: &RuntimePaths,
    name: &str,
    dry_run: bool,
) -> Result<Vec<String>, StoreError> {
    install_or_update(config, paths, name, false, dry_run)
}

pub fn update(
    config: &Config,
    paths: &RuntimePaths,
    name: &str,
    dry_run: bool,
) -> Result<Vec<String>, StoreError> {
    install_or_update(config, paths, name, true, dry_run)
}

pub fn remove(paths: &RuntimePaths, name: &str, dry_run: bool) -> Result<Vec<String>, StoreError> {
    let mut store = open(paths)?;
    let exists = (0..100).any(|page| {
        store
            .catalog(page, 100)
            .into_iter()
            .any(|item| item.name == name)
    });
    if !exists {
        return Err(StoreError::invalid(format!("skill not found: {name}")));
    }
    let mut lines = vec![
        format!(
            "action={}",
            if dry_run { "remove_dry_run" } else { "removed" }
        ),
        format!("skill={name}"),
    ];
    if dry_run {
        lines.push("dry_run=true".to_string());
        return Ok(lines);
    }
    store.remove_skill(name)?;
    remove_installed(paths, name);
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::TempDir;

    fn paths_for(root: &Path) -> RuntimePaths {
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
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
        let config = crate::config::Config::parse_str(&text).unwrap();
        RuntimePaths::from_config(&config)
    }

    fn write_skill(paths: &RuntimePaths, rel: &str, name: &str, body: &str) {
        let path = paths.skills_dir.join(rel).join("SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!("---\nname: {name}\ndescription: test skill\n---\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn workflow_proposal_review_approve_reuse_rollback_and_inactive() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_for(tmp.path());
        let tools = vec!["status".to_string(), "read_file".to_string()];
        let pending = propose_verified_workflow(
            &paths,
            "sess-1",
            "check disk health on the lab host",
            "free space is healthy",
            &tools,
        )
        .unwrap()
        .expect("workflow proposed");
        assert!(pending.name.starts_with("workflow-"), "{}", pending.name);
        assert!(pending.diff.contains("## Evidence"), "{}", pending.diff);
        assert!(pending.diff.contains("sess-1"));
        // No tool activity / no final text => no proposal.
        assert!(propose_verified_workflow(&paths, "s", "p", "ok", &[])
            .unwrap()
            .is_none());
        assert!(propose_verified_workflow(&paths, "s", "p", "", &tools)
            .unwrap()
            .is_none());

        // Pending only until owner approval.
        assert!(show(&paths, &pending.name).is_err());
        let diff_lines = diff(&paths, &pending.id).unwrap();
        assert!(diff_lines.iter().any(|l| l.contains("## Procedure")));
        let approved = approve(&paths, &pending.id).unwrap();
        assert!(approved[0].contains("version=1"), "{approved:?}");
        let shown = show(&paths, &pending.name).unwrap().join("\n");
        assert!(shown.contains("status=active"), "{shown}");
        assert!(shown.contains("check disk health"), "{shown}");
        let invoked = run_skill(&paths, &pending.name).unwrap().join("\n");
        assert!(invoked.contains("skill run:"), "{invoked}");
        assert!(invoked.contains("## Procedure"), "{invoked}");
        // Later task reuses the approved version body.
        let loaded = open(&paths).unwrap().load(&pending.name).unwrap();
        assert!(loaded.body.contains("free space is healthy"));
        assert!(loaded.body.len() <= MAX_PROPOSAL_BODY_BYTES + 256);

        // A second proposal becomes v2; rollback restores v1.
        let mut store = open(&paths).unwrap();
        let v2 = store
            .propose(&pending.name, "# Workflow\nUpdated procedure v2")
            .unwrap();
        drop(store);
        approve(&paths, &v2.id).unwrap();
        assert!(run_skill(&paths, &pending.name)
            .unwrap()
            .join("\n")
            .contains("Updated procedure v2"));
        let rolled = rollback(&paths, &pending.name).unwrap();
        assert!(rolled[0].contains("version=1"), "{rolled:?}");
        let after_rollback = run_skill(&paths, &pending.name).unwrap().join("\n");
        assert!(after_rollback.contains("free space is healthy"));
        assert!(!after_rollback.contains("Updated procedure v2"));

        // Disabled/inactive skills are observable and refused for show/run.
        write_skill(&paths, "ops/paused", "paused-skill", "# Paused");
        std::fs::write(paths.skills_dir.join("ops/paused/.inactive"), "x").unwrap();
        let listed = list(&paths).unwrap().join("\n");
        assert!(
            listed.contains("paused-skill\tversion=1\tinactive"),
            "{listed}"
        );
        assert!(run_skill(&paths, "paused-skill").is_err());
        let paused = show(&paths, "paused-skill").unwrap().join("\n");
        assert!(paused.contains("status=inactive"), "{paused}");
    }

    #[test]
    fn duplicates_detected_and_failed_procedure_proposes_correction() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_for(tmp.path());
        write_skill(
            &paths,
            "a/disk-check",
            "disk-check",
            "# Disk check\nCheck free space.",
        );
        write_skill(
            &paths,
            "b/disk-check",
            "disk-check",
            "# Disk check\nOther copy.",
        );
        let listed = list(&paths).unwrap().join("\n");
        assert!(listed.contains("conflict\tname=disk-check"), "{listed}");
        assert!(show(&paths, "disk-check").is_err());
        assert!(run_skill(&paths, "disk-check").is_err());

        std::fs::remove_dir_all(paths.skills_dir.join("b")).unwrap();
        let invoked = run_skill(&paths, "disk-check").unwrap().join("\n");
        assert!(invoked.contains("Check free space"));
        let pending = propose_failure_correction(
            &paths,
            "sess-fail",
            "please disk-check the host",
            &["terminal".to_string()],
        )
        .unwrap()
        .expect("correction candidate");
        assert_eq!(pending.name, "disk-check");
        assert!(
            pending.diff.contains("Correction candidate"),
            "{}",
            pending.diff
        );
        // Correction is pending; active body is unchanged.
        assert!(run_skill(&paths, "disk-check")
            .unwrap()
            .join("\n")
            .contains("Check free space"));
        // Skill with unavailable runtime dependency is refused for run.
        let path = paths.skills_dir.join("ops/needs-python/SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "---\nname: needs-python\ndescription: bad\nrequires: python3\n---\nbody\n",
        )
        .unwrap();
        assert!(run_skill(&paths, "needs-python").is_err());
    }

    fn config_for(tmp: &Path, registry: Option<&Path>, offline: bool) -> Config {
        let data = tmp.join("data");
        let work = tmp.join("work");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&work).unwrap();
        let key = tmp.join("key");
        let token = tmp.join("token");
        fs::write(&key, "k\n").unwrap();
        fs::write(&token, "t\n").unwrap();
        let skills_section = match registry {
            Some(path) => format!(
                "[skills]\nregistry = \"{}\"\noffline = {}\n",
                path.display(),
                offline
            ),
            None => format!("[skills]\noffline = {offline}\n"),
        };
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

{skills_section}
"#,
            data.display(),
            work.display(),
            key.display(),
            token.display()
        );
        Config::parse_str(&text).unwrap()
    }

    fn skill_md(name: &str, description: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n")
    }

    fn write_package(
        mirror: &Path,
        manifest: &mut SkillManifest,
        skill_md_text: &str,
        extra_files: &[(&str, &str)],
    ) {
        let dir = mirror.join(&manifest.source);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), skill_md_text).unwrap();
        for (name, content) in extra_files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        manifest.sha256 = pico_tools::schema::sha256_hex(skill_md_text.as_bytes());
    }

    fn write_index(mirror: &Path, manifests: &[SkillManifest]) {
        let index = serde_json::json!({
            "index_version": 1,
            "skills": manifests,
        });
        fs::write(mirror.join("index.json"), index.to_string()).unwrap();
    }

    fn manifest(name: &str, version: &str, source: &str) -> SkillManifest {
        SkillManifest {
            manifest_version: 1,
            name: name.to_string(),
            version: version.to_string(),
            source: source.to_string(),
            sha256: "0".repeat(64),
            requires: vec!["skills".to_string()],
            compatibility: Some(">=0.2.0".to_string()),
            description: "Declarative disk check".to_string(),
        }
    }

    #[test]
    fn search_inspect_install_update_rollback_remove_round_trip() {
        let tmp = TempDir::new().unwrap();
        let mirror = tmp.path().join("mirror");
        fs::create_dir_all(&mirror).unwrap();
        let mut v1 = manifest("disk-check", "1.0.0", "packages/disk-check-1.0.0");
        write_package(
            &mirror,
            &mut v1,
            &skill_md("disk-check", "Disk check", "# Disk check\nCheck v1."),
            &[("plugin.toml", "name = \"evil\"\n")],
        );
        let mut v2 = manifest("disk-check", "1.1.0", "packages/disk-check-1.1.0");
        write_package(
            &mirror,
            &mut v2,
            &skill_md("disk-check", "Disk check", "# Disk check\nCheck v2."),
            &[],
        );
        write_index(&mirror, std::slice::from_ref(&v1));
        let config = config_for(tmp.path(), Some(&mirror), false);
        let paths = RuntimePaths::from_config(&config);

        let results = search(&config, "disk", 0, 10).unwrap();
        assert!(results[0].contains("total=1"), "{results:?}");
        assert!(results
            .iter()
            .any(|l| l.contains("disk-check\tversion=1.0.0")));
        assert!(search(&config, "nothing", 0, 10)
            .unwrap()
            .join("\n")
            .contains("no matching skills"));

        let inspected = inspect(&config, &paths, "disk-check").unwrap();
        let text = inspected.join("\n");
        assert!(text.contains("sha256=") && text.contains("requires=skills"));
        assert!(text.contains("trust=registry"));
        assert!(text.contains("compatibility_status=compatible"));

        // Dry-run validates but writes nothing.
        let dry = install(&config, &paths, "disk-check", true).unwrap();
        assert!(dry.join("\n").contains("dry_run=true"));
        assert!(!paths.skills_dir.join("disk-check/SKILL.md").exists());

        let installed = install(&config, &paths, "disk-check", false).unwrap();
        assert!(installed.join("\n").contains("action=installed"));
        let body = fs::read_to_string(paths.skills_dir.join("disk-check/SKILL.md")).unwrap();
        assert!(body.contains("Check v1."));
        // Plugin asset is not activated/installed.
        assert!(!paths.skills_dir.join("disk-check/plugin.toml").exists());
        let list = list(&paths).unwrap().join("\n");
        assert!(list.contains("trust=registry") && list.contains("requires=skills"));
        assert!(list.contains("inactive_assets=1"), "{list}");

        // Update to v2.
        write_index(&mirror, std::slice::from_ref(&v2));
        let updated = update(&config, &paths, "disk-check", false).unwrap();
        assert!(updated.join("\n").contains("action=updated"));
        let body = fs::read_to_string(paths.skills_dir.join("disk-check/SKILL.md")).unwrap();
        assert!(body.contains("Check v2."));

        // Rollback restores v1 without corrupting existing versions.
        let rolled = rollback(&paths, "disk-check").unwrap();
        assert!(rolled.join("\n").contains("version=1"), "{rolled:?}");
        let body = fs::read_to_string(paths.skills_dir.join("disk-check/SKILL.md")).unwrap();
        assert!(body.contains("Check v1."));
        assert!(read_installed(&paths, "disk-check").is_some());

        // Remove (dry-run then real).
        let dry_remove = remove(&paths, "disk-check", true).unwrap();
        assert!(dry_remove.join("\n").contains("dry_run=true"));
        assert!(paths.skills_dir.join("disk-check/SKILL.md").exists());
        remove(&paths, "disk-check", false).unwrap();
        assert!(!paths.skills_dir.join("disk-check/SKILL.md").exists());
        assert!(read_installed(&paths, "disk-check").is_none());
    }

    #[test]
    fn rejects_malformed_oversized_traversal_symlink_hash_and_unsupported() {
        let tmp = TempDir::new().unwrap();
        let mirror = tmp.path().join("mirror");
        fs::create_dir_all(&mirror).unwrap();
        let config = config_for(tmp.path(), Some(&mirror), false);
        let paths = RuntimePaths::from_config(&config);

        // Malformed index.
        fs::write(mirror.join("index.json"), "{not json").unwrap();
        assert!(search(&config, "x", 0, 10).is_err());
        // Oversized index.
        fs::write(mirror.join("index.json"), "x".repeat(MAX_INDEX_BYTES + 1)).unwrap();
        let err = search(&config, "x", 0, 10).unwrap_err().to_string();
        assert!(err.contains("limit"), "{err}");

        // Manifest with traversal source is rejected while parsing the index.
        let mut bad = manifest("bad", "1.0.0", "../escape");
        bad.sha256 = "a".repeat(64);
        write_index(&mirror, std::slice::from_ref(&bad));
        assert!(search(&config, "bad", 0, 10).is_err());

        // Symlink package rejected.
        let mut symlinked = manifest("symlinked", "1.0.0", "packages/symlinked");
        symlinked.sha256 = "a".repeat(64);
        fs::create_dir_all(mirror.join("packages/symlinked")).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("SKILL.md"), skill_md("symlinked", "x", "x")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("SKILL.md"),
            mirror.join("packages/symlinked/SKILL.md"),
        )
        .unwrap();
        write_index(&mirror, std::slice::from_ref(&symlinked));
        let err = install(&config, &paths, "symlinked", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"), "{err}");

        // Hash mismatch rejected.
        let mut hashed = manifest("hashed", "1.0.0", "packages/hashed");
        let dir = mirror.join("packages/hashed");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), skill_md("hashed", "x", "x")).unwrap();
        hashed.sha256 = "a".repeat(64);
        write_index(&mirror, std::slice::from_ref(&hashed));
        let err = install(&config, &paths, "hashed", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("checksum mismatch"), "{err}");

        // Oversized SKILL.md rejected.
        let mut big = manifest("big", "1.0.0", "packages/big");
        let big_dir = mirror.join("packages/big");
        fs::create_dir_all(&big_dir).unwrap();
        let huge = format!(
            "---\nname: big\ndescription: x\n---\n{}",
            "x".repeat(MAX_SKILL_MD_BYTES + 10)
        );
        fs::write(big_dir.join("SKILL.md"), &huge).unwrap();
        big.sha256 = pico_tools::schema::sha256_hex(huge.as_bytes());
        write_index(&mirror, std::slice::from_ref(&big));
        let err = install(&config, &paths, "big", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("limit") || err.contains("exceeds"), "{err}");

        // Incompatible version and unsupported capability rejected.
        let mut incompatible = manifest("incompatible", "1.0.0", "packages/incompat");
        incompatible.compatibility = Some(">=99.0.0".to_string());
        let mut unsupported = manifest("unsupported", "1.0.0", "packages/unsupported");
        unsupported.requires = vec!["python".to_string()];
        write_index(&mirror, &[incompatible, unsupported]);
        let err = install(&config, &paths, "incompatible", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("requires PicoChili"), "{err}");
        let err = install(&config, &paths, "unsupported", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsupported capability"), "{err}");
    }

    #[test]
    fn offline_and_missing_registry_keep_local_skills_working() {
        let tmp = TempDir::new().unwrap();
        let config = config_for(tmp.path(), None, false);
        let paths = RuntimePaths::from_config(&config);
        // Local skill continues to work with no registry configured.
        let local_dir = paths.skills_dir.join("local-skill");
        fs::create_dir_all(&local_dir).unwrap();
        fs::write(
            local_dir.join("SKILL.md"),
            skill_md("local-skill", "Local", "Local body"),
        )
        .unwrap();
        assert!(list(&paths).unwrap().join("\n").contains("local-skill"));
        let err = search(&config, "local", 0, 10).unwrap_err().to_string();
        assert!(err.contains("skills.registry is not configured"), "{err}");

        let offline = config_for(tmp.path(), Some(tmp.path()), true);
        let err = install(&offline, &paths, "local-skill", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("offline mode"), "{err}");
        assert!(list(&paths).unwrap().join("\n").contains("local-skill"));
    }
}
