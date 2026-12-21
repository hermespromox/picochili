//! Content-addressed attachment store.
//!
//! Files live flat under the store root: the payload at `<id>.bin` and a small
//! metadata sidecar at `<id>.json`, where `id` is the lowercase hex SHA-256 of
//! the payload. Writes use [`crate::fsutil::atomic_write`] (temp file + rename,
//! 0600 permissions) and the root directory is kept at 0700. Ids are strictly
//! validated (64 lowercase hex chars) so no caller-supplied path component can
//! escape the root.

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700};
use crate::record::sha256_hex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// Maximum attachment size: 5 MiB.
pub const MAX_ATTACHMENT_BYTES: usize = 5 * 1024 * 1024;
/// Maximum number of entries returned by [`AttachmentStore::list`].
pub const MAX_ATTACHMENT_LIST: usize = 256;

/// Metadata describing one stored attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentMeta {
    pub id: String,
    pub media_type: String,
    pub name: Option<String>,
    pub size_bytes: usize,
    pub sha256: String,
    pub path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
struct MetaFile {
    media_type: String,
    name: Option<String>,
    size_bytes: usize,
    sha256: String,
}

/// Content-addressed store of binary attachments.
#[derive(Debug, Clone)]
pub struct AttachmentStore {
    root: PathBuf,
}

impl AttachmentStore {
    /// Create a store rooted at `root`, creating it (0700) if needed.
    pub fn new(root: PathBuf) -> Result<Self, StoreError> {
        ensure_dir_700(&root)?;
        Ok(Self { root })
    }

