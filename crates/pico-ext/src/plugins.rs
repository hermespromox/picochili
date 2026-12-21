//! Directory-based plugin discovery.
//!
//! Scans `dir/*/plugin.toml`, bounded to 64 plugins and 4 KiB per manifest.
//! Unreadable or invalid manifests are skipped and reported as warnings.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Maximum number of plugins discovered in a single scan.
pub const MAX_PLUGINS: usize = 64;
/// Maximum size in bytes of a single `plugin.toml` manifest.
pub const MAX_MANIFEST_BYTES: usize = 4096;

/// Metadata for one discovered plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    /// One of `hook`, `mcp`, or `skill`.
    pub kind: String,
}

#[derive(Deserialize)]
struct RawPluginManifest {
    name: String,
    version: String,
    description: String,
    #[serde(rename = "type")]
    kind: Option<String>,
}

fn valid_kind(kind: &str) -> bool {
    matches!(kind, "hook" | "mcp" | "skill")
}

fn read_bounded(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("cannot open manifest: {e}"))?;
    let mut bytes = Vec::new();
    file.take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read manifest: {e}"))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"));
    }
    String::from_utf8(bytes).map_err(|_| "manifest is not valid UTF-8".to_string())
}

fn parse_manifest(text: &str) -> Result<PluginInfo, String> {
    let raw: RawPluginManifest =
        toml::from_str(text).map_err(|e| format!("invalid manifest TOML: {e}"))?;
    if raw.name.trim().is_empty() {
        return Err("name must not be empty".to_string());
    }
    if raw.version.trim().is_empty() {
        return Err("version must not be empty".to_string());
    }
    let kind = raw.kind.unwrap_or_else(|| "skill".to_string());
    if !valid_kind(&kind) {
        return Err(format!(
            "invalid plugin type '{kind}' (expected hook, mcp, or skill)"
        ));
    }
    Ok(PluginInfo {
        name: raw.name,
        version: raw.version,
        description: raw.description,
        kind,
    })
}

/// Scan `dir/*/plugin.toml`, returning discovered plugins and warning strings.
pub fn detect_plugins_with_warnings<P: AsRef<Path>>(dir: P) -> (Vec<PluginInfo>, Vec<String>) {
    let dir = dir.as_ref();
    let mut plugins = Vec::new();
    let mut warnings = Vec::new();

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            warnings.push(format!(
                "cannot read plugin directory {}: {err}",
                dir.display()
            ));
            return (plugins, warnings);
        }
    };

    let mut dirs: Vec<_> = entries.filter_map(|entry| entry.ok()).collect();
    dirs.sort_by_key(|entry| entry.file_name());

    for entry in dirs {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest = path.join("plugin.toml");
        if !manifest.is_file() {
            continue;
        }
        if plugins.len() >= MAX_PLUGINS {
            warnings.push(format!(
                "plugin scan stopped at the {MAX_PLUGINS}-plugin limit"
            ));
            break;
        }
        match read_bounded(&manifest).and_then(|text| parse_manifest(&text)) {
            Ok(info) => plugins.push(info),
            Err(err) => warnings.push(format!("{}: {err}", manifest.display())),
        }
    }

    (plugins, warnings)
}

/// Scan `dir/*/plugin.toml`, skipping invalid manifests.
pub fn detect_plugins<P: AsRef<Path>>(dir: P) -> Vec<PluginInfo> {
    detect_plugins_with_warnings(dir).0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, manifest: &str) {
        let plugin_dir = dir.join(name);
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.toml"), manifest).unwrap();
    }

    #[test]
    fn scans_valid_plugins_and_skips_bad_ones() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "alpha",
            "name = \"alpha\"\nversion = \"1.0.0\"\ndescription = \"first\"\ntype = \"hook\"\n",
        );
        write(
            dir.path(),
            "beta",
            "name = \"beta\"\nversion = \"0.2.0\"\ndescription = \"second\"\n",
        );
        write(
            dir.path(),
            "gamma",
            "name = \"gamma\"\nversion = \"2.0.0\"\ndescription = \"mcp server\"\ntype = \"mcp\"\n",
        );
        // Invalid TOML.
        write(dir.path(), "broken", "name = [\n");
        // Missing required fields.
        write(dir.path(), "incomplete", "name = \"only\"\n");
        // Invalid type.
        write(
            dir.path(),
            "weird",
            "name = \"weird\"\nversion = \"1.0.0\"\ndescription = \"x\"\ntype = \"other\"\n",
        );
        // Empty name.
        write(
            dir.path(),
            "empty",
            "name = \"\"\nversion = \"1.0.0\"\ndescription = \"x\"\n",
        );
        // A plain file in the plugin root is ignored.
        std::fs::write(dir.path().join("README.md"), "hi").unwrap();
        // A directory without a manifest is ignored.
        std::fs::create_dir_all(dir.path().join("not-a-plugin")).unwrap();

        let (plugins, warnings) = detect_plugins_with_warnings(dir.path());
        let names: Vec<_> = plugins.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta", "gamma"]);
        assert_eq!(plugins[0].kind, "hook");
        assert_eq!(plugins[1].kind, "skill");
        assert_eq!(plugins[2].kind, "mcp");
        assert_eq!(plugins[0].version, "1.0.0");
        assert_eq!(plugins[0].description, "first");
        assert_eq!(warnings.len(), 4, "warnings: {warnings:?}");
        assert_eq!(detect_plugins(dir.path()).len(), 3);
    }

    #[test]
    fn oversized_manifest_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let padded = format!(
            "name = \"big\"\nversion = \"1\"\ndescription = \"{}\"\n",
            "x".repeat(MAX_MANIFEST_BYTES)
        );
        write(dir.path(), "big", &padded);
        write(
            dir.path(),
            "ok",
            "name = \"ok\"\nversion = \"1\"\ndescription = \"small\"\n",
        );

        let (plugins, warnings) = detect_plugins_with_warnings(dir.path());
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "ok");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("exceeds"));
    }

    #[test]
    fn limits_scan_to_64_plugins() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..70 {
            let name = format!("p{index:02}");
            write(
                dir.path(),
                &name,
                &format!(
                    "name = \"{name}\"\nversion = \"1\"\ndescription = \"d\"\ntype = \"skill\"\n"
                ),
            );
        }
        let (plugins, warnings) = detect_plugins_with_warnings(dir.path());
        assert_eq!(plugins.len(), MAX_PLUGINS);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("64"));
    }

    #[test]
    fn missing_directory_returns_empty_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let (plugins, warnings) = detect_plugins_with_warnings(&missing);
        assert!(plugins.is_empty());
        assert_eq!(warnings.len(), 1);
    }
}
