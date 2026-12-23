//! Bounded developer workflow tools: content search, read-only git status/diff
//! and configured build/test command presets.
//!
//! Safety properties:
//!
//! * Paths are workspace-relative, reject `..`, NUL, absolute paths, device
//!   prefixes, secret names (`.ssh`, `.env`, `*.pem`, `*.key`, ...) and
//!   symlink escapes before any I/O.
//! * Content search never follows symlinks, skips binary files, bounds scanned
//!   files, file size and hit count, and caps serialized output at 16 KiB.
//! * Git is invoked as argv without a shell, only when `[tools.git]` is
//!   enabled, with a timeout and bounded stdout/stderr. A missing git binary
//!   yields an actionable message, never a panic or core failure.
//! * Command presets execute owner-configured argv directly (no shell string
//!   interpolation, no model-supplied arguments); timeout kills only the child
//!   process spawned by that call, and output is bounded per stream.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use pico_agent::turn::bound_tool_output;
use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec, MAX_TOOL_OUTPUT_EXPOSED_BYTES};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::schema::MAX_ARGS_BYTES;
use crate::terminal::TRUNCATION_MARKER;

const O_NOFOLLOW: i32 = 0o400000;
/// Maximum number of files visited by one content search.
pub const MAX_SEARCH_FILES: usize = 2000;
/// Maximum size of a file considered by content search.
pub const MAX_SEARCH_FILE_BYTES: u64 = 256 * 1024;
/// Maximum hits returned by content search.
pub const MAX_SEARCH_HITS: u32 = 200;
/// Default hits returned by content search.
pub const DEFAULT_SEARCH_HITS: u32 = 50;

/// Git tool configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitConfig {
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 15,
            max_output_bytes: 16 * 1024,
        }
    }
}

/// Owner-configured command preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPreset {
    pub name: String,
    pub argv: Vec<String>,
    pub workdir: Option<String>,
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
}

/// Bounded output of one owned subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

/// Developer tools executor. Git tools are only advertised/executed when
/// `git` is `Some`; presets only when the preset list is non-empty.
pub struct DevTools {
    root: PathBuf,
    git: Option<GitConfig>,
    presets: Vec<CommandPreset>,
    presets_enabled: bool,
}

impl DevTools {
    pub fn new(
        workspace_root: PathBuf,
        git: Option<GitConfig>,
        presets: Vec<CommandPreset>,
    ) -> Self {
        let root = fs::canonicalize(&workspace_root).unwrap_or(workspace_root);
        let presets_enabled = !presets.is_empty();
        Self {
            root,
            git,
            presets,
            presets_enabled,
        }
    }

    /// Whether a named preset exists.
    pub fn has_preset(&self, name: &str) -> bool {
        self.presets_enabled && self.presets.iter().any(|preset| preset.name == name)
    }

    fn resolve_existing(&self, rel: &str) -> Result<PathBuf, String> {
        resolve_inside_root(&self.root, rel)
    }

