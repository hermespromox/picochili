//! `run --attach PATH` handling: validate image files, persist them in
//! `AttachmentStore` under `data_dir/attachments`, and build the multimodal
//! `UserContent` passed to the provider.

use std::path::{Path, PathBuf};

use pico_store::attachments::{AttachmentStore, MAX_ATTACHMENT_BYTES};
use pico_wire::attach::{Attachment, ContentPart, UserContent};
use pico_wire::email::base64_encode;

/// Maximum number of `--attach` files accepted per run.
pub const MAX_ATTACHMENTS: usize = 3;

/// Map an image file extension to its media type.
pub fn media_type_for_path(path: &Path) -> Option<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// Validate and store each attachment path, returning wire-ready attachments.
pub fn load_attachments(
    attachments_dir: &Path,
    files: &[PathBuf],
) -> Result<Vec<Attachment>, String> {
    if files.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "at most {MAX_ATTACHMENTS} --attach files are allowed (got {})",
            files.len()
        ));
    }
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let store = AttachmentStore::new(attachments_dir.to_path_buf())
        .map_err(|e| format!("cannot open attachment store: {e}"))?;
    let mut out = Vec::with_capacity(files.len());
    for path in files {
        let media_type = media_type_for_path(path).ok_or_else(|| {
            format!(
                "unsupported attachment `{}`: expected PNG, JPEG, WebP or GIF",
                path.display()
            )
        })?;
        let metadata = std::fs::metadata(path)
            .map_err(|e| format!("cannot read attachment `{}`: {e}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!(
                "attachment `{}` is not a regular file",
                path.display()
            ));
        }
        if metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "attachment `{}` is {} bytes, exceeds the {} byte limit",
                path.display(),
                metadata.len(),
                MAX_ATTACHMENT_BYTES
            ));
        }
        let bytes = std::fs::read(path)
            .map_err(|e| format!("cannot read attachment `{}`: {e}", path.display()))?;
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "attachment `{}` exceeds the {} byte limit",
                path.display(),
                MAX_ATTACHMENT_BYTES
            ));
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string);
        let meta = store
            .put(&bytes, media_type, name.as_deref())
            .map_err(|e| format!("cannot store attachment `{}`: {e}", path.display()))?;
        out.push(Attachment {
            id: meta.id,
            media_type: meta.media_type,
            data_base64: base64_encode(&bytes),
            name: meta.name,
            size_bytes: meta.size_bytes,
        });
    }
    Ok(out)
}

/// Build the multimodal user content: prompt text first, then image parts.
pub fn build_user_content(prompt: &str, attachments: &[Attachment]) -> Option<UserContent> {
    if attachments.is_empty() {
        return None;
    }
    let mut parts = vec![ContentPart::Text {
        text: prompt.to_string(),
    }];
    for attachment in attachments {
        parts.push(ContentPart::Image {
            attachment: attachment.clone(),
        });
    }
    Some(UserContent::Parts(parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R',
    ];

    #[test]
    fn media_types_cover_supported_extensions_only() {
        assert_eq!(media_type_for_path(Path::new("a.png")), Some("image/png"));
        assert_eq!(media_type_for_path(Path::new("a.JPG")), Some("image/jpeg"));
        assert_eq!(media_type_for_path(Path::new("a.jpeg")), Some("image/jpeg"));
        assert_eq!(media_type_for_path(Path::new("a.webp")), Some("image/webp"));
        assert_eq!(media_type_for_path(Path::new("a.gif")), Some("image/gif"));
        assert_eq!(media_type_for_path(Path::new("a.txt")), None);
        assert_eq!(media_type_for_path(Path::new("noext")), None);
    }

    #[test]
    fn tiny_png_is_stored_and_user_content_has_text_and_image() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tiny.png");
        std::fs::write(&file, TINY_PNG).unwrap();
        let store_dir = dir.path().join("data").join("attachments");

        let attachments = load_attachments(&store_dir, &[file]).unwrap();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].media_type, "image/png");
        assert_eq!(attachments[0].name.as_deref(), Some("tiny.png"));
        assert_eq!(attachments[0].size_bytes, TINY_PNG.len());
        assert_eq!(attachments[0].data_base64, base64_encode(TINY_PNG));
        assert_eq!(attachments[0].id.len(), 64);

        // Stored in the content-addressed AttachmentStore.
        let store = AttachmentStore::new(store_dir).unwrap();
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, attachments[0].id);
        assert_eq!(store.get(&listed[0].id).unwrap(), TINY_PNG);

        let content = build_user_content("describe this", &attachments).unwrap();
        match content {
            UserContent::Parts(parts) => {
                assert_eq!(parts.len(), 2);
                assert_eq!(
                    parts[0],
                    ContentPart::Text {
                        text: "describe this".to_string()
                    }
                );
                assert!(
                    matches!(&parts[1], ContentPart::Image { attachment } if attachment.id == attachments[0].id)
                );
            }
            other => panic!("unexpected content: {other:?}"),
        }
        assert!(build_user_content("hi", &[]).is_none());
    }

    #[test]
    fn rejects_too_many_unsupported_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("a.png");
        std::fs::write(&png, TINY_PNG).unwrap();
        let store_dir = dir.path().join("attachments");

        let too_many = vec![png.clone(), png.clone(), png.clone(), png.clone()];
        let err = load_attachments(&store_dir, &too_many).unwrap_err();
        assert!(err.contains("at most 3"), "{err}");

        let txt = dir.path().join("a.txt");
        std::fs::write(&txt, b"hello").unwrap();
        let err = load_attachments(&store_dir, &[txt]).unwrap_err();
        assert!(err.contains("unsupported"), "{err}");

        let big = dir.path().join("big.png");
        std::fs::write(&big, vec![0u8; MAX_ATTACHMENT_BYTES + 1]).unwrap();
        let err = load_attachments(&store_dir, &[big]).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");
    }
}
