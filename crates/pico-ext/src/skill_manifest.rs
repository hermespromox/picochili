//! Minimal versioned skill manifest and local registry index format.
//!
//! Everything is declarative JSON bounded to small sizes; there is no embedded
//! interpreter, plugin VM or mandatory network client. Validation rejects
//! malformed, oversized, traversal and unsafe values before any filesystem
//! write.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Supported manifest/index format version.
pub const MANIFEST_FORMAT_VERSION: u32 = 1;
/// Maximum raw bytes accepted for one manifest JSON document.
pub const MAX_MANIFEST_BYTES: usize = 16 * 1024;
/// Maximum raw bytes accepted for one registry index.
pub const MAX_INDEX_BYTES: usize = 256 * 1024;
/// Maximum entries in one registry index.
pub const MAX_INDEX_ENTRIES: usize = 500;
/// Maximum files in one skill package.
pub const MAX_PACKAGE_FILES: usize = 32;
/// Maximum total bytes of a skill package.
pub const MAX_PACKAGE_BYTES: u64 = 256 * 1024;
/// Maximum SKILL.md bytes accepted by the installer.
pub const MAX_SKILL_MD_BYTES: usize = 32 * 1024;

/// Capabilities a skill may declare. Anything else (interpreters, browser,
/// plugin execution, ...) is rejected for declarative skills.
pub const SUPPORTED_CAPABILITIES: &[&str] = &[
    "skills",
    "workspace",
    "workspace-read",
    "workspace-write",
    "memory",
    "documents",
    "tools",
    "network",
    "git",
];

/// One versioned skill manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillManifest {
    pub manifest_version: u32,
    pub name: String,
    pub version: String,
    /// Relative path of the package directory inside the registry mirror.
    pub source: String,
    /// Lowercase/uppercase hex SHA-256 of the package `SKILL.md` bytes.
    pub sha256: String,
    /// Capability requirements (declarative, checked against supported list).
    #[serde(default)]
    pub requires: Vec<String>,
    /// Optional compatibility range, e.g. `>=0.2.0` or `>=0.2.0 <0.3.0`.
    #[serde(default)]
    pub compatibility: Option<String>,
    /// Human-readable description.
    pub description: String,
}

/// Registry index document (local mirror `index.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillIndex {
    pub index_version: u32,
    pub skills: Vec<SkillManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    TooLarge { size: usize, max: usize },
    InvalidJson(String),
    UnsupportedVersion(u32),
    InvalidName(String),
    InvalidVersion(String),
    InvalidSource(String),
    InvalidChecksum,
    EmptyDescription,
    DescriptionTooLong,
    UnsupportedCapability(String),
    InvalidCompatibility(String),
    Incompatible(String),
    TooManyEntries(usize),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManifestError::TooLarge { size, max } => {
                write!(f, "manifest is {size} bytes, limit is {max}")
            }
            ManifestError::InvalidJson(msg) => write!(f, "invalid manifest JSON: {msg}"),
            ManifestError::UnsupportedVersion(v) => write!(
                f,
                "unsupported manifest/index version {v} (supported: {MANIFEST_FORMAT_VERSION})"
            ),
            ManifestError::InvalidName(name) => write!(f, "invalid skill name: {name:?}"),
            ManifestError::InvalidVersion(v) => write!(f, "invalid skill version: {v:?}"),
            ManifestError::InvalidSource(src) => write!(f, "invalid package source: {src:?}"),
            ManifestError::InvalidChecksum => {
                f.write_str("sha256 must be a 64-character hex digest")
            }
            ManifestError::EmptyDescription => f.write_str("description must not be empty"),
            ManifestError::DescriptionTooLong => f.write_str("description exceeds 512 characters"),
            ManifestError::UnsupportedCapability(cap) => {
                write!(f, "skill requires unsupported capability `{cap}`")
            }
            ManifestError::InvalidCompatibility(raw) => {
                write!(f, "invalid compatibility range: {raw:?}")
            }
            ManifestError::Incompatible(message) => write!(f, "{message}"),
            ManifestError::TooManyEntries(count) => {
                write!(
                    f,
                    "registry index has {count} entries, limit is {MAX_INDEX_ENTRIES}"
                )
            }
        }
    }
}

