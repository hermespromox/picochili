//! Filesystem discovery and bounded reading helpers for `SkillStore`.

use crate::error::StoreError;
use crate::skill_meta::{parse_skill, ParsedSkill};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) const METADATA_PROBE_BYTES: usize = 4096;

pub(crate) fn sorted_dirs(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Ok(md) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if md.file_type().is_symlink() || !md.is_dir() {
            continue;
        }
        out.push((entry.path(), name));
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

pub(crate) fn is_plain_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(md) => md.file_type().is_file(),
        Err(_) => false,
    }
}

pub(crate) fn read_metadata(path: &Path) -> Result<ParsedSkill, StoreError> {
    let f = fs::File::open(path)?;
    let mut buf = Vec::new();
    f.take(METADATA_PROBE_BYTES as u64).read_to_end(&mut buf)?;
    let text = String::from_utf8(buf)
        .map_err(|_| StoreError::corruption("skill file is not valid UTF-8"))?;
    let parsed = parse_skill(&text)?;
    Ok(ParsedSkill {
        body: String::new(),
        ..parsed
    })
}

pub(crate) fn read_full_skill(
    path: &Path,
    max_body: usize,
) -> Result<(ParsedSkill, String), StoreError> {
    let limit = max_body + METADATA_PROBE_BYTES + 1;
    let meta = fs::metadata(path)?;
    if meta.len() > limit as u64 {
        return Err(StoreError::invalid(format!(
            "skill file {} is too large ({} bytes)",
            path.display(),
            meta.len()
        )));
    }
    let bytes = fs::read(path)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| StoreError::corruption("skill file is not valid UTF-8"))?;
    let parsed = parse_skill(&text)?;
    if parsed.body.len() > max_body {
        return Err(StoreError::invalid(format!(
            "skill body for `{}` is {} bytes, exceeds maximum {} bytes",
            parsed.name,
            parsed.body.len(),
            max_body
        )));
    }
    let body = parsed.body.clone();
    Ok((parsed, body))
}
