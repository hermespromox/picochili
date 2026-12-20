//! Apply and rollback for `ImportPlan`: verified copies, inactive markers and
//! rollback manifest state.

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700};
use crate::import::{ImportKind, ImportPlan, ImportReport};
use crate::import_scan::{safe_join, sha256_hex};
use crate::skill_meta::{read_json, write_json};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

const MANIFEST_FILE: &str = ".pico-import-manifest.json";
const INACTIVE_MARKER: &str = ".inactive";
const MARKER_TEXT: &str = "inactive: imported from Hermes; review before activation\n";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedEntry {
    relative: PathBuf,
    kind: ImportKind,
    sha256: String,
    size: u64,
    created: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedManifest {
    version: u32,
    entries: Vec<PersistedEntry>,
    markers: Vec<PathBuf>,
}

impl ImportPlan {
    /// Apply the plan. Refuses when conflicts exist, verifies every written
    /// file, marks imported skills inactive and writes a rollback manifest.
    pub fn apply(&self) -> Result<ImportReport, StoreError> {
        if !self.conflicts.is_empty() {
            return Err(StoreError::invalid(format!(
                "cannot apply import: {} conflict(s) require resolution",
                self.conflicts.len()
            )));
        }
        if self.dest.exists() && !self.dest.is_dir() {
            return Err(StoreError::invalid(format!(
                "import destination is not a directory: {}",
                self.dest.display()
            )));
        }
        // Verify every source first so a stale plan leaves the destination untouched.
        for entry in &self.manifest {
            let bytes = fs::read(&entry.source)?;
            if bytes.len() as u64 != entry.size || sha256_hex(&bytes) != entry.sha256 {
                return Err(StoreError::invalid(format!(
                    "source changed since plan: {}",
                    entry.relative.display()
                )));
            }
        }
        ensure_dir_700(&self.dest)?;
        let manifest_path = self.dest.join(MANIFEST_FILE);
        let old: PersistedManifest = if manifest_path.exists() {
            read_json(&manifest_path)?
        } else {
            PersistedManifest::default()
        };
        let old_created: HashMap<PathBuf, bool> = old
            .entries
            .iter()
            .map(|e| (e.relative.clone(), e.created))
            .collect();
        let mut markers: BTreeSet<PathBuf> = old.markers.iter().cloned().collect();
        let mut entries = Vec::new();
        let mut copied = 0usize;
        let mut unchanged = 0usize;
        let mut inactive = BTreeSet::new();
        for entry in &self.manifest {
            let bytes = fs::read(&entry.source)?;
            if bytes.len() as u64 != entry.size || sha256_hex(&bytes) != entry.sha256 {
                return Err(StoreError::invalid(format!(
                    "source changed since plan: {}",
                    entry.relative.display()
                )));
            }
            let dest_path = safe_join(&self.dest, &entry.relative)?;
            let mut created = old_created.get(&entry.relative).copied().unwrap_or(false);
            if let Ok(md) = fs::symlink_metadata(&dest_path) {
                if !md.is_file() || md.file_type().is_symlink() {
                    return Err(StoreError::invalid(format!(
                        "destination is not a regular file: {}",
                        entry.relative.display()
                    )));
                }
                let existing = fs::read(&dest_path)?;
                if sha256_hex(&existing) != entry.sha256 {
                    return Err(StoreError::invalid(format!(
                        "destination conflict: {}",
                        entry.relative.display()
                    )));
                }
                unchanged += 1;
            } else {
                if let Some(parent) = dest_path.parent() {
                    ensure_dir_700(parent)?;
                }
                atomic_write(&dest_path, &bytes)?;
                let written = fs::read(&dest_path)?;
                if written.len() != bytes.len() || sha256_hex(&written) != entry.sha256 {
                    return Err(StoreError::invalid(format!(
                        "verification failed after writing {}",
                        entry.relative.display()
                    )));
                }
                copied += 1;
                created = true;
            }
            if entry.kind == ImportKind::Skill {
                let parent_rel = entry.relative.parent().unwrap_or(Path::new(""));
                let marker_rel = parent_rel.join(INACTIVE_MARKER);
                let marker_abs = safe_join(&self.dest, &marker_rel)?;
                if !marker_abs.exists() {
                    atomic_write(&marker_abs, MARKER_TEXT.as_bytes())?;
                    markers.insert(marker_rel);
                } else if old.markers.contains(&marker_rel) {
                    markers.insert(marker_rel);
                }
                let name = entry
                    .relative
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| entry.relative.display().to_string());
                inactive.insert(name);
            }
            entries.push(PersistedEntry {
                relative: entry.relative.clone(),
                kind: entry.kind,
                sha256: entry.sha256.clone(),
                size: entry.size,
                created,
            });
        }
        let persisted = PersistedManifest {
            version: 1,
            entries,
            markers: markers.into_iter().collect(),
        };
        write_json(&manifest_path, &persisted)?;
        Ok(ImportReport {
            manifest: self.manifest.clone(),
            copied,
            unchanged,
            inactive_skills: inactive.into_iter().collect(),
        })
    }

    /// Remove exactly what a previous `apply` created (never pre-existing files).
    pub fn rollback(&self) -> Result<(), StoreError> {
        let manifest_path = self.dest.join(MANIFEST_FILE);
        if !manifest_path.exists() {
            return Ok(());
        }
        let persisted: PersistedManifest = read_json(&manifest_path)?;
        for entry in persisted.entries.iter().filter(|e| e.created) {
            let path = safe_join(&self.dest, &entry.relative)?;
            remove_if_exists(&path)?;
            if let Some(parent) = path.parent() {
                prune_empty_dirs(parent, &self.dest);
            }
        }
        for marker in &persisted.markers {
            let path = safe_join(&self.dest, marker)?;
            remove_if_exists(&path)?;
            if let Some(parent) = path.parent() {
                prune_empty_dirs(parent, &self.dest);
            }
        }
        remove_if_exists(&manifest_path)?;
        Ok(())
    }
}

fn remove_if_exists(path: &Path) -> Result<(), StoreError> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.is_dir() && !md.file_type().is_symlink() => Ok(()),
        Ok(_) => {
            fs::remove_file(path)?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn prune_empty_dirs(start: &Path, stop: &Path) {
    let mut cur = start.to_path_buf();
    while cur != stop && cur.starts_with(stop) {
        if fs::remove_dir(&cur).is_err() {
            break;
        }
        match cur.parent() {
            Some(p) => cur = p.to_path_buf(),
            None => break,
        }
    }
}
