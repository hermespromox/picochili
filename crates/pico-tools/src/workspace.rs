//! Symlink-safe, directory-relative file access confined to a workspace.
//!
//! Safety properties:
//!
//! * Paths are relative to the workspace root; absolute paths, `..` traversal and
//!   NUL bytes are rejected.
//! * Secret-looking paths (`.ssh`, `.env`, `*.pem`, `*.key`, `id_rsa`,
//!   `auth.json`, `.hermes`, `~/.hermes`) are denied before any I/O.
//! * `/dev` and `/proc` targets, symlinks that escape the workspace, and
//!   non-regular files (directories, fifos, sockets, block/char devices) are
//!   denied. Files are opened with `O_NOFOLLOW` and the open handle's
//!   `(dev, ino)` is re-checked against the path after opening to resist races.
//! * File sizes are bounded; reads are bounded to 16 KiB per call.
//! * Writes are create-or-overwrite with a SHA-256 preimage check, written via a
//!   same-directory temporary file, synced and renamed.
//! * `write_file`/`patch_file` callers must additionally obtain a local approval
//!   through [`crate::approval`]; the policy and approval layers are separate
//!   from this module by design.

use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

use crate::schema::sha256_hex;

/// `O_NOFOLLOW` on Linux.
const O_NOFOLLOW: i32 = 0o400000;
/// Default maximum size of a workspace file we will read or write.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 256 * 1024;
/// Default maximum bytes returned by one `read_file` call.
pub const DEFAULT_MAX_READ_BYTES: usize = 16 * 1024;
/// Default maximum number of entries returned by one `list_dir` call.
pub const DEFAULT_MAX_LIST_ENTRIES: usize = 256;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resource limits applied by a [`Workspace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceLimits {
    pub max_file_bytes: u64,
    pub max_read_bytes: usize,
    pub max_list_entries: usize,
}

impl Default for WorkspaceLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
            max_list_entries: DEFAULT_MAX_LIST_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    EmptyPath,
    NotRelative,
    ParentTraversal,
    NulByte,
    SecretPattern(String),
    DevicePath,
    SymlinkEscape,
    SymlinkRefused,
    IsDirectory,
    NotDirectory,
    SpecialFile,
    FileTooLarge {
        size: u64,
        max: u64,
    },
    NotFound,
    PreimageRequired,
    PreimageMissing,
    PreimageMismatch {
        expected: String,
        actual: String,
    },
    TargetExists,
    RaceDetected,
    NotUtf8,
    PatchNoMatch,
    PatchMultipleMatches(usize),
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::EmptyPath => f.write_str("path is empty"),
            PathError::NotRelative => f.write_str("path must be relative to the workspace"),
            PathError::ParentTraversal => f.write_str("path must not contain `..`"),
            PathError::NulByte => f.write_str("path must not contain NUL"),
            PathError::SecretPattern(name) => write!(f, "secret path denied: {name}"),
            PathError::DevicePath => f.write_str("device or proc path denied"),
            PathError::SymlinkEscape => f.write_str("symlink escapes the workspace"),
            PathError::SymlinkRefused => f.write_str("refusing to use a symlink target"),
            PathError::IsDirectory => f.write_str("path is a directory"),
            PathError::NotDirectory => f.write_str("path is not a directory"),
            PathError::SpecialFile => f.write_str("special file denied"),
            PathError::FileTooLarge { size, max } => {
                write!(f, "file is {size} bytes, limit is {max}")
            }
            PathError::NotFound => f.write_str("path not found"),
            PathError::PreimageRequired => {
                f.write_str("create-only write requires the target to be absent")
            }
            PathError::PreimageMissing => {
                f.write_str("preimage digest was supplied but the target does not exist")
            }
            PathError::PreimageMismatch { expected, actual } => write!(
                f,
                "preimage digest mismatch: expected {expected}, actual {actual}"
            ),
            PathError::TargetExists => f.write_str("target already exists"),
            PathError::RaceDetected => f.write_str("target changed while being opened"),
            PathError::NotUtf8 => f.write_str("file is not valid UTF-8"),
            PathError::PatchNoMatch => f.write_str("patch target text not found"),
            PathError::PatchMultipleMatches(count) => {
                write!(f, "patch target text occurs {count} times, expected once")
            }
            PathError::Io { kind, message } => write!(f, "io error ({kind:?}): {message}"),
        }
    }
}

impl std::error::Error for PathError {}

impl From<std::io::Error> for PathError {
    fn from(err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::NotFound {
            PathError::NotFound
        } else {
            PathError::Io {
                kind: err.kind(),
                message: err.to_string(),
            }
        }
    }
}

/// Bounded result of reading a file window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOutput {
    pub data: Vec<u8>,
    pub truncated: bool,
    pub total_len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    pub entries: Vec<DirEntryInfo>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutput {
    pub digest_hex: String,
    pub bytes_written: usize,
}

/// A directory-confined file accessor.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
    limits: WorkspaceLimits,
}

impl Workspace {
    /// Open a workspace root. The root is canonicalized once; it must exist,
    /// be a directory and not live under `/dev` or `/proc`.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, PathError> {
        Self::with_limits(root, WorkspaceLimits::default())
    }

    pub fn with_limits(root: impl AsRef<Path>, limits: WorkspaceLimits) -> Result<Self, PathError> {
        let canonical = fs::canonicalize(root.as_ref())?;
        let meta = fs::symlink_metadata(&canonical)?;
        if !meta.is_dir() {
            return Err(PathError::NotDirectory);
        }
        check_device_prefix(&canonical)?;
        Ok(Self {
            root: canonical,
            limits,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn limits(&self) -> WorkspaceLimits {
        self.limits
    }

    /// Validate and normalize a directory-relative path, applying secret denials.
    fn normalize_relative(rel: &str) -> Result<PathBuf, PathError> {
        if rel.is_empty() {
            return Err(PathError::EmptyPath);
        }
        if rel.contains('\0') {
            return Err(PathError::NulByte);
        }
        if rel.starts_with('/') {
            return Err(PathError::NotRelative);
        }
        let lower_full = rel.to_ascii_lowercase();
        if lower_full.contains("~/.hermes") || lower_full.starts_with("root/.hermes") {
            return Err(PathError::SecretPattern(rel.to_string()));
        }
        let mut clean = PathBuf::new();
        for comp in Path::new(rel).components() {
            match comp {
                Component::Normal(os) => {
                    let name = os.to_str().ok_or(PathError::NotUtf8)?;
                    if is_secret_component(name) {
                        return Err(PathError::SecretPattern(name.to_string()));
                    }
                    clean.push(os);
                }
                Component::CurDir => {}
                Component::ParentDir => return Err(PathError::ParentTraversal),
                Component::RootDir | Component::Prefix(_) => return Err(PathError::NotRelative),
            }
        }
        Ok(clean)
    }

    /// Canonicalize an existing path and confirm it stays inside the workspace.
    fn resolve_existing(&self, rel: &str) -> Result<PathBuf, PathError> {
        let clean = Self::normalize_relative(rel)?;
        let candidate = if clean.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(&clean)
        };
        let canonical = match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Distinguish a dangling symlink from a genuinely missing path.
                if fs::symlink_metadata(&candidate).is_ok() {
                    return Err(PathError::SymlinkEscape);
                }
                return Err(PathError::NotFound);
            }
            Err(err) => return Err(PathError::from(err)),
        };
        if !canonical.starts_with(&self.root) {
            return Err(PathError::SymlinkEscape);
        }
        check_device_prefix(&canonical)?;
        Ok(canonical)
    }

    /// Resolve a write target: the parent must exist inside the workspace and
    /// the final component must not be a symlink.
    fn resolve_write(&self, rel: &str) -> Result<PathBuf, PathError> {
        let clean = Self::normalize_relative(rel)?;
        let file_name = clean.file_name().ok_or(PathError::NotRelative)?;
        let parent_rel = clean.parent().unwrap_or_else(|| Path::new(""));
        let parent_candidate = if parent_rel.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(parent_rel)
        };
        let canonical_parent = match fs::canonicalize(&parent_candidate) {
            Ok(path) => path,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(PathError::NotFound);
            }
            Err(err) => return Err(PathError::from(err)),
        };
        if !canonical_parent.starts_with(&self.root) {
            return Err(PathError::SymlinkEscape);
        }
        check_device_prefix(&canonical_parent)?;
        let parent_meta = fs::symlink_metadata(&canonical_parent)?;
        if !parent_meta.is_dir() {
            return Err(PathError::NotDirectory);
        }
        let final_path = canonical_parent.join(file_name);
        check_device_prefix(&final_path)?;
        match fs::symlink_metadata(&final_path) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    return Err(PathError::SymlinkRefused);
                }
                if ft.is_dir() {
                    return Err(PathError::IsDirectory);
                }
                if !ft.is_file() {
                    return Err(PathError::SpecialFile);
                }
                if meta.len() > self.limits.max_file_bytes {
                    return Err(PathError::FileTooLarge {
                        size: meta.len(),
                        max: self.limits.max_file_bytes,
                    });
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(PathError::from(err)),
        }
        Ok(final_path)
    }

    /// Open a regular file without following a final symlink and re-verify that
    /// the open handle still matches the path (race-resistant check).
    fn open_regular_nofollow(&self, path: &Path) -> Result<(File, Metadata), PathError> {
        let lmeta = fs::symlink_metadata(path)?;
        classify_regular(&lmeta)?;
        if lmeta.len() > self.limits.max_file_bytes {
            return Err(PathError::FileTooLarge {
                size: lmeta.len(),
                max: self.limits.max_file_bytes,
            });
        }
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(O_NOFOLLOW);
        let file = opts.open(path)?;
        let open_meta = file.metadata()?;
        if !open_meta.is_file() {
            return Err(PathError::SpecialFile);
        }
        if open_meta.len() > self.limits.max_file_bytes {
            return Err(PathError::FileTooLarge {
                size: open_meta.len(),
                max: self.limits.max_file_bytes,
            });
        }
        self.verify_open_identity(&file, path)?;
        Ok((file, open_meta))
    }

    /// Post-open identity check: the open handle's `(dev, ino)` must equal the
    /// path's current `lstat`, the path must canonicalize to itself, and it must
    /// still live inside the workspace.
    fn verify_open_identity(&self, file: &File, path: &Path) -> Result<(), PathError> {
        let handle_meta = file.metadata()?;
        let path_meta = fs::symlink_metadata(path)?;
        if handle_meta.dev() != path_meta.dev() || handle_meta.ino() != path_meta.ino() {
            return Err(PathError::RaceDetected);
        }
        let canonical = fs::canonicalize(path)?;
        if canonical != path || !canonical.starts_with(&self.root) {
            return Err(PathError::RaceDetected);
        }
        check_device_prefix(&canonical)?;
        Ok(())
    }

    fn read_all_bounded(&self, file: &mut File) -> Result<Vec<u8>, PathError> {
        let mut buf = Vec::new();
        let cap = self.limits.max_file_bytes;
        let mut limited = file.take(cap.saturating_add(1));
        limited.read_to_end(&mut buf)?;
        if buf.len() as u64 > cap {
            return Err(PathError::FileTooLarge {
                size: buf.len() as u64,
                max: cap,
            });
        }
        Ok(buf)
    }

    /// Read up to `max_bytes` (clamped to the workspace read limit) starting at
    /// `offset`. The whole file is size-checked before reading.
    pub fn read_file(
        &self,
        rel: &str,
        offset: u64,
        max_bytes: usize,
    ) -> Result<ReadOutput, PathError> {
        let path = self.resolve_existing(rel)?;
        let (mut file, meta) = self.open_regular_nofollow(&path)?;
        let total_len = meta.len();
        let limit = max_bytes.min(self.limits.max_read_bytes);
        if limit == 0 {
            return Ok(ReadOutput {
                data: Vec::new(),
                truncated: offset < total_len,
                total_len,
            });
        }
        if offset > 0 {
            file.seek(SeekFrom::Start(offset))?;
        }
        let mut data = Vec::with_capacity(limit.min(4096) + 1);
        let mut chunk = [0u8; 4096];
        while data.len() < limit {
            let want = (limit - data.len()).min(chunk.len());
            let n = file.read(&mut chunk[..want])?;
            if n == 0 {
                break;
            }
            data.extend_from_slice(&chunk[..n]);
        }
        let mut truncated = false;
        if data.len() == limit {
            let mut probe = [0u8; 1];
            if file.read(&mut probe)? > 0 {
                truncated = true;
            }
        }
        if offset.saturating_add(data.len() as u64) < total_len && data.len() == limit {
            truncated = true;
        }
        Ok(ReadOutput {
            data,
            truncated,
            total_len,
        })
    }

    /// Read a file as UTF-8 text.
    pub fn read_text(&self, rel: &str, offset: u64, max_bytes: usize) -> Result<String, PathError> {
        let out = self.read_file(rel, offset, max_bytes)?;
        String::from_utf8(out.data).map_err(|_| PathError::NotUtf8)
    }

    /// List a workspace directory, sorted by name, capped at the requested and
    /// workspace limits. Entry types are taken from `lstat` (symlinks are not
    /// followed).
    pub fn list_dir(&self, rel: &str, limit: usize) -> Result<DirListing, PathError> {
        let path = self.resolve_existing(rel)?;
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_dir() {
            return Err(PathError::NotDirectory);
        }
        let max = limit.min(self.limits.max_list_entries);
        // Collect enough entries to sort deterministically, but bound the scan
        // so an adversarial directory cannot grow memory without limit.
        const SCAN_CAP: usize = 4096;
        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in fs::read_dir(&path)? {
            if entries.len() >= SCAN_CAP {
                truncated = true;
                break;
            }
            let entry = entry?;
            let file_type = entry.file_type()?;
            let kind = if file_type.is_symlink() {
                EntryKind::Symlink
            } else if file_type.is_dir() {
                EntryKind::Dir
            } else if file_type.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push(DirEntryInfo { name, kind });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        if entries.len() > max {
            entries.truncate(max);
            truncated = true;
        }
        Ok(DirListing { entries, truncated })
    }

    /// Write a file with a SHA-256 preimage check.
    ///
    /// `expected_preimage` must be `Some(sha256_hex(current_contents))` to
    /// overwrite an existing file, or `None` to create a new file and refuse
    /// existing targets. Callers must hold a policy grant and a valid local
    /// approval before invoking this.
    pub fn write_file(
        &self,
        rel: &str,
        content: &[u8],
        expected_preimage: Option<&str>,
    ) -> Result<WriteOutput, PathError> {
        if content.len() as u64 > self.limits.max_file_bytes {
            return Err(PathError::FileTooLarge {
                size: content.len() as u64,
                max: self.limits.max_file_bytes,
            });
        }
        let final_path = self.resolve_write(rel)?;
        let current = self.read_existing_opt(&final_path)?;
        check_preimage(&current, expected_preimage)?;

        let parent = final_path.parent().ok_or(PathError::NotRelative)?;
        let temp_path = parent.join(format!(
            ".pico-tools-{}-{}.tmp",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true).custom_flags(O_NOFOLLOW);
        let mut temp = match opts.open(&temp_path) {
            Ok(file) => file,
            Err(err) => return Err(PathError::from(err)),
        };
        let write_result = (|| -> Result<(), PathError> {
            temp.write_all(content)?;
            temp.sync_all()?;
            Ok(())
        })();
        drop(temp);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }

        // Re-check the preimage immediately before the rename to narrow the
        // check-to-replace window. Any change aborts the write.
        let recheck = self
            .read_existing_opt(&final_path)
            .and_then(|current| check_preimage(&current, expected_preimage));
        if let Err(err) = recheck {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&temp_path, &final_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(PathError::from(err));
        }
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(WriteOutput {
            digest_hex: sha256_hex(content),
            bytes_written: content.len(),
        })
    }

    /// Replace exactly one occurrence of `old` with `new`, guarded by the
    /// SHA-256 digest of the current file.
    pub fn patch_file(
        &self,
        rel: &str,
        old: &str,
        new: &str,
        preimage_sha256: &str,
    ) -> Result<WriteOutput, PathError> {
        if old.is_empty() {
            return Err(PathError::PatchNoMatch);
        }
        let path = self.resolve_existing(rel)?;
        let (mut file, _) = self.open_regular_nofollow(&path)?;
        let bytes = self.read_all_bounded(&mut file)?;
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(preimage_sha256) {
            return Err(PathError::PreimageMismatch {
                expected: preimage_sha256.to_ascii_lowercase(),
                actual,
            });
        }
        let text = String::from_utf8(bytes).map_err(|_| PathError::NotUtf8)?;
        let matches = text.matches(old).count();
        match matches {
            0 => return Err(PathError::PatchNoMatch),
            1 => {}
            n => return Err(PathError::PatchMultipleMatches(n)),
        }
        let updated = text.replacen(old, new, 1);
        if updated.len() as u64 > self.limits.max_file_bytes {
            return Err(PathError::FileTooLarge {
                size: updated.len() as u64,
                max: self.limits.max_file_bytes,
            });
        }
        // write_file re-resolves and re-checks the preimage before rename.
        self.write_file(rel, updated.as_bytes(), Some(&actual))
    }

    fn read_existing_opt(&self, final_path: &Path) -> Result<Option<Vec<u8>>, PathError> {
        match fs::symlink_metadata(final_path) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    return Err(PathError::SymlinkRefused);
                }
                if ft.is_dir() {
                    return Err(PathError::IsDirectory);
                }
                if !ft.is_file() {
                    return Err(PathError::SpecialFile);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(PathError::from(err)),
        }
        let (mut file, _) = self.open_regular_nofollow(final_path)?;
        let bytes = self.read_all_bounded(&mut file)?;
        Ok(Some(bytes))
    }
}

fn classify_regular(meta: &Metadata) -> Result<(), PathError> {
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(PathError::SymlinkRefused);
    }
    if ft.is_dir() {
        return Err(PathError::IsDirectory);
    }
    if ft.is_fifo() || ft.is_socket() || ft.is_block_device() || ft.is_char_device() {
        return Err(PathError::SpecialFile);
    }
    if !ft.is_file() {
        return Err(PathError::SpecialFile);
    }
    Ok(())
}

fn check_preimage(current: &Option<Vec<u8>>, expected: Option<&str>) -> Result<(), PathError> {
    match (current, expected) {
        (None, None) => Ok(()),
        (Some(_), None) => Err(PathError::PreimageRequired),
        (None, Some(_)) => Err(PathError::PreimageMissing),
        (Some(bytes), Some(expected)) => {
            let actual = sha256_hex(bytes);
            if actual.eq_ignore_ascii_case(expected) {
                Ok(())
            } else {
                Err(PathError::PreimageMismatch {
                    expected: expected.to_ascii_lowercase(),
                    actual,
                })
            }
        }
    }
}

fn is_secret_component(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == ".ssh"
        || lower == ".hermes"
        || lower == "auth.json"
        || lower == "id_rsa"
        || lower.starts_with("id_rsa.")
        || lower == ".env"
        || lower.starts_with(".env.")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
}

fn check_device_prefix(path: &Path) -> Result<(), PathError> {
    use std::path::Component;
    if let Some(Component::Normal(first)) = path.components().nth(1) {
        if first == "dev" || first == "proc" {
            return Err(PathError::DevicePath);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_identity_detects_swapped_path() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let path = ws.root().join("race.txt");
        fs::write(&path, b"original").unwrap();
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(O_NOFOLLOW);
        let file = opts.open(&path).unwrap();
        // Swap the path for a different inode after opening the handle.
        let replacement = ws.root().join("replacement.txt");
        fs::write(&replacement, b"swapped").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            ws.verify_open_identity(&file, &path),
            Err(PathError::RaceDetected)
        );
    }
}
