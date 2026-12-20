//! `MEMORY.md` / `USER.md` handling: explicit add/replace/remove with revision
//! checks and atomic, restricted-permission writes.

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Default maximum size of a memory file (8 KiB).
pub const DEFAULT_MEMORY_MAX_BYTES: usize = 8 * 1024;

/// Deterministic content revision: first 8 bytes of SHA-256 as a little-endian u64.
pub fn revision_of(content: &str) -> u64 {
    let digest = Sha256::digest(content.as_bytes());
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(head)
}

/// A single Markdown memory file with revision-checked mutations.
#[derive(Debug, Clone)]
pub struct MemoryFile {
    path: PathBuf,
    content: String,
    max_bytes: usize,
    revision: u64,
}

impl MemoryFile {
    /// Open (or create) a memory file with the default 8 KiB limit.
    pub fn open_default(path: &Path) -> Result<Self, StoreError> {
        Self::open(path, DEFAULT_MEMORY_MAX_BYTES)
    }

    /// Open (or create) a memory file capped at `max_bytes`.
    /// A `max_bytes` of 0 selects the default 8 KiB limit.
    pub fn open(path: &Path, max_bytes: usize) -> Result<Self, StoreError> {
        let max_bytes = if max_bytes == 0 {
            DEFAULT_MEMORY_MAX_BYTES
        } else {
            max_bytes
        };
        let content = if path.exists() {
            let meta = fs::metadata(path)?;
            if !meta.is_file() {
                return Err(StoreError::invalid(format!(
                    "memory path is not a file: {}",
                    path.display()
                )));
            }
            if meta.len() > max_bytes as u64 {
                return Err(StoreError::invalid(format!(
                    "memory file {} is {} bytes, exceeds maximum {} bytes",
                    path.display(),
                    meta.len(),
                    max_bytes
                )));
            }
            let bytes = fs::read(path)?;
            if bytes.len() > max_bytes {
                return Err(StoreError::invalid(format!(
                    "memory file {} exceeds maximum {} bytes",
                    path.display(),
                    max_bytes
                )));
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            String::from_utf8(bytes)
                .map_err(|_| StoreError::invalid("memory file is not valid UTF-8"))?
        } else {
            let parent = parent_dir(path);
            ensure_dir_700(&parent)?;
            atomic_write(path, b"")?;
            String::new()
        };
        let revision = revision_of(&content);
        Ok(Self {
            path: path.to_path_buf(),
            content,
            max_bytes,
            revision,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn len(&self) -> usize {
        self.content.len()
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Append `text` as a new Markdown chunk. Rejects overflow; never truncates.
    pub fn add(&mut self, text: &str, expected_revision: u64) -> Result<u64, StoreError> {
        if text.is_empty() {
            return Err(StoreError::invalid("cannot add empty text to memory"));
        }
        self.check_revision(expected_revision)?;
        let mut next = String::with_capacity(self.content.len() + text.len() + 2);
        next.push_str(&self.content);
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        next.push_str(text);
        if !next.ends_with('\n') {
            next.push('\n');
        }
        self.commit(next)
    }

    /// Replace the first occurrence of `old` with `new`. Rejects overflow
    /// instead of truncating a correction.
    pub fn replace(
        &mut self,
        old: &str,
        new: &str,
        expected_revision: u64,
    ) -> Result<u64, StoreError> {
        if old.is_empty() {
            return Err(StoreError::invalid("cannot replace empty text"));
        }
        self.check_revision(expected_revision)?;
        if !self.content.contains(old) {
            return Err(StoreError::invalid("text to replace not found in memory"));
        }
        let next = self.content.replacen(old, new, 1);
        self.commit(next)
    }

    /// Remove the first occurrence of `old`.
    pub fn remove(&mut self, old: &str, expected_revision: u64) -> Result<u64, StoreError> {
        if old.is_empty() {
            return Err(StoreError::invalid("cannot remove empty text"));
        }
        self.check_revision(expected_revision)?;
        if !self.content.contains(old) {
            return Err(StoreError::invalid("text to remove not found in memory"));
        }
        let next = self.content.replacen(old, "", 1);
        self.commit(next)
    }

    fn check_revision(&self, expected: u64) -> Result<(), StoreError> {
        if expected != self.revision {
            return Err(StoreError::invalid(format!(
                "memory revision conflict: expected {expected}, actual {}",
                self.revision
            )));
        }
        Ok(())
    }

    fn commit(&mut self, next: String) -> Result<u64, StoreError> {
        if next.len() > self.max_bytes {
            return Err(StoreError::invalid(format!(
                "memory update would be {} bytes, exceeds maximum {} bytes",
                next.len(),
                self.max_bytes
            )));
        }
        let parent = parent_dir(&self.path);
        ensure_dir_700(&parent)?;
        atomic_write(&self.path, next.as_bytes())?;
        let revision = revision_of(&next);
        self.content = next;
        self.revision = revision;
        Ok(revision)
    }
}

fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}
