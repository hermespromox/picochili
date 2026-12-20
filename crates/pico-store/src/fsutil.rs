//! Filesystem helpers: restrictive permissions, fsync of files and directories,
//! and atomic same-filesystem replacement.

use crate::error::StoreError;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Create a directory (and parents) owned with mode 0700, and enforce 0700 if it exists.
pub fn ensure_dir_700(path: &Path) -> io::Result<()> {
    if !path.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Open a file for reading.
pub fn open_read(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// Create a new file with mode 0600 (fails if it exists).
pub fn create_file_600(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Open an existing file for appending, enforcing 0600 permissions.
pub fn open_append_600(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .read(true)
        .mode(0o600)
        .open(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Sync a directory entry so creations/renames in it are durable.
pub fn dir_sync(dir: &Path) -> io::Result<()> {
    let f = File::open(dir)?;
    f.sync_all()
}

/// Name of the temporary sibling used for atomic replacement.
fn temp_sibling(path: &Path) -> std::path::PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp-{pid}-{n}"));
    path.with_file_name(name)
}

/// Atomically replace `path` with `bytes`:
/// create same-directory temp file with 0600, write, fsync file, rename over
/// target, then fsync the parent directory.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| StoreError::invalid(format!("path has no parent: {}", path.display())))?;
    let tmp = temp_sibling(path);
    // Ensure no stale temp file blocks creation.
    let _ = fs::remove_file(&tmp);
    let result = (|| -> Result<(), StoreError> {
        let mut f = create_file_600(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        dir_sync(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Read up to `limit` bytes of a file (used for small snapshots/config inputs).
#[allow(dead_code)]
pub fn read_file_capped(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while buf.len() < limit {
        let want = (limit - buf.len()).min(chunk.len());
        let n = f.read(&mut chunk[..want])?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}
