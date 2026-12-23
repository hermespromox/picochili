//! `skills` subcommands: list, show, run, pending diff, approve, rollback,
//! propose, and bounded workflow proposals after verified/failed tasks.

use std::path::Path;

use pico_store::memory::revision_of;
use pico_store::{PendingSkill, SkillStore, StoreError};

use crate::paths::RuntimePaths;

fn open(paths: &RuntimePaths) -> Result<SkillStore, StoreError> {
    SkillStore::open_with_state(&paths.skills_dir, &paths.skill_state_dir)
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
            lines.push(format!(
                "{}\tversion={}\t{}\t{}",
                item.name,
                item.version,
                if inactive { "inactive" } else { "active" },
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

/// Handle `/skills list|show|diff|approve|rollback|run ...`.
pub fn handle_command(paths: &RuntimePaths, args: &str) -> Result<Vec<String>, StoreError> {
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
        other => Err(StoreError::invalid(format!(
            "unknown /skills subcommand `{other}`; use list|show|diff|approve|rollback|run"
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
}
