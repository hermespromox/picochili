//! Telegram inbound media storage: bounded quota-checked `AttachmentStore`
//! persistence plus a confined workspace `inbox/` copy for documents so tools
//! such as `document_read` can read them.

use std::path::{Path, PathBuf};

use pico_store::attachments::{AttachmentMeta, AttachmentStore, MAX_ATTACHMENT_BYTES};
use pico_wire::attach::Attachment;
use pico_wire::email::base64_encode;

use crate::config::Config;
use crate::paths::RuntimePaths;

/// Maximum Telegram-originated attachments retained in the shared store.
pub const MAX_TELEGRAM_ATTACHMENTS: usize = 32;
/// Maximum total bytes across Telegram-originated attachments (32 MiB).
pub const MAX_TELEGRAM_ATTACHMENT_TOTAL_BYTES: usize = 32 * 1024 * 1024;
/// Retention window for Telegram-originated attachments (7 days).
pub const ATTACHMENT_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;

fn attachments_dir(paths: &RuntimePaths) -> PathBuf {
    paths.data_dir.join("attachments")
}

/// Remove attachment blobs/metadata older than the retention window. Returns
/// the number of removed entries.
pub fn prune_expired_attachments(paths: &RuntimePaths, now_unix: u64) -> usize {
    let Ok(store) = AttachmentStore::new(attachments_dir(paths)) else {
        return 0;
    };
    let mut removed = 0usize;
    for meta in store.list() {
        let modified = std::fs::metadata(&meta.path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(now_unix);
        if now_unix.saturating_sub(modified) > ATTACHMENT_RETENTION_SECS
            && store.remove(&meta.id).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Store an inbound Telegram attachment in the content-addressed store after
/// pruning expired entries and enforcing count/total-byte quotas.
pub fn store_inbound_attachment(
    paths: &RuntimePaths,
    bytes: &[u8],
    mime: &str,
    filename: &str,
    now_unix: u64,
) -> Result<AttachmentMeta, String> {
    if bytes.is_empty() {
        return Err("attachment is empty".to_string());
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "attachment exceeds the {} byte cap",
            MAX_ATTACHMENT_BYTES
        ));
    }
    prune_expired_attachments(paths, now_unix);
    let store = AttachmentStore::new(attachments_dir(paths))
        .map_err(|_| "attachment store unavailable".to_string())?;
    let existing = store.list();
    if existing.len() >= MAX_TELEGRAM_ATTACHMENTS {
        return Err("attachment quota reached; remove old attachments first".to_string());
    }
    let total: usize = existing.iter().map(|m| m.size_bytes).sum();
    if total.saturating_add(bytes.len()) > MAX_TELEGRAM_ATTACHMENT_TOTAL_BYTES {
        return Err("attachment storage quota reached".to_string());
    }
    store
        .put(bytes, mime, Some(filename))
        .map_err(|e| format!("attachment could not be stored: {e}"))
}

/// Build a wire-ready attachment for multimodal provider content.
pub fn wire_attachment(meta: &AttachmentMeta, bytes: &[u8]) -> Attachment {
    Attachment {
        id: meta.id.clone(),
        media_type: meta.media_type.clone(),
        data_base64: base64_encode(bytes),
        name: meta.name.clone(),
        size_bytes: meta.size_bytes,
    }
}

fn safe_inbox_name(filename: &str) -> String {
    let base: String = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(96)
        .collect();
    let lower = base.to_ascii_lowercase();
    let secret_like = lower.is_empty()
        || base == "."
        || base == ".."
        || lower == ".env"
        || lower.starts_with(".env.")
        || lower == "id_rsa"
        || lower.starts_with("id_rsa.")
        || lower == "auth.json"
        || lower == ".ssh"
        || lower == ".hermes"
        || lower.ends_with(".pem")
        || lower.ends_with(".key");
    if secret_like {
        "document.bin".to_string()
    } else {
        base
    }
}

/// Write a confined copy of an inbound document under `workspace/inbox/` and
/// return its workspace-relative path. Rejects attachment id traversal, secret
/// names, and symlinked inbox directories/files.
pub fn write_workspace_inbox(
    config: &Config,
    attachment_id: &str,
    filename: &str,
    bytes: &[u8],
) -> Result<String, String> {
    if attachment_id.len() < 16
        || !attachment_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("invalid attachment id".to_string());
    }
    let root = std::fs::canonicalize(&config.workspace)
        .map_err(|_| "workspace is unavailable".to_string())?;
    let inbox = root.join("inbox");
    if let Ok(meta) = std::fs::symlink_metadata(&inbox) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err("workspace inbox is not a safe directory".to_string());
        }
    } else {
        std::fs::create_dir_all(&inbox).map_err(|_| "workspace inbox unavailable".to_string())?;
    }
    let canonical_inbox =
        std::fs::canonicalize(&inbox).map_err(|_| "workspace inbox unavailable".to_string())?;
    if !canonical_inbox.starts_with(&root) {
        return Err("workspace inbox escapes the workspace".to_string());
    }
    let name = format!("{}-{}", &attachment_id[..16], safe_inbox_name(filename));
    let target: PathBuf = canonical_inbox.join(&name);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("inbox target is not a safe regular file".to_string());
        }
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err("document exceeds the attachment cap".to_string());
    }
    pico_store::fsutil::atomic_write(&target, bytes)
        .map_err(|_| "inbox write failed".to_string())?;
    let rel = format!("inbox/{name}");
    if !Path::new(&rel).starts_with("inbox") {
        return Err("inbox path escaped".to_string());
    }
    Ok(rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(temp: &tempfile::TempDir) -> (Config, RuntimePaths) {
        let root = temp.path();
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "{}"

[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77
"#,
            data.display(),
            work.display(),
            key.display(),
            token.display()
        );
        let config = Config::parse_str(&text).unwrap();
        let paths = RuntimePaths::from_config(&config);
        (config, paths)
    }

    #[test]
    fn inbox_copy_is_confined_and_sanitizes_secret_names() {
        let temp = tempfile::tempdir().unwrap();
        let (config, _paths) = config(&temp);
        let id = "a".repeat(64);
        let rel = write_workspace_inbox(&config, &id, "../../report.txt", b"hello").unwrap();
        assert!(rel.starts_with("inbox/"), "{rel}");
        assert!(rel.ends_with("-report.txt"), "{rel}");
        assert_eq!(
            std::fs::read(config.workspace.join(&rel)).unwrap(),
            b"hello"
        );
        let rel_secret = write_workspace_inbox(&config, &id, ".env", b"x").unwrap();
        assert!(rel_secret.ends_with("-document.bin"), "{rel_secret}");
        assert!(write_workspace_inbox(&config, "../escape", "a.txt", b"x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_inbox_is_refused() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let (config, _paths) = config(&temp);
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, config.workspace.join("inbox")).unwrap();
        let err = write_workspace_inbox(&config, &"b".repeat(64), "a.txt", b"x").unwrap_err();
        assert!(err.contains("safe"), "{err}");
    }

    #[test]
    fn store_enforces_quota_and_retention() {
        let temp = tempfile::tempdir().unwrap();
        let (_config, paths) = config(&temp);
        let real_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for i in 0..MAX_TELEGRAM_ATTACHMENTS {
            store_inbound_attachment(
                &paths,
                format!("item-{i}").as_bytes(),
                "text/plain",
                "x.txt",
                real_now,
            )
            .unwrap();
        }
        let err = store_inbound_attachment(&paths, b"overflow", "text/plain", "x.txt", real_now)
            .unwrap_err();
        assert!(err.contains("quota"), "{err}");

        // After the retention window the old entries are pruned and storage works.
        let old_time = std::time::SystemTime::now()
            - std::time::Duration::from_secs(ATTACHMENT_RETENTION_SECS + 60);
        for entry in std::fs::read_dir(paths.data_dir.join("attachments")).unwrap() {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(entry.unwrap().path())
                .unwrap();
            file.set_modified(old_time).unwrap();
        }
        let future = real_now + ATTACHMENT_RETENTION_SECS + 1;
        let meta =
            store_inbound_attachment(&paths, b"fresh", "text/plain", "x.txt", future).unwrap();
        assert_eq!(meta.size_bytes, 5);
    }
}