impl std::error::Error for ManifestError {}

/// Validate a skill name as a single safe path component.
pub fn validate_name(name: &str) -> Result<(), ManifestError> {
    if name.is_empty() || name.len() > 128 {
        return Err(ManifestError::InvalidName(name.to_string()));
    }
    if name == "." || name == ".." || name.starts_with('.') {
        return Err(ManifestError::InvalidName(name.to_string()));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(ManifestError::InvalidName(name.to_string()));
    }
    Ok(())
}

/// Validate a version string (bounded, safe characters).
pub fn validate_version(version: &str) -> Result<(), ManifestError> {
    if version.is_empty() || version.len() > 64 {
        return Err(ManifestError::InvalidVersion(version.to_string()));
    }
    if !version
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | '='))
    {
        return Err(ManifestError::InvalidVersion(version.to_string()));
    }
    Ok(())
}

/// Validate a package source path: relative, no `..`, NUL or scheme/absolute.
pub fn validate_source(source: &str) -> Result<(), ManifestError> {
    if source.is_empty() || source.len() > 256 || source.contains('\0') {
        return Err(ManifestError::InvalidSource(source.to_string()));
    }
    if source.starts_with('/') || source.starts_with('\\') || source.contains(':') {
        return Err(ManifestError::InvalidSource(source.to_string()));
    }
    let path = std::path::Path::new(source);
    for component in path.components() {
        match component {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(ManifestError::InvalidSource(source.to_string()))
            }
        }
    }
    Ok(())
}

/// Validate a manifest's fields (format version, name, version, source,
/// checksum, capabilities and description). Compatibility is checked
/// separately against the running version.
pub fn validate_manifest(manifest: &SkillManifest) -> Result<(), ManifestError> {
    if manifest.manifest_version != MANIFEST_FORMAT_VERSION {
        return Err(ManifestError::UnsupportedVersion(manifest.manifest_version));
    }
    validate_name(&manifest.name)?;
    validate_version(&manifest.version)?;
    validate_source(&manifest.source)?;
    if manifest.sha256.len() != 64 || !manifest.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ManifestError::InvalidChecksum);
    }
    if manifest.description.trim().is_empty() {
        return Err(ManifestError::EmptyDescription);
    }
    if manifest.description.chars().count() > 512 {
        return Err(ManifestError::DescriptionTooLong);
    }
    if let Some(range) = &manifest.compatibility {
        if !matches!(range.trim(), "" | "*") {
            parse_range(range)?;
        }
    }
    for cap in &manifest.requires {
        let normalized = cap.trim();
        if normalized.is_empty()
            || !normalized
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(ManifestError::UnsupportedCapability(cap.clone()));
        }
    }
    Ok(())
}

/// Ensure all required capabilities are in [`SUPPORTED_CAPABILITIES`].
pub fn check_capabilities(requires: &[String]) -> Result<(), ManifestError> {
    for cap in requires {
        let normalized = cap.trim().to_ascii_lowercase();
        if normalized.is_empty()
            || !SUPPORTED_CAPABILITIES
                .iter()
                .any(|supported| *supported == normalized)
        {
            return Err(ManifestError::UnsupportedCapability(cap.clone()));
        }
    }
    Ok(())
}

/// Parse a bounded manifest JSON document.
pub fn parse_manifest(text: &str) -> Result<SkillManifest, ManifestError> {
    if text.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge {
            size: text.len(),
            max: MAX_MANIFEST_BYTES,
        });
    }
    let manifest: SkillManifest =
        serde_json::from_str(text).map_err(|e| ManifestError::InvalidJson(e.to_string()))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Parse a bounded registry index JSON document.
pub fn parse_index(text: &str) -> Result<SkillIndex, ManifestError> {
    if text.len() > MAX_INDEX_BYTES {
        return Err(ManifestError::TooLarge {
            size: text.len(),
            max: MAX_INDEX_BYTES,
        });
    }
    let index: SkillIndex =
        serde_json::from_str(text).map_err(|e| ManifestError::InvalidJson(e.to_string()))?;
    if index.index_version != MANIFEST_FORMAT_VERSION {
        return Err(ManifestError::UnsupportedVersion(index.index_version));
    }
    if index.skills.len() > MAX_INDEX_ENTRIES {
        return Err(ManifestError::TooManyEntries(index.skills.len()));
    }
    for manifest in &index.skills {
        validate_manifest(manifest)?;
    }
    Ok(index)
}