    fn blob_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.bin"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    /// Validate a content id: exactly 64 lowercase hex characters.
    fn validate_id(id: &str) -> Result<(), StoreError> {
        if id.len() != 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(StoreError::invalid(format!(
                "invalid attachment id: {id:?}"
            )));
        }
        Ok(())
    }

    /// Store `bytes` under their SHA-256 id. Rejects empty media types and
    /// payloads larger than [`MAX_ATTACHMENT_BYTES`].
    pub fn put(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> Result<AttachmentMeta, StoreError> {
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(StoreError::invalid(format!(
                "attachment exceeds {} bytes: {}",
                MAX_ATTACHMENT_BYTES,
                bytes.len()
            )));
        }
        if media_type.trim().is_empty() {
            return Err(StoreError::invalid("attachment media_type is empty"));
        }
        ensure_dir_700(&self.root)?;
        let id = sha256_hex(bytes);
        let path = self.blob_path(&id);
        atomic_write(&path, bytes)?;
        let meta = MetaFile {
            media_type: media_type.to_owned(),
            name: name.map(str::to_owned),
            size_bytes: bytes.len(),
            sha256: id.clone(),
        };
        let meta_bytes = serde_json::to_vec(&meta)?;
        atomic_write(&self.meta_path(&id), &meta_bytes)?;
        Ok(AttachmentMeta {
            id: id.clone(),
            media_type: media_type.to_owned(),
            name: name.map(str::to_owned),
            size_bytes: bytes.len(),
            sha256: id,
            path,
        })
    }

    /// Read an attachment's bytes. Bounded to [`MAX_ATTACHMENT_BYTES`].
    pub fn get(&self, id: &str) -> Result<Vec<u8>, StoreError> {
        Self::validate_id(id)?;
        let path = self.blob_path(id);
        let meta = fs::metadata(&path)?;
        if meta.len() > MAX_ATTACHMENT_BYTES as u64 {
            return Err(StoreError::invalid(format!(
                "attachment on disk exceeds {} bytes",
                MAX_ATTACHMENT_BYTES
            )));
        }
        Ok(fs::read(&path)?)
    }

    /// List stored attachments sorted by id, capped at [`MAX_ATTACHMENT_LIST`].
    pub fn list(&self) -> Vec<AttachmentMeta> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(_) => return Vec::new(),
        };
        let mut ids: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if Self::validate_id(stem).is_ok() {
                    ids.push(stem.to_owned());
                }
            }
        }
        ids.sort();
        ids.truncate(MAX_ATTACHMENT_LIST);
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let meta_path = self.meta_path(&id);
            let Ok(bytes) = fs::read(&meta_path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<MetaFile>(&bytes) else {
                continue;
            };
            out.push(AttachmentMeta {
                path: self.blob_path(&id),
                id,
                media_type: meta.media_type,
                name: meta.name,
                size_bytes: meta.size_bytes,
                sha256: meta.sha256,
            });
        }
        out
    }

    /// Remove an attachment (payload and metadata). Missing files are ignored.
    pub fn remove(&self, id: &str) -> Result<(), StoreError> {
        Self::validate_id(id)?;
        match fs::remove_file(self.blob_path(id)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        match fs::remove_file(self.meta_path(id)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, AttachmentStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = AttachmentStore::new(dir.path().join("attach")).expect("store");
        (dir, store)
    }

    #[test]
    fn round_trip_put_get_list_remove() {
        let (_dir, store) = store();
        let data = b"\x89PNG\r\n\x1a\nhello attachment";
        let meta = store.put(data, "image/png", Some("pic.png")).expect("put");
        assert_eq!(meta.id, sha256_hex(data));
        assert_eq!(meta.sha256, meta.id);
        assert_eq!(meta.size_bytes, data.len());
        assert_eq!(meta.media_type, "image/png");
        assert_eq!(meta.name.as_deref(), Some("pic.png"));
        assert!(meta.path.exists());

        assert_eq!(store.get(&meta.id).expect("get"), data);
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, meta.id);
        assert_eq!(listed[0].name.as_deref(), Some("pic.png"));

        store.remove(&meta.id).expect("remove");
        assert!(store.list().is_empty());
        assert!(store.get(&meta.id).is_err());

        // Removing again is a no-op.
        store.remove(&meta.id).expect("remove again");
    }

    #[test]
    fn rejects_oversized_and_accepts_exact_cap() {
        let (_dir, store) = store();
        let too_big = vec![0u8; MAX_ATTACHMENT_BYTES + 1];
        let err = store.put(&too_big, "application/octet-stream", None);
        assert!(matches!(err, Err(StoreError::InvalidInput(_))));
        assert!(store.list().is_empty());

        let exact = vec![7u8; MAX_ATTACHMENT_BYTES];
        let meta = store
            .put(&exact, "application/octet-stream", None)
            .expect("exact cap allowed");
        assert_eq!(meta.size_bytes, MAX_ATTACHMENT_BYTES);
        assert_eq!(
            store.get(&meta.id).expect("get").len(),
            MAX_ATTACHMENT_BYTES
        );
    }

    #[test]
    fn rejects_bad_ids_and_path_traversal() {
        let (_dir, store) = store();
        for bad in [
            "",
            "..",
            "../etc/passwd",
            "/etc/passwd",
            "abc",
            "A".repeat(64).as_str(),
            "z".repeat(64).as_str(),
            &format!("{}extra", "a".repeat(64)),
            &"a".repeat(63),
        ] {
            assert!(store.get(bad).is_err(), "get accepted {bad:?}");
            assert!(store.remove(bad).is_err(), "remove accepted {bad:?}");
        }
    }

    #[test]
    fn rejects_empty_media_type() {
        let (_dir, store) = store();
        assert!(matches!(
            store.put(b"x", "  ", None),
            Err(StoreError::InvalidInput(_))
        ));
    }

    #[test]
    fn list_is_bounded_to_256() {
        let (_dir, store) = store();
        for i in 0..260u32 {
            store
                .put(format!("item-{i}").as_bytes(), "text/plain", None)
                .expect("put");
        }
        assert_eq!(store.list().len(), MAX_ATTACHMENT_LIST);
    }

    #[cfg(unix)]
    #[test]
    fn files_have_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, store) = store();
        let meta = store.put(b"secret", "text/plain", None).expect("put");
        let mode = fs::metadata(&meta.path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let meta_mode = fs::metadata(store.meta_path(&meta.id))
            .expect("sidecar meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(meta_mode, 0o600);
    }
}