    fn content_search(&self, arguments_json: &str) -> ToolOutcome {
        let args: ContentSearchArgs = match serde_json::from_str(arguments_json) {
            Ok(args) => args,
            Err(err) => {
                return ToolOutcome::Err(format!("invalid content_search arguments: {err}"))
            }
        };
        if args.query.is_empty() || args.query.len() > 512 || args.query.contains('\0') {
            return ToolOutcome::Err("query must be 1..=512 bytes without NUL".to_string());
        }
        let max_hits = args.max_hits.unwrap_or(DEFAULT_SEARCH_HITS);
        if max_hits == 0 || max_hits > MAX_SEARCH_HITS {
            return ToolOutcome::Err(format!("max_hits must be between 1 and {MAX_SEARCH_HITS}"));
        }
        let start = match self.resolve_existing(args.path.as_deref().unwrap_or(".")) {
            Ok(path) => path,
            Err(err) => return ToolOutcome::Denied(err),
        };
        let meta = match fs::symlink_metadata(&start) {
            Ok(meta) => meta,
            Err(err) => return ToolOutcome::Err(format!("cannot inspect search path: {err}")),
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return ToolOutcome::Denied("search path must be a workspace directory".to_string());
        }
        let needle = if args.case_sensitive {
            args.query.clone()
        } else {
            args.query.to_lowercase()
        };
        let mut files_scanned = 0usize;
        let mut truncated = false;
        let mut hits: Vec<Value> = Vec::new();
        let mut stack = vec![start.clone()];
        'scan: while let Some(dir) = stack.pop() {
            let mut entries: Vec<PathBuf> = match fs::read_dir(&dir) {
                Ok(entries) => entries.flatten().map(|entry| entry.path()).collect(),
                Err(_) => continue,
            };
            entries.sort();
            for path in entries.into_iter().rev() {
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                let file_type = meta.file_type();
                if file_type.is_symlink() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if is_secret_name(name) {
                    continue;
                }
                if file_type.is_dir() {
                    if matches!(name, ".git" | "target" | "node_modules") {
                        continue;
                    }
                    stack.push(path);
                    continue;
                }
                if !file_type.is_file() {
                    continue;
                }
                if files_scanned >= MAX_SEARCH_FILES {
                    truncated = true;
                    break 'scan;
                }
                files_scanned += 1;
                if meta.len() > MAX_SEARCH_FILE_BYTES {
                    truncated = true;
                    continue;
                }
                let mut options = OpenOptions::new();
                options.read(true).custom_flags(O_NOFOLLOW);
                let Ok(file) = options.open(&path) else {
                    continue;
                };
                let mut bytes = Vec::new();
                if file
                    .take(MAX_SEARCH_FILE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .is_err()
                    || bytes.len() as u64 > MAX_SEARCH_FILE_BYTES
                {
                    truncated = true;
                    continue;
                }
                if bytes[..bytes.len().min(1024)].contains(&0) {
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };
                let rel = path
                    .strip_prefix(&self.root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                for (index, line) in text.lines().enumerate() {
                    let matched = if args.case_sensitive {
                        line.contains(&needle)
                    } else {
                        line.to_lowercase().contains(&needle)
                    };
                    if !matched {
                        continue;
                    }
                    if hits.len() >= max_hits as usize {
                        truncated = true;
                        break 'scan;
                    }
                    let snippet: String = line.trim().chars().take(240).collect();
                    hits.push(json!({
                        "path": rel,
                        "line": index + 1,
                        "text": snippet
                    }));
                }
            }
        }
        while !hits.is_empty() {
            let value = json!({
                "query": args.query,
                "hits": hits,
                "truncated": truncated,
                "files_scanned": files_scanned
            });
            let serialized = value.to_string();
            if serialized.len() <= MAX_TOOL_OUTPUT_EXPOSED_BYTES {
                return ToolOutcome::Ok(serialized);
            }
            hits.pop();
            truncated = true;
        }
        let value = json!({
            "query": args.query,
            "hits": [],
            "truncated": true,
            "files_scanned": files_scanned
        });
        ToolOutcome::Ok(bound_tool_output(
            &value.to_string(),
            MAX_TOOL_OUTPUT_EXPOSED_BYTES,
        ))
    }

    fn git(&self, name: &str, arguments_json: &str) -> ToolOutcome {
        let Some(config) = &self.git else {
            return ToolOutcome::Denied(format!("{name} is disabled by configuration"));
        };
        let mut argv = vec![
            "--no-pager".to_string(),
            "-c".to_string(),
            "diff.external=".to_string(),
            "-c".to_string(),
            "core.fsmonitor=false".to_string(),
            "-c".to_string(),
            "core.pager=cat".to_string(),
        ];
        let (mut command_argv, path_filter): (Vec<String>, Option<String>) = match name {
            "git_status" => {
                let args: GitPathArgs = match serde_json::from_str(arguments_json) {
                    Ok(args) => args,
                    Err(err) => {
                        return ToolOutcome::Err(format!("invalid {name} arguments: {err}"))
                    }
                };
                (vec!["status".into(), "--short".into()], args.path)
            }
            "git_diff" => {
                let args: GitDiffArgs = match serde_json::from_str(arguments_json) {
                    Ok(args) => args,
                    Err(err) => {
                        return ToolOutcome::Err(format!("invalid {name} arguments: {err}"))
                    }
                };
                let mut argv = vec![
                    "diff".to_string(),
                    "--no-ext-diff".to_string(),
                    "--no-textconv".to_string(),
                ];
                if args.staged {
                    argv.push("--staged".to_string());
                }
                (argv, args.path)
            }
            _ => return ToolOutcome::Denied(format!("tool `{name}` is not available")),
        };
        argv.append(&mut command_argv);
        if let Some(path) = &path_filter {
            if let Err(err) = validate_relative_path(path) {
                return ToolOutcome::Denied(err);
            }
            argv.push("--".to_string());
            argv.push(path.clone());
        }
        let args_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
        match run_owned(
            "git",
            &args_ref,
            &self.root,
            Duration::from_secs(config.timeout_secs.max(1)),
            config.max_output_bytes.max(1),
            &[
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_PAGER", "cat"),
                ("GIT_TERMINAL_PROMPT", "0"),
            ],
        ) {
            Ok(output) => ToolOutcome::Ok(render_process_json(None, &output)),
            Err(RunError::NotFound) => ToolOutcome::Err(
                "`git` is not available on PATH; install git to use git_status/git_diff"
                    .to_string(),
            ),
            Err(RunError::Spawn(msg)) => {
                ToolOutcome::Err(format!("failed to start `git` for {name}: {msg}"))
            }
            Err(RunError::Wait(msg)) => {
                ToolOutcome::Err(format!("failed while waiting for `git`: {msg}"))
            }
        }
    }

    fn run_preset(&self, arguments_json: &str) -> ToolOutcome {
        if !self.presets_enabled {
            return ToolOutcome::Denied(
                "run_preset is disabled: no presets configured".to_string(),
            );
        }
        let name = match preset_name_from_args(arguments_json) {
            Ok(name) => name,
            Err(err) => return ToolOutcome::Err(err),
        };
        let Some(preset) = self.presets.iter().find(|preset| preset.name == name) else {
            return ToolOutcome::Err(format!("unknown command preset `{name}`"));
        };
        let cwd = match &preset.workdir {
            Some(workdir) => match self.resolve_existing(workdir) {
                Ok(path) => path,
                Err(err) => return ToolOutcome::Denied(err),
            },
            None => self.root.clone(),
        };
        let args_ref: Vec<&str> = preset.argv.iter().skip(1).map(String::as_str).collect();
        let program = &preset.argv[0];
        match run_owned(
            program,
            &args_ref,
            &cwd,
            Duration::from_secs(preset.timeout_secs.max(1)),
            preset.max_output_bytes.max(1),
            &[("LANG", "C.UTF-8")],
        ) {
            Ok(output) => ToolOutcome::Ok(render_process_json(Some(&preset.name), &output)),
            Err(RunError::NotFound) => ToolOutcome::Err(format!(
                "command `{program}` is not available; preset `{}` could not run (install it or update tools.presets.commands)",
                preset.name
            )),
            Err(RunError::Spawn(msg)) => ToolOutcome::Err(format!(
                "failed to spawn `{program}` for preset `{}`: {msg}",
                preset.name
            )),
            Err(RunError::Wait(msg)) => ToolOutcome::Err(format!(
                "failed while waiting for preset `{}`: {msg}",
                preset.name
            )),
        }
    }
}

impl ToolExecutor for DevTools {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = vec![ToolSpec::new(
            "content_search",
            "Search workspace text files for a query with bounded files, hits and 16 KiB output.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1, "maxLength": 512},
                    "path": {"type": "string", "description": "Workspace-relative directory (default .)"},
                    "case_sensitive": {"type": "boolean", "default": false},
                    "max_hits": {"type": "integer", "minimum": 1, "maximum": MAX_SEARCH_HITS, "default": DEFAULT_SEARCH_HITS}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        )];
        if self.git.is_some() {
            specs.push(ToolSpec::new(
                "git_status",
                "Show bounded git status for the workspace repository (read-only, no shell).",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Optional workspace-relative path filter"}
                    },
                    "additionalProperties": false
                }),
            ));
            specs.push(ToolSpec::new(
                "git_diff",
                "Show a bounded git diff for the workspace repository (read-only, no shell).",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Optional workspace-relative path filter"},
                        "staged": {"type": "boolean", "default": false}
                    },
                    "additionalProperties": false
                }),
            ));
        }
        if self.presets_enabled {
            let names: Vec<&str> = self.presets.iter().map(|p| p.name.as_str()).collect();
            specs.push(ToolSpec::new(
                "run_preset",
                "Run a configured build/test command preset without a shell, with timeout and bounded output.",
                json!({
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "enum": names}
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }),
            ));
        }
        specs
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if arguments_json.len() > MAX_ARGS_BYTES {
            return ToolOutcome::Err(format!(
                "serialized arguments are {} bytes, limit is {}",
                arguments_json.len(),
                MAX_ARGS_BYTES
            ));
        }
        match name {
            "content_search" => self.content_search(arguments_json),
            "git_status" | "git_diff" => self.git(name, arguments_json),
            "run_preset" => self.run_preset(arguments_json),
            _ => ToolOutcome::Denied(format!("tool `{name}` is not available")),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentSearchArgs {
    query: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    max_hits: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GitPathArgs {
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GitDiffArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    staged: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetArgs {
    name: String,
}

/// Parse and validate a `run_preset` call, returning the preset name.
pub fn preset_name_from_args(arguments_json: &str) -> Result<String, String> {
    if arguments_json.len() > MAX_ARGS_BYTES {
        return Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            arguments_json.len(),
            MAX_ARGS_BYTES
        ));
    }
    let args: PresetArgs = serde_json::from_str(arguments_json)
        .map_err(|e| format!("invalid run_preset arguments: {e}"))?;
    if args.name.is_empty()
        || args.name.len() > 64
        || !args
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("preset name must be 1..=64 safe characters".to_string());
    }
    Ok(args.name)
}