/// Check a compatibility range against a numeric version (`0.2.2`).
pub fn check_compatibility(
    compatibility: Option<&str>,
    current_version: &str,
) -> Result<(), ManifestError> {
    let range = match compatibility.map(str::trim) {
        None | Some("") | Some("*") => return Ok(()),
        Some(range) => range,
    };
    let current = parse_semver(current_version)
        .ok_or_else(|| ManifestError::InvalidCompatibility(current_version.to_string()))?;
    let clauses = parse_range(range)?;
    for (op, wanted) in clauses {
        let ok = match op {
            Op::Ge => current >= wanted,
            Op::Gt => current > wanted,
            Op::Le => current <= wanted,
            Op::Lt => current < wanted,
            Op::Eq => current == wanted,
        };
        if !ok {
            return Err(ManifestError::Incompatible(format!(
                "skill requires PicoChili {range}, running {current_version}"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
}

type Semver = (u64, u64, u64);

fn parse_range(range: &str) -> Result<Vec<(Op, Semver)>, ManifestError> {
    let mut clauses = Vec::new();
    for part in range.split(',').flat_map(str::split_whitespace) {
        if part.is_empty() {
            continue;
        }
        let (op, rest) = if let Some(rest) = part.strip_prefix(">=") {
            (Op::Ge, rest)
        } else if let Some(rest) = part.strip_prefix("<=") {
            (Op::Le, rest)
        } else if let Some(rest) = part.strip_prefix("==") {
            (Op::Eq, rest)
        } else if let Some(rest) = part.strip_prefix('>') {
            (Op::Gt, rest)
        } else if let Some(rest) = part.strip_prefix('<') {
            (Op::Lt, rest)
        } else if let Some(rest) = part.strip_prefix('=') {
            (Op::Eq, rest)
        } else {
            (Op::Eq, part)
        };
        let version = parse_semver(rest)
            .ok_or_else(|| ManifestError::InvalidCompatibility(range.to_string()))?;
        clauses.push((op, version));
    }
    if clauses.is_empty() {
        return Err(ManifestError::InvalidCompatibility(range.to_string()));
    }
    Ok(clauses)
}

fn parse_semver(raw: &str) -> Option<Semver> {
    let raw = raw.trim().split(['-', '+']).next().unwrap_or(raw);
    let mut parts = raw.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Parse a declarative `SKILL.md` document (frontmatter + body) without
/// executing anything. Requires `name` and `description`; returns them with the
/// body text used by the skill store.
pub fn parse_skill_md(text: &str) -> Result<(String, String, String), String> {
    if text.len() > MAX_SKILL_MD_BYTES {
        return Err(format!(
            "SKILL.md is {} bytes, limit is {MAX_SKILL_MD_BYTES}",
            text.len()
        ));
    }
    let mut lines = text.split_inclusive('\n');
    let first = lines
        .next()
        .ok_or_else(|| "SKILL.md is empty".to_string())?;
    if first.trim() != "---" {
        return Err("SKILL.md must start with frontmatter".to_string());
    }
    let mut offset = first.len();
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut closed = false;
    for line in lines {
        offset += line.len();
        let trimmed = line.trim_end_matches(['\n', '\r']).trim();
        if trimmed == "---" {
            closed = true;
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (key, value) = trimmed
            .split_once(':')
            .ok_or_else(|| format!("malformed SKILL.md metadata line: {trimmed:?}"))?;
        let value = value.trim().trim_matches(['"', '\'']).to_string();
        match key.trim() {
            "name" => {
                if name.replace(value).is_some() {
                    return Err("duplicate `name` in SKILL.md".to_string());
                }
            }
            "description" => {
                if description.replace(value).is_some() {
                    return Err("duplicate `description` in SKILL.md".to_string());
                }
            }
            "requires" => {}
            _ => {}
        }
    }
    if !closed {
        return Err("SKILL.md frontmatter is missing its closing `---`".to_string());
    }
    let name = name
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| "SKILL.md missing `name`".to_string())?;
    let description = description
        .filter(|d| !d.trim().is_empty())
        .ok_or_else(|| "SKILL.md missing `description`".to_string())?;
    let body = text.get(offset..).unwrap_or("").to_string();
    if body.trim().is_empty() {
        return Err("SKILL.md body must not be empty".to_string());
    }
    Ok((
        name.trim().to_string(),
        description.trim().to_string(),
        body,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_json(name: &str, version: &str, compat: &str, requires: &[&str]) -> String {
        serde_json::json!({
            "manifest_version": 1,
            "name": name,
            "version": version,
            "source": format!("packages/{name}-{version}"),
            "sha256": "a".repeat(64),
            "requires": requires,
            "compatibility": compat,
            "description": "A small declarative skill"
        })
        .to_string()
    }

    #[test]
    fn validates_manifest_fields_and_bound_limits() {
        let ok = parse_manifest(&manifest_json(
            "disk-check",
            "1.0.0",
            ">=0.2.0",
            &["skills"],
        ))
        .unwrap();
        assert_eq!(ok.name, "disk-check");
        assert!(parse_manifest(&manifest_json("../escape", "1.0.0", "*", &[])).is_err());
        assert!(parse_manifest(&manifest_json("ok", "bad version", "*", &[])).is_err());
        let mut bad_source: serde_json::Value =
            serde_json::from_str(&manifest_json("ok", "1.0.0", "*", &[])).unwrap();
        bad_source["source"] = serde_json::json!("../escape");
        assert!(parse_manifest(&bad_source.to_string()).is_err());
        let mut bad_hash: serde_json::Value =
            serde_json::from_str(&manifest_json("ok", "1.0.0", "*", &[])).unwrap();
        bad_hash["sha256"] = serde_json::json!("nothex");
        assert!(parse_manifest(&bad_hash.to_string()).is_err());
        let mut bad_version: serde_json::Value =
            serde_json::from_str(&manifest_json("ok", "1.0.0", "*", &[])).unwrap();
        bad_version["manifest_version"] = serde_json::json!(2);
        assert!(parse_manifest(&bad_version.to_string()).is_err());
        let oversized = "x".repeat(MAX_MANIFEST_BYTES + 1);
        assert!(matches!(
            parse_manifest(&oversized),
            Err(ManifestError::TooLarge { .. })
        ));
    }

    #[test]
    fn capabilities_and_compatibility_are_checked() {
        let manifest =
            parse_manifest(&manifest_json("ok", "1.0.0", ">=0.2.0 <1.0.0", &["skills"])).unwrap();
        assert!(check_compatibility(manifest.compatibility.as_deref(), "0.2.2").is_ok());
        assert!(check_compatibility(manifest.compatibility.as_deref(), "0.1.0").is_err());
        assert!(check_compatibility(manifest.compatibility.as_deref(), "1.0.0").is_err());
        assert!(check_compatibility(Some("*"), "0.2.2").is_ok());
        assert!(check_compatibility(Some("nonsense"), "0.2.2").is_err());
        let unsupported = manifest_json("ok", "1.0.0", "*", &["python"]);
        assert!(check_capabilities(&["python".to_string()]).is_err());
        assert!(parse_manifest(&unsupported).is_ok());
        assert!(parse_manifest(&manifest_json("ok", "1.0.0", "*", &[""])).is_err());
    }

    #[test]
    fn parses_index_and_skill_markdown() {
        let index = serde_json::json!({
            "index_version": 1,
            "skills": [serde_json::from_str::<serde_json::Value>(
                &manifest_json("disk-check", "1.0.0", "*", &["skills"])
            ).unwrap()]
        })
        .to_string();
        let parsed = parse_index(&index).unwrap();
        assert_eq!(parsed.skills.len(), 1);
        let bad = serde_json::json!({"index_version": 99, "skills": []}).to_string();
        assert!(parse_index(&bad).is_err());

        let skill = "---\nname: disk-check\ndescription: Check disks\n---\n# Disk check\nDo it.\n";
        let (name, description, body) = parse_skill_md(skill).unwrap();
        assert_eq!(name, "disk-check");
        assert_eq!(description, "Check disks");
        assert!(body.contains("Do it."));
        assert!(parse_skill_md("no frontmatter").is_err());
    }
}
