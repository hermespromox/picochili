//! Skill metadata parsing, rendering, simple line diffs and safe JSON helpers.

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSkill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub requires: Vec<String>,
}

fn strip_eol(line: &str) -> &str {
    line.trim_end_matches('\n').trim_end_matches('\r')
}

fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

/// Parse YAML-ish frontmatter (`---` fenced, `key: value` lines) followed by a body.
pub fn parse_skill(text: &str) -> Result<ParsedSkill, StoreError> {
    let mut lines = text.split_inclusive('\n');
    let first = lines
        .next()
        .ok_or_else(|| StoreError::corruption("skill file is empty"))?;
    if strip_eol(first).trim() != "---" {
        return Err(StoreError::corruption(
            "skill metadata must start with `---` frontmatter",
        ));
    }
    let mut offset = first.len();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut closed = false;
    for line in lines {
        offset += line.len();
        let trimmed = strip_eol(line).trim();
        if trimmed == "---" {
            closed = true;
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (key, value) = trimmed.split_once(':').ok_or_else(|| {
            StoreError::corruption(format!("malformed skill metadata line: {trimmed:?}"))
        })?;
        let key = key.trim();
        if key.is_empty() {
            return Err(StoreError::corruption(
                "malformed skill metadata: empty key",
            ));
        }
        if fields.insert(key.to_string(), unquote(value)).is_some() {
            return Err(StoreError::corruption(format!(
                "duplicate skill metadata key: {key}"
            )));
        }
    }
    if !closed {
        return Err(StoreError::corruption(
            "skill frontmatter is missing its closing `---`",
        ));
    }
    let name = fields
        .remove("name")
        .ok_or_else(|| StoreError::corruption("skill metadata missing `name`"))?;
    if name.trim().is_empty() {
        return Err(StoreError::corruption("skill metadata `name` is empty"));
    }
    let description = fields
        .remove("description")
        .ok_or_else(|| StoreError::corruption("skill metadata missing `description`"))?;
    let requires = fields
        .remove("requires")
        .map(|raw| {
            raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let body = text.get(offset..).unwrap_or("").to_string();
    Ok(ParsedSkill {
        name: name.trim().to_string(),
        description: description.trim().to_string(),
        body,
        requires,
    })
}

/// Render a SKILL.md document from metadata and a body.
pub fn render_skill_md(name: &str, description: &str, body: &str) -> String {
    let desc = description.replace(['\n', '\r'], " ");
    format!(
        "---\nname: {name}\ndescription: {}\n---\n{body}",
        desc.trim()
    )
}

/// Validate a skill name as a single safe path component.
pub fn validate_skill_name(name: &str) -> Result<(), StoreError> {
    if name.is_empty() || name.len() > 128 {
        return Err(StoreError::invalid("skill name must be 1..=128 characters"));
    }
    if name == "." || name == ".." || name.starts_with('.') {
        return Err(StoreError::invalid(format!(
            "skill name must not be hidden or relative: {name:?}"
        )));
    }
    let ok = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
    if !ok {
        return Err(StoreError::invalid(format!(
            "skill name contains unsafe characters: {name:?}"
        )));
    }
    Ok(())
}

/// Derive a short description when none exists yet.
pub fn derive_description(body: &str, name: &str) -> String {
    let line = body
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or(name);
    let mut out: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        out.push('…');
    }
    out
}

/// Simple unified-ish line diff between two versions of a skill body.
pub fn line_diff(old: &str, new: &str, name: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    let mut out = String::new();
    out.push_str(&format!("--- a/{name}\n+++ b/{name}\n"));
    out.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        if old_lines.is_empty() { 0 } else { 1 },
        old_lines.len(),
        if new_lines.is_empty() { 0 } else { 1 },
        new_lines.len()
    ));
    for line in &old_lines[..prefix] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    for line in old_mid {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in new_mid {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    for line in &old_lines[old_lines.len() - suffix..] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Write a JSON value atomically with restrictive permissions.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_dir_700(parent)?;
        }
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    atomic_write(path, &bytes)
}

/// Read a JSON value from disk.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, StoreError> {
    let bytes = fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}
