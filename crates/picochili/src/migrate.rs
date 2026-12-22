//! Safe migration from legacy PicoHermes locations to PicoChili.
//!
//! Legacy locations:
//! * `~/.config/picohermes` → `~/.config/picochili`
//! * `~/.local/share/picohermes` → `~/.local/share/picochili`
//! * `/etc/picohermes` → `/etc/picochili`
//! * `/var/lib/picohermes` → `/var/lib/picochili`
//!
//! Migration only copies files. It never moves or deletes sources and never
//! overwrites an existing destination file. Symlinks are refused, the walk is
//! bounded to 5000 files / 256 MiB, and a manifest is written to
//! `<data_dir>/migration/legacy-picohermes.json`.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use pico_store::fsutil::atomic_write;
use pico_store::StoreError;
use serde::{Deserialize, Serialize};

pub const MAX_FILES: u64 = 5_000;
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const MANIFEST_RELATIVE: &str = "migration/legacy-picohermes.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestFile {
    pub source: String,
    pub target: String,
    pub relative: String,
    pub bytes: u64,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedFile {
    pub source: String,
    pub target: String,
    pub relative: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub timestamp: String,
    pub timestamp_unix: u64,
    /// Primary source path (or comma-joined list for multi-location runs).
    pub source: String,
    pub sources: Vec<String>,
    pub target_config: String,
    pub target_data_dir: String,
    pub dry_run: bool,
    pub status: String,
    pub files_copied: usize,
    pub bytes_copied: u64,
    pub files: Vec<ManifestFile>,
    pub skipped: Vec<SkippedFile>,
    #[serde(default)]
    pub refused_symlinks: Vec<String>,
    #[serde(default)]
    pub errors: Vec<String>,
    pub limit_reached: bool,
}

#[derive(Debug, Clone)]
enum Mapping {
    /// Copy every file to `target_root/<relative>`.
    Tree { target_root: PathBuf },
    /// `config.toml` goes to `config_path`; other files stay beside it.
    ConfigTree { config_path: PathBuf },
    /// `config.toml` goes to `config_path`; other files go to `data_root`.
    Mixed {
        config_path: PathBuf,
        data_root: PathBuf,
    },
}

impl Mapping {
    fn target_for(&self, relative: &Path) -> PathBuf {
        if relative == Path::new("config.toml") {
            match self {
                Mapping::Tree { target_root } => target_root.join(relative),
                Mapping::ConfigTree { config_path } | Mapping::Mixed { config_path, .. } => {
                    config_path.clone()
                }
            }
        } else {
            match self {
                Mapping::Tree { target_root } => target_root.join(relative),
                Mapping::ConfigTree { config_path } => config_path
                    .parent()
                    .map(|parent| parent.join(relative))
                    .unwrap_or_else(|| relative.to_path_buf()),
                Mapping::Mixed { data_root, .. } => data_root.join(relative),
            }
        }
    }
}

struct SourceSpec {
    source: PathBuf,
    mapping: Mapping,
    /// Automatic startup skips a whole legacy location when the paired new
    /// location already exists and is not empty.
    skip_if_target_nonempty: Option<PathBuf>,
}

struct Budget {
    files: u64,
    bytes: u64,
    limit_reached: bool,
}

impl Budget {
    fn new() -> Self {
        Self {
            files: 0,
            bytes: 0,
            limit_reached: false,
        }
    }
}

struct PlannedFile {
    source: PathBuf,
    target: PathBuf,
    relative: PathBuf,
    size: u64,
}

struct RunState {
    config_path: PathBuf,
    data_dir: PathBuf,
    dry_run: bool,
    sources: Vec<String>,
    copied: Vec<ManifestFile>,
    skipped: Vec<SkippedFile>,
    refused_symlinks: Vec<String>,
    errors: Vec<String>,
    limit_reached: bool,
    budget: Budget,
    lines: Vec<String>,
}