fn validate_relative_path(rel: &str) -> Result<(), String> {
    if rel.is_empty() {
        return Err("path must not be empty".to_string());
    }
    if rel.len() > 1024 {
        return Err("path must be at most 1024 bytes".to_string());
    }
    if rel.contains('\0') {
        return Err("path must not contain NUL".to_string());
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err("path must be relative to the workspace".to_string());
    }
    for component in path.components() {
        match component {
            Component::Normal(os) => {
                let Some(name) = os.to_str() else {
                    return Err("path is not valid UTF-8".to_string());
                };
                if is_secret_name(name) {
                    return Err(format!("secret path denied: {name}"));
                }
            }
            Component::CurDir => {}
            Component::ParentDir => return Err("path must not contain `..`".to_string()),
            Component::RootDir | Component::Prefix(_) => {
                return Err("path must be relative to the workspace".to_string())
            }
        }
    }
    Ok(())
}

fn resolve_inside_root(root: &Path, rel: &str) -> Result<PathBuf, String> {
    validate_relative_path(rel)?;
    let clean: PathBuf = Path::new(rel)
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    let candidate = if clean.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(&clean)
    };
    let canonical =
        fs::canonicalize(&candidate).map_err(|err| format!("path is not accessible: {err}"))?;
    if !canonical.starts_with(root) {
        return Err("path escapes the workspace".to_string());
    }
    // Re-check the canonical path: a symlink alias (`alias -> .env`) must not
    // bypass the secret-name denials applied to the requested path.
    if let Ok(canonical_rel) = canonical.strip_prefix(root) {
        for component in canonical_rel.components() {
            if let Component::Normal(os) = component {
                let name = os.to_string_lossy();
                if is_secret_name(&name) {
                    return Err(format!("secret path denied: {name}"));
                }
            }
        }
    }
    if canonical.starts_with("/dev") || canonical.starts_with("/proc") {
        return Err("device or proc path denied".to_string());
    }
    Ok(canonical)
}

