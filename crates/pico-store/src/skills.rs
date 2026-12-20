//! Disk skill catalog (`<root>/[category/]<skill>/SKILL.md`), on-demand body
//! loading and unsupported dependency reporting. Pending proposals and
//! version history live in `skills_pending.rs`.

use crate::error::StoreError;
use crate::skill_fs::{is_plain_file, read_full_skill, read_metadata, sorted_dirs};
use crate::skill_meta::validate_skill_name;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Maximum active skill body size (32 KiB).
pub const DEFAULT_SKILL_BODY_MAX_BYTES: usize = 32 * 1024;
const UNAVAILABLE_RUNTIMES: &[&str] = &[
    "python", "python3", "node", "nodejs", "ruby", "perl", "php", "java", "deno", "bun", "bash",
    "sh", "shell", "go", "gcc", "clang", "rustc",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillBody {
    pub name: String,
    pub description: String,
    pub body: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSkill {
    pub id: String,
    pub name: String,
    pub diff: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillConflict {
    pub name: String,
    pub paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDependency {
    pub skill: String,
    pub requires: String,
}

/// Disk-backed skill store with version metadata under `state_dir`.
#[derive(Debug, Clone)]
pub struct SkillStore {
    pub(crate) root: PathBuf,
    pub(crate) state_dir: PathBuf,
}

impl SkillStore {
    /// Open a skill root; version metadata lives in `<root>/.pico-skillstore`.
    pub fn open(root: &Path) -> Result<Self, StoreError> {
        let state = root.join(".pico-skillstore");
        Self::open_with_state(root, &state)
    }

    /// Open a skill root with an explicit state directory for pending/history JSON.
    pub fn open_with_state(root: &Path, state_dir: &Path) -> Result<Self, StoreError> {
        if root.exists() && !root.is_dir() {
            return Err(StoreError::invalid(format!(
                "skill root is not a directory: {}",
                root.display()
            )));
        }
        Ok(Self {
            root: root.to_path_buf(),
            state_dir: state_dir.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Paged catalog (0-based page), sorted by skill name; names are unique.
    pub fn catalog(&self, page: usize, page_size: usize) -> Vec<SkillSummary> {
        if page_size == 0 {
            return Vec::new();
        }
        let mut unique: BTreeMap<String, SkillSummary> = BTreeMap::new();
        for file in self.skill_files() {
            if let Ok(parsed) = read_metadata(&file) {
                if unique.contains_key(&parsed.name) {
                    continue;
                }
                let version = self.current_version(&parsed.name).unwrap_or(1);
                unique.insert(
                    parsed.name.clone(),
                    SkillSummary {
                        name: parsed.name,
                        description: parsed.description,
                        path: file,
                        version,
                    },
                );
            }
        }
        let skip = page.saturating_mul(page_size);
        unique.into_values().skip(skip).take(page_size).collect()
    }

    /// Report skill names discovered more than once on disk.
    pub fn conflicts(&self) -> Vec<SkillConflict> {
        let mut by_name: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for file in self.skill_files() {
            if let Ok(parsed) = read_metadata(&file) {
                by_name.entry(parsed.name).or_default().push(file);
            }
        }
        by_name
            .into_iter()
            .filter(|(_, paths)| paths.len() > 1)
            .map(|(name, paths)| SkillConflict { name, paths })
            .collect()
    }

    /// Load a skill body on demand, capped at 32 KiB.
    pub fn load(&self, name: &str) -> Result<SkillBody, StoreError> {
        validate_skill_name(name)?;
        let path = self.resolve_path(name)?;
        let (parsed, body) = read_full_skill(&path, DEFAULT_SKILL_BODY_MAX_BYTES)?;
        Ok(SkillBody {
            name: parsed.name,
            description: parsed.description,
            body,
            path,
        })
    }

    /// Report skills whose `requires:` field names an unavailable runtime.
    pub fn unsupported_dependencies(&self) -> Vec<SkillDependency> {
        let mut out = Vec::new();
        for file in self.skill_files() {
            if let Ok(parsed) = read_metadata(&file) {
                for req in &parsed.requires {
                    if UNAVAILABLE_RUNTIMES
                        .iter()
                        .any(|r| req == r || req.contains(r))
                    {
                        out.push(SkillDependency {
                            skill: parsed.name.clone(),
                            requires: req.clone(),
                        });
                    }
                }
            }
        }
        out
    }

    pub(crate) fn resolve_path(&self, name: &str) -> Result<PathBuf, StoreError> {
        match self.resolve_path_opt(name)? {
            Some(p) => Ok(p),
            None => Err(StoreError::invalid(format!("skill not found: {name}"))),
        }
    }

    pub(crate) fn resolve_path_opt(&self, name: &str) -> Result<Option<PathBuf>, StoreError> {
        let mut matches = Vec::new();
        let mut malformed_for_name: Option<StoreError> = None;
        for file in self.skill_files() {
            match read_metadata(&file) {
                Ok(parsed) => {
                    if parsed.name == name {
                        matches.push(file);
                    }
                }
                Err(e) => {
                    let dir_name = file
                        .parent()
                        .and_then(|p| p.file_name())
                        .map(|s| s.to_string_lossy().to_string());
                    if dir_name.as_deref() == Some(name) && malformed_for_name.is_none() {
                        malformed_for_name = Some(StoreError::corruption(format!(
                            "malformed skill metadata in {}: {e}",
                            file.display()
                        )));
                    }
                }
            }
        }
        match matches.len() {
            0 => {
                if let Some(e) = malformed_for_name {
                    Err(e)
                } else {
                    Ok(None)
                }
            }
            1 => Ok(Some(matches.remove(0))),
            _ => Err(StoreError::invalid(format!(
                "conflicting skill name `{name}` found at: {}",
                matches
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    fn current_version(&self, name: &str) -> Result<u64, StoreError> {
        let Some(h) = self.load_history(name)? else {
            return Ok(1);
        };
        Ok(h.versions.get(h.current).map(|v| v.version).unwrap_or(1))
    }

    pub(crate) fn skill_files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if !self.root.is_dir() {
            return out;
        }
        for (path, _) in sorted_dirs(&self.root) {
            let direct = path.join("SKILL.md");
            if is_plain_file(&direct) {
                out.push(direct);
                continue;
            }
            for (sub, _) in sorted_dirs(&path) {
                let nested = sub.join("SKILL.md");
                if is_plain_file(&nested) {
                    out.push(nested);
                }
            }
        }
        out.sort();
        out
    }
}