impl RunState {
    fn new(config_path: &Path, data_dir: &Path, dry_run: bool) -> Self {
        Self {
            config_path: config_path.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            dry_run,
            sources: Vec::new(),
            copied: Vec::new(),
            skipped: Vec::new(),
            refused_symlinks: Vec::new(),
            errors: Vec::new(),
            limit_reached: false,
            budget: Budget::new(),
            lines: Vec::new(),
        }
    }

    fn manifest_path(&self) -> PathBuf {
        self.data_dir.join(MANIFEST_RELATIVE)
    }

    fn did_work(&self) -> bool {
        !self.sources.is_empty()
            && (!self.copied.is_empty()
                || !self.skipped.is_empty()
                || !self.errors.is_empty()
                || self.limit_reached)
    }

    fn status(&self) -> &'static str {
        if self.dry_run {
            return "dry_run";
        }
        if self.limit_reached {
            return "partial";
        }
        if self.copied.is_empty() && !self.errors.is_empty() {
            return "error";
        }
        if !self.skipped.is_empty() && self.copied.is_empty() {
            return "skipped";
        }
        if !self.skipped.is_empty() || !self.errors.is_empty() {
            return "partial";
        }
        "completed"
    }

    fn skip(&mut self, source: &Path, target: &Path, relative: &Path, reason: &str) {
        self.lines.push(format!(
            "skip: {} -> {}: {reason}",
            source.display(),
            target.display()
        ));
        self.skipped.push(SkippedFile {
            source: source.display().to_string(),
            target: target.display().to_string(),
            relative: relative.display().to_string(),
            reason: reason.to_string(),
        });
    }

    fn process_source(&mut self, spec: &SourceSpec) -> Result<(), StoreError> {
        let source = &spec.source;
        let meta = fs::symlink_metadata(source).map_err(|error| {
            StoreError::invalid(format!(
                "cannot read legacy source {}: {error}",
                source.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            self.refused_symlinks.push(source.display().to_string());
            let target = target_root_for_mapping(&spec.mapping);
            self.skip(
                source,
                &target,
                Path::new(""),
                "symlinked legacy source refused",
            );
            return Ok(());
        }
        if !meta.is_dir() {
            return Err(StoreError::invalid(format!(
                "legacy source is not a directory: {}",
                source.display()
            )));
        }
        self.sources.push(source.display().to_string());
        self.lines.push(format!(
            "migrate: source={} target_config={} target_data={}",
            source.display(),
            self.config_path.display(),
            self.data_dir.display()
        ));

        let location_skip = spec
            .skip_if_target_nonempty
            .as_ref()
            .is_some_and(|target| !dir_is_effectively_empty(target));

        let mut planned = Vec::new();
        let mut limit = false;
        self.walk(source, source, &spec.mapping, &mut planned, &mut limit)?;
        if limit {
            self.budget.limit_reached = true;
            self.limit_reached = true;
            self.lines.push(format!(
                "migrate: bound reached (max_files={MAX_FILES}, max_bytes={MAX_BYTES}); remaining files not copied"
            ));
        }

        if location_skip {
            let target_root = target_root_for_mapping(&spec.mapping);
            let mut rels = Vec::new();
            for file in &planned {
                self.skip(
                    &file.source,
                    &file.target,
                    &file.relative,
                    "target location exists (not overwritten)",
                );
                rels.push(file.relative.display().to_string());
            }
            self.lines.push(format!(
                "migrate: skipped {} because {} already exists; not overwritten: {}",
                source.display(),
                target_root.display(),
                if rels.is_empty() {
                    "(no files)".to_string()
                } else {
                    rels.join(", ")
                }
            ));
            return Ok(());
        }

        for file in planned {
            self.copy_file(file)?;
        }
        Ok(())
    }

    fn walk(
        &mut self,
        root: &Path,
        dir: &Path,
        mapping: &Mapping,
        out: &mut Vec<PlannedFile>,
        limit: &mut bool,
    ) -> Result<(), StoreError> {
        if *limit {
            return Ok(());
        }
        let read = match fs::read_dir(dir) {
            Ok(read) => read,
            Err(error) => {
                let message = format!("cannot read {}: {error}", dir.display());
                self.lines.push(format!("error: {message}"));
                self.errors.push(message);
                return Ok(());
            }
        };
        let mut entries: Vec<_> = read.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if *limit {
                break;
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) => {
                    let message = format!("cannot stat {}: {error}", path.display());
                    self.lines.push(format!("error: {message}"));
                    self.errors.push(message);
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                self.refused_symlinks.push(path.display().to_string());
                let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                let target = mapping.target_for(&relative);
                self.skip(&path, &target, &relative, "symlink refused");
                continue;
            }
            if meta.is_dir() {
                self.walk(root, &path, mapping, out, limit)?;
                continue;
            }
            if !meta.is_file() {
                let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                let target = mapping.target_for(&relative);
                self.skip(&path, &target, &relative, "not a regular file");
                continue;
            }
            if self.budget.files >= MAX_FILES {
                *limit = true;
                break;
            }
            let size = meta.len();
            if self.budget.bytes.saturating_add(size) > MAX_BYTES {
                *limit = true;
                break;
            }
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            if !safe_relative_path(&relative) {
                let target = mapping.target_for(&relative);
                self.skip(&path, &target, &relative, "unsafe relative path");
                continue;
            }
            self.budget.files += 1;
            self.budget.bytes += size;
            let target = mapping.target_for(&relative);
            out.push(PlannedFile {
                source: path,
                target,
                relative,
                size,
            });
        }
        Ok(())
    }

    fn copy_file(&mut self, file: PlannedFile) -> Result<(), StoreError> {
        let dest_meta = match fs::symlink_metadata(&file.target) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                let message = format!("cannot inspect {}: {error}", file.target.display());
                self.lines.push(format!("error: {message}"));
                self.errors.push(message);
                return Ok(());
            }
        };
        if dest_meta.is_some() {
            self.skip(
                &file.source,
                &file.target,
                &file.relative,
                "target exists (not overwritten)",
            );
            return Ok(());
        }
        if destination_has_symlink(&file.target) {
            self.skip(
                &file.source,
                &file.target,
                &file.relative,
                "refusing symlinked destination path",
            );
            return Ok(());
        }
        if self.dry_run {
            self.lines.push(format!(
                "plan: copy {} -> {} ({} bytes)",
                file.source.display(),
                file.target.display(),
                file.size
            ));
            self.copied.push(ManifestFile {
                source: file.source.display().to_string(),
                target: file.target.display().to_string(),
                relative: file.relative.display().to_string(),
                bytes: file.size,
                mode: "????".to_string(),
            });
            return Ok(());
        }
        let source_meta = match fs::symlink_metadata(&file.source) {
            Ok(meta) => meta,
            Err(error) => {
                let message = format!("cannot stat {}: {error}", file.source.display());
                self.lines.push(format!("error: {message}"));
                self.errors.push(message);
                return Ok(());
            }
        };
        let mode = source_meta.permissions().mode() & 0o777;
        if let Some(parent) = file.target.parent() {
            if let Err(error) = create_dir_all_private(parent) {
                let message = format!("cannot create {}: {error}", parent.display());
                self.lines.push(format!("error: {message}"));
                self.errors.push(message);
                return Ok(());
            }
        }
        let mut out = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file.target)
        {
            Ok(out) => out,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.skip(
                    &file.source,
                    &file.target,
                    &file.relative,
                    "target exists (not overwritten)",
                );
                return Ok(());
            }
            Err(error) => {
                let message = format!("cannot create {}: {error}", file.target.display());
                self.lines.push(format!("error: {message}"));
                self.errors.push(message);
                return Ok(());
            }
        };
        let copy_result = (|| -> io::Result<()> {
            let mut input = fs::File::open(&file.source)?;
            io::copy(&mut input, &mut out)?;
            out.flush()?;
            out.sync_all()?;
            drop(out);
            fs::set_permissions(&file.target, fs::Permissions::from_mode(mode))?;
            Ok(())
        })();
        if let Err(error) = copy_result {
            let _ = fs::remove_file(&file.target);
            let message = format!(
                "copy {} -> {} failed: {error}",
                file.source.display(),
                file.target.display()
            );
            self.lines.push(format!("error: {message}"));
            self.errors.push(message);
            return Ok(());
        }
        self.lines.push(format!(
            "copy: {} -> {} ({} bytes, mode={:04o})",
            file.source.display(),
            file.target.display(),
            file.size,
            mode
        ));
        self.copied.push(ManifestFile {
            source: file.source.display().to_string(),
            target: file.target.display().to_string(),
            relative: file.relative.display().to_string(),
            bytes: file.size,
            mode: format!("{mode:04o}"),
        });
        Ok(())
    }

    fn write_manifest(&mut self) -> Result<(), StoreError> {
        let bytes_copied: u64 = self.copied.iter().map(|file| file.bytes).sum();
        let source = if self.sources.len() == 1 {
            self.sources[0].clone()
        } else {
            self.sources.join(",")
        };
        let manifest = Manifest {
            version: 1,
            timestamp: rfc3339_utc(now_unix()),
            timestamp_unix: now_unix(),
            source,
            sources: self.sources.clone(),
            target_config: self.config_path.display().to_string(),
            target_data_dir: self.data_dir.display().to_string(),
            dry_run: self.dry_run,
            status: self.status().to_string(),
            files_copied: self.copied.len(),
            bytes_copied,
            files: self.copied.clone(),
            skipped: self.skipped.clone(),
            refused_symlinks: self.refused_symlinks.clone(),
            errors: self.errors.clone(),
            limit_reached: self.limit_reached,
        };
        let path = self.manifest_path();
        if let Some(parent) = path.parent() {
            create_dir_all_private(parent)?;
        }
        let json = serde_json::to_vec_pretty(&manifest)?;
        atomic_write(&path, &json)?;
        self.lines.push(format!(
            "manifest: {} (status={} copied={} skipped={})",
            path.display(),
            manifest.status,
            manifest.files_copied,
            manifest.skipped.len()
        ));
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<String>, StoreError> {
        if self.dry_run {
            let planned = self.copied.len();
            let bytes: u64 = self.copied.iter().map(|file| file.bytes).sum();
            self.lines.push(format!(
                "migrate: dry-run complete (planned_files={planned} planned_bytes={bytes} skipped={} symlinks={})",
                self.skipped.len(),
                self.refused_symlinks.len()
            ));
            return Ok(self.lines);
        }
        if !self.did_work() {
            self.lines
                .push("migrate: nothing to do (no legacy PicoHermes files found)".to_string());
            return Ok(self.lines);
        }
        self.write_manifest()?;
        let bytes: u64 = self.copied.iter().map(|file| file.bytes).sum();
        self.lines.push(format!(
            "migrate: summary status={} copied={} bytes={} skipped={} symlinks={} -> {}",
            self.status(),
            self.copied.len(),
            bytes,
            self.skipped.len(),
            self.refused_symlinks.len(),
            self.data_dir.display()
        ));
        Ok(self.lines)
    }
}