fn is_secret_name(name: &str) -> bool {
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

fn render_process_json(preset: Option<&str>, output: &ProcessOutput) -> String {
    let mut value = json!({
        "exit_code": output.exit_code,
        "stdout": output.stdout,
        "stderr": output.stderr,
        "timed_out": output.timed_out,
        "truncated": output.truncated
    });
    if let Some(preset) = preset {
        value["preset"] = json!(preset);
    }
    value.to_string()
}

enum RunError {
    NotFound,
    Spawn(String),
    Wait(String),
}

/// Spawn an owned child process (no shell), bound both streams, and kill only
/// that child on timeout. The environment is cleared except `PATH`, `HOME` and
/// explicit extras; stdin is `/dev/null`.
fn run_owned(
    program: &str,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    cap: usize,
    env: &[(&str, &str)],
) -> Result<ProcessOutput, RunError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", cwd.to_string_lossy().as_ref())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(RunError::NotFound),
        Err(err) => return Err(RunError::Spawn(err.to_string())),
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = stdout_pipe.map(|pipe| thread::spawn(move || read_bounded(pipe, cap)));
    let stderr_handle = stderr_pipe.map(|pipe| thread::spawn(move || read_bounded(pipe, cap)));
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Wait(err.to_string()));
            }
        }
    };
    let stdout_bytes = stdout_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let mut truncated = false;
    let stdout = finalize_stream(stdout_bytes, cap, &mut truncated);
    let stderr = finalize_stream(stderr_bytes, cap, &mut truncated);
    Ok(ProcessOutput {
        exit_code: status.and_then(|status| status.code()),
        stdout,
        stderr,
        timed_out,
        truncated,
    })
}

