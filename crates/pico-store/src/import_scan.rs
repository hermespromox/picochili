//! Read-only scanner and classifier for Hermes home imports.

use crate::error::StoreError;
use crate::import::{ImportKind, UnsupportedItem, UnsupportedKind};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub(crate) struct ScannedItem {
    pub relative: PathBuf,
    pub source: PathBuf,
    pub approved: Option<ImportKind>,
    pub unsupported: Option<UnsupportedItem>,
}

const CODE_EXTS: &[&str] = &[
    "py", "js", "ts", "mjs", "cjs", "jsx", "tsx", "rb", "php", "pl", "go", "java", "kt", "c", "cc",
    "cpp", "h", "rs", "so", "dll", "dylib", "wasm", "jar", "sh", "bash",
];

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub(crate) fn scan_source(from: &Path) -> Result<Vec<ScannedItem>, StoreError> {
    let mut out = Vec::new();
    walk(from, from, &mut out)?;
    out.sort_by(|a, b| a.relative.cmp(&b.relative));
    Ok(out)
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<ScannedItem>) -> Result<(), StoreError> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .map_err(|_| StoreError::invalid("walked path escaped source root"))?
            .to_path_buf();
        let md = fs::symlink_metadata(&path)?;
        let ft = md.file_type();
        if ft.is_symlink() {
            out.push(ScannedItem {
                relative: relative.clone(),
                source: path,
                approved: None,
                unsupported: Some(UnsupportedItem {
                    relative,
                    kind: UnsupportedKind::Symlink,
                    reason: "symlinks are not followed or imported".into(),
                }),
            });
            continue;
        }
        if ft.is_dir() {
            walk(root, &path, out)?;
            continue;
        }
        if !ft.is_file() {
            out.push(ScannedItem {
                relative: relative.clone(),
                source: path,
                approved: None,
                unsupported: Some(UnsupportedItem {
                    relative,
                    kind: UnsupportedKind::Other,
                    reason: "not a regular file".into(),
                }),
            });
            continue;
        }
        let (approved, unsupported) = classify(&relative, &path, md.permissions().mode());
        out.push(ScannedItem {
            relative,
            source: path,
            approved,
            unsupported,
        });
    }
    Ok(())
}

fn classify(
    relative: &Path,
    path: &Path,
    mode: u32,
) -> (Option<ImportKind>, Option<UnsupportedItem>) {
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let lower = file_name.to_ascii_lowercase();
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let comps: Vec<String> = relative
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    let unsupported = |kind: UnsupportedKind, reason: &str| {
        Some(UnsupportedItem {
            relative: relative.to_path_buf(),
            kind,
            reason: reason.into(),
        })
    };
    if is_credential(&lower, &ext) {
        return (
            None,
            unsupported(
                UnsupportedKind::Credential,
                "credential or secret material is never imported",
            ),
        );
    }
    if comps.first().map(|s| s == "plugins").unwrap_or(false) || CODE_EXTS.contains(&ext.as_str()) {
        return (
            None,
            unsupported(
                UnsupportedKind::PluginCode,
                "plugin code and executable scripts are not imported",
            ),
        );
    }
    if mode & 0o111 != 0 {
        return (
            None,
            unsupported(
                UnsupportedKind::Executable,
                "executable files are not imported",
            ),
        );
    }
    if ext != "md" {
        return (
            None,
            unsupported(
                UnsupportedKind::NonMarkdown,
                "only approved Markdown files are imported",
            ),
        );
    }
    let under_skills = comps.first().map(|s| s == "skills").unwrap_or(false);
    if under_skills {
        let kind = if file_name == "SKILL.md" {
            ImportKind::Skill
        } else {
            ImportKind::SkillReference
        };
        return (Some(kind), None);
    }
    let under_memories = comps.first().map(|s| s == "memories").unwrap_or(false);
    if (lower == "memory.md" || lower == "user.md") && (comps.len() == 1 || under_memories) {
        let kind = if lower == "memory.md" {
            ImportKind::Memory
        } else {
            ImportKind::User
        };
        return (Some(kind), None);
    }
    (
        None,
        unsupported(
            UnsupportedKind::UnapprovedMarkdown,
            "Markdown outside approved memory/skills paths is ignored",
        ),
    )
}

fn is_credential(lower_name: &str, ext: &str) -> bool {
    let exact = [
        ".env",
        "auth.json",
        "credentials.json",
        "secrets.json",
        "tokens.json",
        ".netrc",
        ".npmrc",
        ".pypirc",
        "id_rsa",
        "id_ed25519",
        "api_key",
        "apikey",
        "token",
    ];
    if exact.contains(&lower_name) || lower_name.starts_with(".env.") {
        return true;
    }
    if lower_name.contains("secret")
        || lower_name.contains("credential")
        || lower_name.contains("token")
    {
        return true;
    }
    matches!(
        ext,
        "key" | "pem" | "p12" | "pfx" | "der" | "keystore" | "jks"
    )
}

/// Safely join a relative manifest path onto a directory, rejecting traversal.
pub(crate) fn safe_join(base: &Path, relative: &Path) -> Result<PathBuf, StoreError> {
    if relative.is_absolute() {
        return Err(StoreError::corruption(format!(
            "manifest path must be relative: {}",
            relative.display()
        )));
    }
    for comp in relative.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(StoreError::corruption(format!(
                "unsafe manifest path: {}",
                relative.display()
            )));
        }
    }
    Ok(base.join(relative))
}
