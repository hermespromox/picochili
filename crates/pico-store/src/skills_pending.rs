//! Pending skill proposals, approval versions and rollback for `SkillStore`.

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700};
use crate::memory::revision_of;
use crate::skill_fs::read_full_skill;
use crate::skill_meta::{
    derive_description, line_diff, read_json, render_skill_md, validate_skill_name, write_json,
};
use crate::skills::{PendingSkill, SkillStore, DEFAULT_SKILL_BODY_MAX_BYTES};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingRecord {
    id: String,
    name: String,
    body: String,
    diff: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct VersionEntry {
    pub(crate) version: u64,
    pub(crate) content: String,
    #[serde(default)]
    parent: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SkillHistory {
    #[allow(dead_code)]
    name: String,
    pub(crate) versions: Vec<VersionEntry>,
    pub(crate) current: usize,
}

impl SkillStore {
    /// Store a pending skill proposal with a unified-ish line diff.
    pub fn propose(&mut self, name: &str, body: &str) -> Result<PendingSkill, StoreError> {
        validate_skill_name(name)?;
        if body.is_empty() {
            return Err(StoreError::invalid("skill body must not be empty"));
        }
        if body.len() > DEFAULT_SKILL_BODY_MAX_BYTES {
            return Err(StoreError::invalid(format!(
                "skill body is {} bytes, exceeds maximum {} bytes",
                body.len(),
                DEFAULT_SKILL_BODY_MAX_BYTES
            )));
        }
        let old_body = match self.resolve_path_opt(name)? {
            Some(path) => read_full_skill(&path, DEFAULT_SKILL_BODY_MAX_BYTES)
                .map(|(_, b)| b)
                .unwrap_or_default(),
            None => String::new(),
        };
        let id = format!("p-{:016x}", revision_of(&format!("{name}\0{body}")));
        let path = self.pending_path(&id);
        if path.exists() {
            let rec: PendingRecord = read_json(&path)?;
            return Ok(PendingSkill {
                id: rec.id,
                name: rec.name,
                diff: rec.diff,
            });
        }
        let diff = line_diff(&old_body, body, name);
        let rec = PendingRecord {
            id: id.clone(),
            name: name.to_string(),
            body: body.to_string(),
            diff: diff.clone(),
        };
        write_json(&path, &rec)?;
        Ok(PendingSkill {
            id,
            name: name.to_string(),
            diff,
        })
    }

    /// All pending proposals ordered by id.
    pub fn list_pending(&self) -> Vec<PendingSkill> {
        let dir = self.state_dir.join("pending");
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(&dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(rec) = read_json::<PendingRecord>(&path) {
                out.push(PendingSkill {
                    id: rec.id,
                    name: rec.name,
                    diff: rec.diff,
                });
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Approve a pending proposal, creating a new version; returns that version.
    pub fn approve(&mut self, pending_id: &str) -> Result<u64, StoreError> {
        if pending_id.is_empty()
            || !pending_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(StoreError::invalid(format!(
                "invalid pending id: {pending_id:?}"
            )));
        }
        let pending_path = self.pending_path(pending_id);
        if !pending_path.exists() {
            return Err(StoreError::invalid(format!(
                "pending skill not found: {pending_id}"
            )));
        }
        let rec: PendingRecord = read_json(&pending_path)?;
        validate_skill_name(&rec.name)?;
        let existing_path = self.resolve_path_opt(&rec.name)?;
        let existing = match &existing_path {
            Some(p) => Some(read_full_skill(p, DEFAULT_SKILL_BODY_MAX_BYTES)?),
            None => None,
        };
        let mut history = match self.load_history(&rec.name)? {
            Some(h) => h,
            None => {
                let mut h = SkillHistory {
                    name: rec.name.clone(),
                    versions: Vec::new(),
                    current: 0,
                };
                if let Some(path) = &existing_path {
                    let content = fs::read_to_string(path)?;
                    h.versions.push(VersionEntry {
                        version: 1,
                        content,
                        parent: None,
                    });
                }
                h
            }
        };
        let description = match &existing {
            Some((parsed, _)) => parsed.description.clone(),
            None => derive_description(&rec.body, &rec.name),
        };
        let content = render_skill_md(&rec.name, &description, &rec.body);
        let next_version = history.versions.last().map(|v| v.version + 1).unwrap_or(1);
        let path = existing_path.unwrap_or_else(|| self.root.join(&rec.name).join("SKILL.md"));
        if let Some(parent) = path.parent() {
            ensure_dir_700(parent)?;
        }
        atomic_write(&path, content.as_bytes())?;
        let parent = if history.versions.is_empty() {
            None
        } else {
            Some(history.current)
        };
        history.versions.push(VersionEntry {
            version: next_version,
            content,
            parent,
        });
        history.current = history.versions.len() - 1;
        self.save_history(&history)?;
        let _ = fs::remove_file(&pending_path);
        Ok(next_version)
    }

    /// Install or update a skill from a validated package with an explicit
    /// description, creating a new version entry (rollback remains available).
    pub fn install_skill(
        &mut self,
        name: &str,
        description: &str,
        body: &str,
    ) -> Result<u64, StoreError> {
        validate_skill_name(name)?;
        if body.is_empty() {
            return Err(StoreError::invalid("skill body must not be empty"));
        }
        if body.len() > DEFAULT_SKILL_BODY_MAX_BYTES {
            return Err(StoreError::invalid(format!(
                "skill body is {} bytes, exceeds maximum {} bytes",
                body.len(),
                DEFAULT_SKILL_BODY_MAX_BYTES
            )));
        }
        if description.trim().is_empty() {
            return Err(StoreError::invalid("skill description must not be empty"));
        }
        let existing_path = self.resolve_path_opt(name)?;
        let mut history = match self.load_history(name)? {
            Some(h) => h,
            None => {
                let mut h = SkillHistory {
                    name: name.to_string(),
                    versions: Vec::new(),
                    current: 0,
                };
                if let Some(path) = &existing_path {
                    let content = fs::read_to_string(path)?;
                    h.versions.push(VersionEntry {
                        version: 1,
                        content,
                        parent: None,
                    });
                }
                h
            }
        };
        let content = render_skill_md(name, description.trim(), body);
        if content.len() > DEFAULT_SKILL_BODY_MAX_BYTES + 4096 {
            return Err(StoreError::invalid(
                "rendered skill document exceeds maximum size",
            ));
        }
        let next_version = history.versions.last().map(|v| v.version + 1).unwrap_or(1);
        let path = existing_path.unwrap_or_else(|| self.root.join(name).join("SKILL.md"));
        if let Some(parent) = path.parent() {
            ensure_dir_700(parent)?;
        }
        atomic_write(&path, content.as_bytes())?;
        let parent = if history.versions.is_empty() {
            None
        } else {
            Some(history.current)
        };
        history.versions.push(VersionEntry {
            version: next_version,
            content,
            parent,
        });
        history.current = history.versions.len() - 1;
        self.save_history(&history)?;
        Ok(next_version)
    }

    /// Remove an installed skill's active file and empty skill directory, plus
    /// its version history. Refuses directories that still contain extra files
    /// so unrelated data is never deleted.
    pub fn remove_skill(&mut self, name: &str) -> Result<(), StoreError> {
        validate_skill_name(name)?;
        let path = self.resolve_path(name)?;
        let parent = path
            .parent()
            .ok_or_else(|| StoreError::invalid("skill path has no parent"))?
            .to_path_buf();
        fs::remove_file(&path)?;
        match fs::remove_dir(&parent) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                return Err(StoreError::invalid(format!(
                    "skill directory still contains other files: {}",
                    parent.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let history = self.history_path(name);
        match fs::remove_file(&history) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    /// Roll back a skill to the previous version; returns the restored version.
    pub fn rollback(&mut self, name: &str) -> Result<u64, StoreError> {
        validate_skill_name(name)?;
        let mut history = self
            .load_history(name)?
            .ok_or_else(|| StoreError::invalid(format!("no version history for skill: {name}")))?;
        if history.versions.is_empty() {
            return Err(StoreError::invalid(format!(
                "skill has no previous version to roll back to: {name}"
            )));
        }
        let parent = history
            .versions
            .get(history.current)
            .and_then(|v| v.parent)
            .ok_or_else(|| {
                StoreError::invalid(format!(
                    "skill has no previous version to roll back to: {name}"
                ))
            })?;
        history.current = parent;
        let entry = history.versions[history.current].clone();
        let path = self
            .resolve_path_opt(name)?
            .unwrap_or_else(|| self.root.join(name).join("SKILL.md"));
        if let Some(parent) = path.parent() {
            ensure_dir_700(parent)?;
        }
        atomic_write(&path, entry.content.as_bytes())?;
        self.save_history(&history)?;
        Ok(entry.version)
    }

    fn pending_path(&self, id: &str) -> PathBuf {
        self.state_dir.join("pending").join(format!("{id}.json"))
    }

    fn history_path(&self, name: &str) -> PathBuf {
        self.state_dir.join("history").join(format!("{name}.json"))
    }

    pub(crate) fn load_history(&self, name: &str) -> Result<Option<SkillHistory>, StoreError> {
        let path = self.history_path(name);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(read_json(&path)?))
    }

    fn save_history(&self, history: &SkillHistory) -> Result<(), StoreError> {
        write_json(&self.history_path(&history.name), history)
    }
}