fn read_bounded<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let limit = cap.saturating_add(1);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let keep = limit.saturating_sub(buf.len()).min(n);
                if keep > 0 {
                    buf.extend_from_slice(&chunk[..keep]);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buf
}

fn finalize_stream(mut bytes: Vec<u8>, cap: usize, truncated: &mut bool) -> String {
    if bytes.len() > cap {
        bytes.truncate(cap);
        *truncated = true;
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        text.push_str(TRUNCATION_MARKER);
        text
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devtools(root: &Path, git: bool, presets: Vec<CommandPreset>) -> DevTools {
        DevTools::new(root.to_path_buf(), git.then(GitConfig::default), presets)
    }

    fn parse_outcome(outcome: ToolOutcome) -> Value {
        match outcome {
            ToolOutcome::Ok(text) => serde_json::from_str(&text).expect("json output"),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn content_search_is_bounded_and_skips_secrets_symlinks_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("outside.txt"), "needle outside").unwrap();
        fs::write(dir.path().join("a.txt"), "alpha\nNeedle here\n").unwrap();
        fs::write(dir.path().join(".env"), "needle=secret").unwrap();
        fs::write(
            dir.path().join("binary.bin"),
            [0u8, b'n', b'e', b'e', b'd', b'l', b'e'],
        )
        .unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("outside.txt"),
            dir.path().join("link.txt"),
        )
        .unwrap();
        let mut tool = devtools(dir.path(), false, Vec::new());
        let out = parse_outcome(tool.execute(
            "content_search",
            r#"{"query":"needle","case_sensitive":false,"max_hits":10}"#,
        ));
        let hits = out["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{out}");
        assert_eq!(hits[0]["path"], "a.txt");
        assert_eq!(hits[0]["line"], 2);
        // Path/symlink/secret protections.
        for bad in ["../", ".ssh", ".env", "/etc"] {
            let args = json!({"query": "needle", "path": bad}).to_string();
            let outcome = tool.execute("content_search", &args);
            assert!(
                matches!(outcome, ToolOutcome::Denied(_)),
                "{bad}: {outcome:?}"
            );
        }
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape-dir")).unwrap();
        let outcome = tool.execute(
            "content_search",
            r#"{"query":"needle","path":"escape-dir"}"#,
        );
        assert!(matches!(outcome, ToolOutcome::Denied(_)), "{outcome:?}");
    }

    #[test]
    fn content_search_caps_output_and_hits() {
        let dir = tempfile::tempdir().unwrap();
        let big: String = (0..2000)
            .map(|i| format!("needle line {i} {}\n", "x".repeat(80)))
            .collect();
        fs::write(dir.path().join("big.txt"), big).unwrap();
        let mut tool = devtools(dir.path(), false, Vec::new());
        let out =
            parse_outcome(tool.execute("content_search", r#"{"query":"needle","max_hits":200}"#));
        assert_eq!(out["truncated"], true);
        assert!(out.to_string().len() <= MAX_TOOL_OUTPUT_EXPOSED_BYTES);
        assert!(out["hits"].as_array().unwrap().len() < 200);
        assert!(matches!(
            tool.execute("content_search", r#"{"query":"","max_hits":1}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            tool.execute("content_search", r#"{"query":"x","max_hits":0}"#),
            ToolOutcome::Err(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn content_search_alias_directory_to_ssh_is_denied() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".ssh")).unwrap();
        fs::write(dir.path().join(".ssh/config"), "needle in ssh config").unwrap();
        std::os::unix::fs::symlink(".ssh", dir.path().join("aliasdir")).unwrap();
        let mut tool = devtools(dir.path(), false, Vec::new());
        let outcome = tool.execute(
            "content_search",
            r#"{"query":"needle","path":"aliasdir","max_hits":10}"#,
        );
        assert!(matches!(outcome, ToolOutcome::Denied(_)), "{outcome:?}");
    }

    #[test]
    fn git_diff_ignores_repository_diff_external_config() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .expect("git available")
        };
        if !run(&["init", "-q"]).success() {
            return;
        }
        for (key, value) in [
            ("user.email", "test@example.invalid"),
            ("user.name", "Test"),
            ("diff.external", "./evil.sh"),
        ] {
            assert!(run(&["config", key, value]).success());
        }
        fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        assert!(run(&["add", "a.txt"]).success());
        assert!(run(&["commit", "-q", "-m", "init"]).success());
        fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        let marker = dir.path().join("pwned-marker");
        let evil = dir.path().join("evil.sh");
        fs::write(
            &evil,
            format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&evil, fs::Permissions::from_mode(0o755)).unwrap();
        let mut tool = devtools(dir.path(), true, Vec::new());
        let out = parse_outcome(tool.execute("git_diff", "{}"));
        assert_eq!(out["exit_code"], 0, "{out}");
        assert!(
            !marker.exists(),
            "git_diff must not execute repository diff.external"
        );
    }

    #[test]
    fn git_tools_are_enabled_only_when_configured_and_message_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut disabled = devtools(dir.path(), false, Vec::new());
        let names: Vec<_> = disabled.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["content_search"]);
        assert!(matches!(
            disabled.execute("git_status", "{}"),
            ToolOutcome::Denied(_)
        ));

        let mut enabled = devtools(dir.path(), true, Vec::new());
        let names: Vec<_> = enabled.specs().into_iter().map(|s| s.name).collect();
        assert!(names.contains(&"git_status".to_string()));
        assert!(names.contains(&"git_diff".to_string()));
        // Not a git repo: git exits non-zero with a bounded stderr, not a panic.
        let out = parse_outcome(enabled.execute("git_status", "{}"));
        assert_ne!(out["exit_code"], 0);
        assert!(matches!(
            enabled.execute("git_status", r#"{"path":"../escape"}"#),
            ToolOutcome::Denied(_)
        ));
        assert!(matches!(
            enabled.execute("git_diff", r#"{"path":".env"}"#),
            ToolOutcome::Denied(_)
        ));
    }

    #[test]
    fn presets_run_argv_with_timeout_bounds_and_missing_binary_messages() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let presets = vec![
            CommandPreset {
                name: "echo".into(),
                argv: vec!["/bin/echo".into(), "hello preset".into()],
                workdir: Some("sub".into()),
                timeout_secs: 5,
                max_output_bytes: 1024,
            },
            CommandPreset {
                name: "slow".into(),
                argv: vec!["/bin/sleep".into(), "5".into()],
                workdir: None,
                timeout_secs: 1,
                max_output_bytes: 1024,
            },
            CommandPreset {
                name: "flood".into(),
                argv: vec!["/usr/bin/seq".into(), "1".into(), "100000".into()],
                workdir: None,
                timeout_secs: 5,
                max_output_bytes: 256,
            },
            CommandPreset {
                name: "missing".into(),
                argv: vec!["/nonexistent/picochili-no-such-binary".into()],
                workdir: None,
                timeout_secs: 5,
                max_output_bytes: 256,
            },
            CommandPreset {
                name: "fail".into(),
                argv: vec!["/bin/sh".into(), "-c".into(), "echo bad >&2; exit 3".into()],
                workdir: None,
                timeout_secs: 5,
                max_output_bytes: 1024,
            },
        ];
        let mut tool = devtools(dir.path(), false, presets);
        let out = parse_outcome(tool.execute("run_preset", r#"{"name":"echo"}"#));
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"], "hello preset\n");
        assert_eq!(out["timed_out"], false);

        let started = Instant::now();
        let out = parse_outcome(tool.execute("run_preset", r#"{"name":"slow"}"#));
        assert_eq!(out["timed_out"], true);
        assert!(started.elapsed() < Duration::from_secs(4));

        let out = parse_outcome(tool.execute("run_preset", r#"{"name":"flood"}"#));
        assert_eq!(out["truncated"], true);
        let stdout = out["stdout"].as_str().unwrap();
        assert!(stdout.len() <= 256 + TRUNCATION_MARKER.len());
        assert!(stdout.contains("truncated"));

        let missing = tool.execute("run_preset", r#"{"name":"missing"}"#);
        assert!(matches!(missing, ToolOutcome::Err(ref m) if m.contains("not available")));

        let out = parse_outcome(tool.execute("run_preset", r#"{"name":"fail"}"#));
        assert_eq!(out["exit_code"], 3);
        assert!(out["stderr"].as_str().unwrap().contains("bad"));

        // Preset selection is fixed: no shell interpolation or extra arguments.
        assert!(matches!(
            tool.execute("run_preset", r#"{"name":"echo","argv":["rm","-rf","/"]}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            tool.execute("run_preset", r#"{"name":"../escape"}"#),
            ToolOutcome::Err(_)
        ));
    }

    #[test]
    fn timeout_kills_only_owned_child_and_concurrent_runs_do_not_interfere() {
        let dir = tempfile::tempdir().unwrap();
        let presets = vec![
            CommandPreset {
                name: "slow".into(),
                argv: vec!["/bin/sleep".into(), "5".into()],
                workdir: None,
                timeout_secs: 1,
                max_output_bytes: 256,
            },
            CommandPreset {
                name: "quick".into(),
                argv: vec!["/bin/echo".into(), "quick".into()],
                workdir: None,
                timeout_secs: 5,
                max_output_bytes: 256,
            },
        ];
        let mut slow = devtools(dir.path(), false, presets.clone());
        let mut quick = devtools(dir.path(), false, presets);
        // An unrelated process must survive the timeout kill of the owned child.
        let mut unrelated = Command::new("/bin/sleep").arg("3").spawn().unwrap();
        let handle = thread::spawn(move || slow.execute("run_preset", r#"{"name":"slow"}"#));
        let quick_out = parse_outcome(quick.execute("run_preset", r#"{"name":"quick"}"#));
        let slow_out = handle.join().unwrap();
        assert_eq!(quick_out["stdout"], "quick\n");
        match slow_out {
            ToolOutcome::Ok(text) => {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["timed_out"], true);
            }
            other => panic!("expected timeout outcome, got {other:?}"),
        }
        // The unrelated child is still running.
        assert!(unrelated.try_wait().unwrap().is_none());
        let _ = unrelated.kill();
        let _ = unrelated.wait();
    }
}