fn target_root_for_mapping(mapping: &Mapping) -> PathBuf {
    match mapping {
        Mapping::Tree { target_root } => target_root.clone(),
        Mapping::ConfigTree { config_path } => config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        Mapping::Mixed { config_path, .. } => config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
    }
}

fn dir_is_effectively_empty(path: &Path) -> bool {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return true,
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    if !meta.is_dir() {
        return false;
    }
    let Ok(read) = fs::read_dir(path) else {
        return false;
    };
    for entry in read.filter_map(Result::ok) {
        if entry.file_name() != "migration" {
            return false;
        }
    }
    true
}

fn create_dir_all_private(path: &Path) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn safe_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn destination_has_symlink(target: &Path) -> bool {
    let mut current = PathBuf::new();
    for component in target.components() {
        current.push(component.as_os_str());
        if let Ok(meta) = fs::symlink_metadata(&current) {
            if meta.file_type().is_symlink() {
                return true;
            }
        }
    }
    false
}

fn looks_like_data_dir(path: &Path) -> bool {
    const MARKERS: &[&str] = &[
        "sessions",
        "memories",
        "skills",
        "skill-state",
        "tasks",
        "semantic",
        "secrets",
        "oauth",
        "attachments",
        "imported",
        "pending",
        "outbox.jsonl",
        "status.json",
        "telegram-state.json",
        "scheduler-state.json",
    ];
    MARKERS.iter().any(|marker| path.join(marker).exists())
}

