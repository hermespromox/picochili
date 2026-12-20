//! Hermes home import: read-only dry-run plan plus public result types.
//! Applying and rollback live in `import_apply.rs`.

use crate::error::StoreError;
use crate::import_scan::{safe_join, scan_source, sha256_hex};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportKind {
    Memory,
    User,
    Skill,
    SkillReference,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub relative: PathBuf,
    pub source: PathBuf,
    pub dest: PathBuf,
    pub kind: ImportKind,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportConflict {
    pub relative: PathBuf,
    pub source: PathBuf,
    pub dest: PathBuf,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnsupportedKind {
    Credential,
    PluginCode,
    Symlink,
    Executable,
    NonMarkdown,
    UnapprovedMarkdown,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedItem {
    pub relative: PathBuf,
    pub kind: UnsupportedKind,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub manifest: Vec<ManifestEntry>,
    pub copied: usize,
    pub unchanged: usize,
    pub inactive_skills: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ImportPlan {
    pub from: PathBuf,
    pub dest: PathBuf,
    pub manifest: Vec<ManifestEntry>,
    pub conflicts: Vec<ImportConflict>,
    pub unsupported: Vec<UnsupportedItem>,
}

impl ImportPlan {
    /// Read-only dry run: builds the approved manifest, conflict report and
    /// the list of unsupported/ignored items. Performs no writes.
    pub fn plan(from: &Path, dest: &Path) -> Result<ImportPlan, StoreError> {
        if !from.is_dir() {
            return Err(StoreError::invalid(format!(
                "import source is not a directory: {}",
                from.display()
            )));
        }
        if dest.exists() && !dest.is_dir() {
            return Err(StoreError::invalid(format!(
                "import destination is not a directory: {}",
                dest.display()
            )));
        }
        let from_abs = absolutize(from)?;
        let dest_abs = absolutize(dest)?;
        if dest_abs == from_abs || dest_abs.starts_with(&from_abs) {
            return Err(StoreError::invalid(
                "import destination must not be inside the source directory",
            ));
        }
        let mut manifest = Vec::new();
        let mut conflicts = Vec::new();
        let mut unsupported = Vec::new();
        for item in scan_source(from)? {
            if let Some(u) = item.unsupported {
                unsupported.push(u);
                continue;
            }
            let Some(kind) = item.approved else {
                continue;
            };
            let bytes = fs::read(&item.source)?;
            let sha256 = sha256_hex(&bytes);
            let dest_path = safe_join(dest, &item.relative)?;
            if let Ok(md) = fs::symlink_metadata(&dest_path) {
                let reason = if md.file_type().is_symlink() {
                    Some("destination path is a symlink".to_string())
                } else if !md.is_file() {
                    Some("destination path exists and is not a regular file".to_string())
                } else {
                    let existing = fs::read(&dest_path)?;
                    if sha256_hex(&existing) == sha256 {
                        None
                    } else {
                        Some("destination file exists with different content".to_string())
                    }
                };
                if let Some(reason) = reason {
                    conflicts.push(ImportConflict {
                        relative: item.relative.clone(),
                        source: item.source.clone(),
                        dest: dest_path.clone(),
                        reason,
                    });
                }
            }
            manifest.push(ManifestEntry {
                relative: item.relative,
                source: item.source,
                dest: dest_path,
                kind,
                size: bytes.len() as u64,
                sha256,
            });
        }
        manifest.sort_by(|a, b| a.relative.cmp(&b.relative));
        unsupported.sort_by(|a, b| a.relative.cmp(&b.relative));
        Ok(ImportPlan {
            from: from.to_path_buf(),
            dest: dest.to_path_buf(),
            manifest,
            conflicts,
            unsupported,
        })
    }
}

fn absolutize(path: &Path) -> Result<PathBuf, StoreError> {
    if path.exists() {
        return Ok(fs::canonicalize(path)?);
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut suffix = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }
    let mut base = if cur.exists() {
        fs::canonicalize(cur)?
    } else {
        cur.to_path_buf()
    };
    for part in suffix.iter().rev() {
        base.push(part);
    }
    Ok(base)
}
