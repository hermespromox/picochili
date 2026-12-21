//! `skills` subcommands: list, pending diff, approve, rollback, propose.

use std::path::Path;

use pico_store::{SkillStore, StoreError};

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
    if lines.is_empty() {
        lines.push("no skills".to_string());
    }
    Ok(lines)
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