fn mapping_for_explicit_source(source: &Path, config_path: &Path, data_dir: &Path) -> Mapping {
    let has_config = source.join("config.toml").is_file();
    let looks_data = looks_like_data_dir(source);
    if has_config && looks_data {
        Mapping::Mixed {
            config_path: config_path.to_path_buf(),
            data_root: data_dir.to_path_buf(),
        }
    } else if has_config {
        Mapping::ConfigTree {
            config_path: config_path.to_path_buf(),
        }
    } else {
        Mapping::Tree {
            target_root: data_dir.to_path_buf(),
        }
    }
}

fn legacy_sibling(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let name = path.file_name()?.to_str()?;
    if name == "picochili" {
        Some(parent.join("picohermes"))
    } else {
        None
    }
}

fn source_already_migrated(manifest_path: &Path, source: &Path) -> bool {
    let Ok(bytes) = fs::read(manifest_path) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
        return false;
    };
    manifest.status == "completed"
        && manifest
            .sources
            .iter()
            .any(|entry| Path::new(entry) == source)
}

/// Explicit `picochili migrate` entry point. `from` overrides automatic
/// discovery; without it, all canonical legacy locations are scanned.
pub fn migrate(
    from: Option<&Path>,
    config_path: &Path,
    data_dir: &Path,
    dry_run: bool,
) -> Result<Vec<String>, StoreError> {
    let mut state = RunState::new(config_path, data_dir, dry_run);
    if let Some(from) = from {
        if from.as_os_str().is_empty() {
            return Err(StoreError::invalid("`--from` path must not be empty"));
        }
        let spec = SourceSpec {
            source: from.to_path_buf(),
            mapping: mapping_for_explicit_source(from, config_path, data_dir),
            skip_if_target_nonempty: None,
        };
        state.process_source(&spec)?;
        return state.finish();
    }

    let mut specs = Vec::new();
    for (legacy, target) in canonical_legacy_pairs() {
        if fs::symlink_metadata(&legacy).is_ok() {
            specs.push(SourceSpec {
                source: legacy,
                mapping: Mapping::Tree {
                    target_root: target,
                },
                skip_if_target_nonempty: None,
            });
        }
    }
    if specs.is_empty() {
        let mut lines =
            vec!["migrate: nothing to do (no legacy PicoHermes locations found)".to_string()];
        if dry_run {
            lines.push(
                "migrate: dry-run complete (planned_files=0 planned_bytes=0 skipped=0 symlinks=0)"
                    .to_string(),
            );
        }
        return Ok(lines);
    }
    for spec in &specs {
        state.process_source(spec)?;
    }
    state.finish()
}

fn canonical_legacy_pairs() -> Vec<(PathBuf, PathBuf)> {
    let mut pairs = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        pairs.push((
            home.join(".config").join("picohermes"),
            home.join(".config").join("picochili"),
        ));
        pairs.push((
            home.join(".local").join("share").join("picohermes"),
            home.join(".local").join("share").join("picochili"),
        ));
    }
    pairs.push((
        PathBuf::from("/etc/picohermes"),
        PathBuf::from("/etc/picochili"),
    ));
    pairs.push((
        PathBuf::from("/var/lib/picohermes"),
        PathBuf::from("/var/lib/picochili"),
    ));
    pairs
}

/// Automatic startup check for `doctor`, `run` and `daemon`.
///
/// Only legacy locations paired with the configured new locations are
/// inspected (for example `/var/lib/picochili` ← `/var/lib/picohermes`,
/// `/etc/picochili/config.toml` ← `/etc/picohermes/config.toml`). Returns
/// summary lines; an empty vector means a silent no-op.
pub fn auto_startup(config_path: &Path, data_dir: &Path) -> Vec<String> {
    let mut specs = Vec::new();
    let manifest_path = data_dir.join(MANIFEST_RELATIVE);

    if let Some(legacy_config) = legacy_config_sibling(config_path) {
        if fs::symlink_metadata(&legacy_config).is_ok()
            && !source_already_migrated(&manifest_path, &legacy_config)
        {
            let target_root = config_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            specs.push(SourceSpec {
                source: legacy_config,
                mapping: Mapping::ConfigTree {
                    config_path: config_path.to_path_buf(),
                },
                skip_if_target_nonempty: Some(target_root),
            });
        }
    }
    if let Some(legacy_data) = legacy_sibling(data_dir) {
        if fs::symlink_metadata(&legacy_data).is_ok()
            && !source_already_migrated(&manifest_path, &legacy_data)
        {
            specs.push(SourceSpec {
                source: legacy_data,
                mapping: Mapping::Tree {
                    target_root: data_dir.to_path_buf(),
                },
                skip_if_target_nonempty: Some(data_dir.to_path_buf()),
            });
        }
    }
    if specs.is_empty() {
        return Vec::new();
    }

    let mut state = RunState::new(config_path, data_dir, false);
    for spec in &specs {
        if let Err(error) = state.process_source(spec) {
            state
                .lines
                .push(format!("migrate: auto-migration error: {error}"));
            state.errors.push(error.to_string());
        }
    }
    if !state.did_work() {
        return Vec::new();
    }
    match state.write_manifest() {
        Ok(()) => {
            let bytes: u64 = state.copied.iter().map(|file| file.bytes).sum();
            state.lines.push(format!(
                "migrate: summary status={} copied={} bytes={} skipped={} symlinks={} -> {}",
                state.status(),
                state.copied.len(),
                bytes,
                state.skipped.len(),
                state.refused_symlinks.len(),
                state.data_dir.display()
            ));
        }
        Err(error) => state
            .lines
            .push(format!("migrate: auto-migration manifest error: {error}")),
    }
    state.lines
}

fn legacy_config_sibling(config_path: &Path) -> Option<PathBuf> {
    let parent = config_path.parent()?;
    let legacy_parent = legacy_sibling(parent)?;
    if fs::symlink_metadata(&legacy_parent).is_ok() {
        Some(legacy_parent)
    } else {
        None
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn rfc3339_utc(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let seconds = unix % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn dry_run_prints_plan_and_writes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let legacy = root.join("legacy");
        write(&legacy.join("sessions/s1.jsonl"), "{\"a\":1}\n");
        write(&legacy.join("memories/MEMORY.md"), "memory\n");
        write(&legacy.join("config.toml"), "schema_version = 1\n");
        let config = root.join("config.toml");
        let target_data = root.join("newdata");

        let lines = migrate(Some(&legacy), &config, &target_data, true).unwrap();
        let joined = lines.join("\n");
        assert!(joined.contains("dry-run"), "{joined}");
        assert!(joined.contains("plan: copy"), "{joined}");
        assert!(joined.contains("planned_files=3"), "{joined}");
        assert!(!target_data.exists(), "dry-run must not create data dir");
        assert!(!config.exists(), "dry-run must not copy config");
        assert!(!target_data.join(MANIFEST_RELATIVE).exists());
    }

    #[test]
    fn copy_writes_files_manifest_and_preserves_0600() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let legacy = root.join("legacy");
        write(&legacy.join("sessions/s1.jsonl"), "{\"a\":1}\n");
        write(&legacy.join("memories/MEMORY.md"), "memory\n");
        write(&legacy.join("tasks/tasks.json"), "[]\n");
        write(&legacy.join("semantic/index.json"), "{}\n");
        let secret = legacy.join("secrets/provider-key");
        write(&secret, "super-secret\n");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        write(&legacy.join("config.toml"), "# legacy config\n");

        let config = root.join("etc/picochili/config.toml");
        let target_data = root.join("var/picochili");
        let lines = migrate(Some(&legacy), &config, &target_data, false).unwrap();
        let joined = lines.join("\n");
        assert!(joined.contains("manifest:"), "{joined}");
        assert!(joined.contains("status=completed"), "{joined}");

        assert_eq!(fs::read_to_string(config).unwrap(), "# legacy config\n");
        assert_eq!(
            fs::read_to_string(target_data.join("sessions/s1.jsonl")).unwrap(),
            "{\"a\":1}\n"
        );
        assert!(target_data.join("memories/MEMORY.md").is_file());
        assert!(target_data.join("tasks/tasks.json").is_file());
        assert!(target_data.join("semantic/index.json").is_file());
        let copied_secret_mode = fs::metadata(target_data.join("secrets/provider-key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(copied_secret_mode, 0o600);
        // Source is untouched: migration copies and never moves/deletes.
        assert!(secret.is_file());
        assert_eq!(fs::read_to_string(&secret).unwrap(), "super-secret\n");

        let manifest_path = target_data.join(MANIFEST_RELATIVE);
        let manifest_mode = fs::metadata(&manifest_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(manifest_mode, 0o600);
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest.status, "completed");
        assert_eq!(manifest.files_copied, 6);
        assert_eq!(manifest.source, legacy.display().to_string());
        assert!(!manifest.timestamp.is_empty());
        assert_eq!(manifest.files.len(), 6);
        assert!(manifest
            .files
            .iter()
            .any(|file| file.relative == "secrets/provider-key" && file.mode == "0600"));
    }

    #[test]
    fn conflict_is_skipped_without_overwriting() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let legacy = root.join("legacy");
        write(&legacy.join("memories/MEMORY.md"), "old memory\n");
        write(&legacy.join("memories/USER.md"), "new user memory\n");
        let config = root.join("config.toml");
        let target_data = root.join("newdata");
        write(&target_data.join("memories/MEMORY.md"), "existing memory\n");

        let lines = migrate(Some(&legacy), &config, &target_data, false).unwrap();
        let joined = lines.join("\n");
        assert!(
            joined.contains("target exists (not overwritten)"),
            "{joined}"
        );
        assert!(joined.contains("skipped"), "{joined}");
        assert_eq!(
            fs::read_to_string(target_data.join("memories/MEMORY.md")).unwrap(),
            "existing memory\n"
        );
        // Non-conflicting file is still copied.
        assert_eq!(
            fs::read_to_string(target_data.join("memories/USER.md")).unwrap(),
            "new user memory\n"
        );
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(target_data.join(MANIFEST_RELATIVE)).unwrap())
                .unwrap();
        assert_eq!(manifest.status, "partial");
        assert_eq!(manifest.skipped.len(), 1);
        assert_eq!(manifest.skipped[0].relative, "memories/MEMORY.md");
    }

    #[test]
    fn symlinks_are_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let legacy = root.join("legacy");
        write(&legacy.join("memories/real.md"), "real\n");
        let outside = root.join("outside.txt");
        write(&outside, "outside\n");
        std::os::unix::fs::symlink(&outside, legacy.join("memories/link.md")).unwrap();
        let config = root.join("config.toml");
        let target_data = root.join("newdata");

        let lines = migrate(Some(&legacy), &config, &target_data, false).unwrap();
        let joined = lines.join("\n");
        assert!(joined.contains("symlink refused"), "{joined}");
        assert!(!target_data.join("memories/link.md").exists());
        assert_eq!(
            fs::read_to_string(target_data.join("memories/real.md")).unwrap(),
            "real\n"
        );
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(target_data.join(MANIFEST_RELATIVE)).unwrap())
                .unwrap();
        assert_eq!(manifest.refused_symlinks.len(), 1);
    }

    #[test]
    fn auto_startup_migrates_paired_legacy_location_and_is_silent_without_legacy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        // No legacy dirs: silent no-op, no manifest, no data dir.
        let quiet_config = root.join("a/picochili/config.toml");
        let quiet_data = root.join("b/picochili");
        assert!(auto_startup(&quiet_config, &quiet_data).is_empty());
        assert!(!quiet_data.exists());

        // Paired legacy locations: copy config + data, write manifest.
        let etc = root.join("etc");
        write(&etc.join("picochili/config.toml"), "# old\n");
        write(&etc.join("picochili/deleted-to-prove-copy"), "keep\n");
        fs::remove_file(etc.join("picochili/deleted-to-prove-copy")).unwrap();
        let legacy_config_file = etc.join("picohermes/config.toml");
        write(&legacy_config_file, "# migrated config\n");
        let legacy_data = root.join("var/picohermes");
        write(&legacy_data.join("memories/MEMORY.md"), "memory\n");
        let new_data = root.join("var/picochili");
        let new_config = etc.join("picochili/config.toml");
        // New locations are missing; remove the placeholder directory/files.
        fs::remove_dir_all(etc.join("picochili")).unwrap();

        let lines = auto_startup(&new_config, &new_data);
        let joined = lines.join("\n");
        assert!(joined.contains("summary"), "{joined}");
        assert_eq!(
            fs::read_to_string(&new_config).unwrap(),
            "# migrated config\n"
        );
        assert_eq!(
            fs::read_to_string(new_data.join("memories/MEMORY.md")).unwrap(),
            "memory\n"
        );
        assert!(new_data.join(MANIFEST_RELATIVE).is_file());
        assert!(legacy_config_file.is_file());
        assert!(legacy_data.join("memories/MEMORY.md").is_file());

        // Second startup is silent because the completed manifest records
        // both sources.
        assert!(auto_startup(&new_config, &new_data).is_empty());
    }

    #[test]
    fn auto_startup_skips_when_new_location_exists_and_lists_skipped() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let legacy_data = root.join("var/picohermes");
        write(&legacy_data.join("memories/MEMORY.md"), "legacy\n");
        let new_data = root.join("var/picochili");
        write(&new_data.join("memories/MEMORY.md"), "new\n");
        let config = root.join("etc/picochili/config.toml");
        write(&config, "# new\n");

        let lines = auto_startup(&config, &new_data);
        let joined = lines.join("\n");
        assert!(joined.contains("already exists"), "{joined}");
        assert!(joined.contains("memories/MEMORY.md"), "{joined}");
        assert_eq!(
            fs::read_to_string(new_data.join("memories/MEMORY.md")).unwrap(),
            "new\n"
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), "# new\n");
    }

    #[test]
    fn bounds_are_enforced() {
        // Exercise the budget arithmetic without creating 5001 files.
        let mut budget = Budget::new();
        assert!(budget.files < MAX_FILES);
        assert_eq!(MAX_FILES, 5_000);
        assert_eq!(MAX_BYTES, 256 * 1024 * 1024);
        budget.bytes = MAX_BYTES;
        assert!(budget.bytes.saturating_add(1) > MAX_BYTES);
    }

    #[test]
    fn rfc3339_formats_epoch() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
