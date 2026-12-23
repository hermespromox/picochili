//! Sandboxed `terminal` tool: allowlisted argv execution without a shell (or,
//! when explicitly enabled with `shell = true`, `/bin/sh -c` commands),
//! workspace-confined cwd, hard timeout and bounded output capture.
//!
//! Safety properties:
//!
//! * By default arguments are split with a quote-aware tokenizer only; no
//!   shell, pipes, redirection or environment expansion, and the first token
//!   must match an entry in `allow_commands` (exact or basename match).
//!   Disabled tool or empty allowlist denies every call. With `shell = true`
//!   the command runs through `/bin/sh -c` (owner approval still required);
//!   the allowlist is then not consulted.
//! * `cwd` (argument or `cwd_subdir` default) must be workspace-relative, contain
//!   no `..` or NUL, and canonicalize to a directory inside the workspace root
//!   (symlink escapes are denied).
//! * The child runs in its own process group and the child environment is
//!   cleared: only `PATH`, `HOME`, `LANG` are set; stdin is `/dev/null`;
//!   stdout/stderr are captured by reader threads bounded to
//!   `max_output_bytes + 1` bytes per stream so a chatty child cannot exhaust
//!   memory.
//! * On timeout the whole process group is killed and reaped; `timed_out` is
//!   reported.

use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::schema::MAX_ARGS_BYTES;

/// Default timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Default maximum captured bytes per stream.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 16 * 1024;
/// Marker appended to a truncated stream.
pub const TRUNCATION_MARKER: &str = "\n[truncated: output limit reached]";
/// PATH used for no-shell command execution.
const ARGV_PATH: &str = "/usr/bin:/bin";
/// PATH used for `shell = true` commands (matches a normal login PATH without
/// inheriting any other environment variable).
const SHELL_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Configuration for [`TerminalTool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalConfig {
    pub enabled: bool,
    pub allow_commands: Vec<String>,
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
    pub cwd_subdir: Option<String>,
    /// Opt-in Hermes-like mode: run `command` through `/bin/sh -c` (pipes,
    /// redirection, expansion) instead of an allowlisted argv list. Approval
    /// gating, workspace cwd confinement, cleared environment, timeout and
    /// bounded output still apply.
    pub shell: bool,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_commands: Vec::new(),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            cwd_subdir: None,
            shell: false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalArgs {
    command: String,
    #[serde(default)]
    cwd: Option<String>,
}

fn parameters(shell: bool) -> Value {
    let command_description = if shell {
        "Shell command line executed with `/bin/sh -c` inside the workspace (pipes, redirection and expansion allowed; owner approval required)"
    } else {
        "Command line to split into argv without a shell (quotes supported; no pipes/redirects/expansion)"
    };
    json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "description": command_description
            },
            "cwd": {
                "type": "string",
                "description": "Optional workspace-relative working directory"
            }
        },
        "required": ["command"],
        "additionalProperties": false
    })
}

/// Sandboxed terminal executor for the `terminal` tool.
pub struct TerminalTool {
    root: PathBuf,
    config: TerminalConfig,
}

impl TerminalTool {
    pub fn new(workspace_root: PathBuf, config: TerminalConfig) -> Self {
        let root = std::fs::canonicalize(&workspace_root).unwrap_or(workspace_root);
        Self { root, config }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> &TerminalConfig {
        &self.config
    }

    fn resolve_cwd(&self, rel: Option<&str>) -> Result<PathBuf, String> {
        let rel = match rel {
            Some(rel) => rel,
            None => match self.config.cwd_subdir.as_deref() {
                Some(sub) => sub,
                None => return Ok(self.root.clone()),
            },
        };
        resolve_inside_root(&self.root, rel)
    }

    fn command_allowed(&self, program: &str) -> bool {
        let basename = Path::new(program)
            .file_name()
            .and_then(|name| name.to_str());
        self.config
            .allow_commands
            .iter()
            .any(|allowed| allowed == program || basename.is_some_and(|base| allowed == base))
    }

    fn run(&self, args: TerminalArgs) -> ToolOutcome {
        if args.command.contains('\0') {
            return ToolOutcome::Err("terminal command must not contain NUL".to_string());
        }
        let (program, run_args) = if self.config.shell {
            if args.command.trim().is_empty() {
                return ToolOutcome::Err("terminal command is empty".to_string());
            }
            (
                "/bin/sh".to_string(),
                vec!["-c".to_string(), args.command.clone()],
            )
        } else {
            let argv = match tokenize(&args.command) {
                Ok(argv) => argv,
                Err(err) => return ToolOutcome::Err(format!("invalid terminal command: {err}")),
            };
            let Some(program) = argv.first().cloned() else {
                return ToolOutcome::Err("terminal command is empty".to_string());
            };
            if !self.command_allowed(&program) {
                return ToolOutcome::Denied(format!("command `{program}` is not allowed"));
            }
            (program, argv[1..].to_vec())
        };
        let cwd = match self.resolve_cwd(args.cwd.as_deref()) {
            Ok(path) => path,
            Err(err) => return ToolOutcome::Denied(err),
        };

        let mut command = Command::new(&program);
        command
            .args(&run_args)
            .current_dir(&cwd)
            .env_clear()
            .env(
                "PATH",
                if self.config.shell {
                    SHELL_PATH
                } else {
                    ARGV_PATH
                },
            )
            .env("HOME", self.root.to_string_lossy().as_ref())
            .env("LANG", "C.UTF-8")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Own process group so a timeout can terminate the shell *and* every
        // child it spawned (otherwise grandchildren keep the pipes open and
        // the bounded reader threads never join).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return ToolOutcome::Err(format!("failed to spawn `{program}`: {err}"));
            }
        };

        let cap = self.config.max_output_bytes;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_handle = stdout_pipe.map(|pipe| thread::spawn(move || read_bounded(pipe, cap)));
        let stderr_handle = stderr_pipe.map(|pipe| thread::spawn(move || read_bounded(pipe, cap)));

        let timeout = Duration::from_secs(self.config.timeout_secs);
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        kill_process_group(&mut child);
                        break None;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => {
                    kill_process_group(&mut child);
                    return ToolOutcome::Err(format!("failed to wait for `{program}`: {err}"));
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
        let exit_code = status.and_then(|status| status.code());

        let output = json!({
            "exit_code": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "timed_out": timed_out,
            "truncated": truncated,
        });
        ToolOutcome::Ok(output.to_string())
    }
}

impl ToolExecutor for TerminalTool {
    fn specs(&self) -> Vec<ToolSpec> {
        let description = if self.config.shell {
            "Run a shell command (`/bin/sh -c`) inside the workspace, with owner approval, a timeout and bounded output."
        } else {
            "Run an allowlisted command without a shell inside the workspace, with a timeout and bounded output."
        };
        vec![ToolSpec::new(
            "terminal",
            description,
            parameters(self.config.shell),
        )]
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if name != "terminal" {
            return ToolOutcome::Denied(format!("tool `{name}` is not available"));
        }
        if !self.config.enabled {
            return ToolOutcome::Denied("terminal tool is disabled".to_string());
        }
        if !self.config.shell && self.config.allow_commands.is_empty() {
            return ToolOutcome::Denied("terminal command allowlist is empty".to_string());
        }
        if arguments_json.len() > MAX_ARGS_BYTES {
            return ToolOutcome::Err(format!(
                "serialized arguments are {} bytes, limit is {}",
                arguments_json.len(),
                MAX_ARGS_BYTES
            ));
        }
        let args: TerminalArgs = match serde_json::from_str(arguments_json) {
            Ok(args) => args,
            Err(err) => return ToolOutcome::Err(format!("invalid terminal arguments: {err}")),
        };
        self.run(args)
    }
}

fn resolve_inside_root(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err("cwd must not be empty".to_string());
    }
    if rel.contains('\0') {
        return Err("cwd must not contain NUL".to_string());
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err("cwd must be relative to the workspace".to_string());
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir => return Err("cwd must not contain `..`".to_string()),
            Component::RootDir | Component::Prefix(_) => {
                return Err("cwd must be relative to the workspace".to_string());
            }
        }
    }
    let candidate = if clean.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(&clean)
    };
    let canonical =
        std::fs::canonicalize(&candidate).map_err(|err| format!("cwd is not accessible: {err}"))?;
    if !canonical.starts_with(root) {
        return Err("cwd escapes the workspace".to_string());
    }
    let meta =
        std::fs::metadata(&canonical).map_err(|err| format!("cwd is not accessible: {err}"))?;
    if !meta.is_dir() {
        return Err("cwd is not a directory".to_string());
    }
    Ok(canonical)
}

/// Kill the child's whole process group (Unix) and reap the child.
fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("/bin/kill")
            .args(["-s", "KILL", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_bounded<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let limit = cap.saturating_add(1);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                // Keep memory bounded at `cap + 1`: remember that more output
                // existed, then drain the rest so the child exits normally
                // instead of dying on SIGPIPE (a chatty child is still stopped
                // by the timeout).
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

/// Quote-aware argv tokenizer. No shell semantics: `;`, `|`, `>`, `$` and
/// friends are ordinary characters.
pub fn tokenize(input: &str) -> Result<Vec<String>, String> {
    if input.contains('\0') {
        return Err("command must not contain NUL".to_string());
    }
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if q == '"' && ch == '\\' {
                    match chars.peek().copied() {
                        Some(next @ ('"' | '\\')) => {
                            chars.next();
                            current.push(next);
                        }
                        _ => current.push('\\'),
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_word = true;
                }
                '\\' => match chars.next() {
                    Some(next) => {
                        current.push(next);
                        in_word = true;
                    }
                    None => return Err("dangling escape".to_string()),
                },
                c if c.is_whitespace() => {
                    if in_word {
                        args.push(std::mem::take(&mut current));
                        in_word = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_word = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".to_string());
    }
    if in_word {
        args.push(current);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn config(allow: &[&str]) -> TerminalConfig {
        TerminalConfig {
            enabled: true,
            allow_commands: allow.iter().map(|s| s.to_string()).collect(),
            timeout_secs: 5,
            max_output_bytes: 1024,
            cwd_subdir: None,
            shell: false,
        }
    }

    fn shell_config() -> TerminalConfig {
        TerminalConfig {
            shell: true,
            ..config(&[])
        }
    }

    fn run(tool: &mut TerminalTool, command: &str, cwd: Option<&str>) -> ToolOutcome {
        let mut args = json!({ "command": command });
        if let Some(cwd) = cwd {
            args["cwd"] = json!(cwd);
        }
        tool.execute("terminal", &args.to_string())
    }

    fn parse(outcome: ToolOutcome) -> Value {
        match outcome {
            ToolOutcome::Ok(text) => serde_json::from_str(&text).expect("valid JSON output"),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn echo_hi_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), config(&["echo"]));
        let out = parse(run(&mut tool, "echo hi", None));
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"], "hi\n");
        assert_eq!(out["stderr"], "");
        assert_eq!(out["timed_out"], false);
        assert_eq!(out["truncated"], false);
    }

    #[test]
    fn disallowed_command_is_denied() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), config(&["echo"]));
        let outcome = run(&mut tool, "true", None);
        assert!(outcome.is_denied(), "{outcome:?}");
    }

    #[test]
    fn disabled_and_empty_allowlist_are_denied() {
        let dir = tempfile::tempdir().unwrap();
        let disabled = TerminalConfig {
            enabled: false,
            ..config(&["echo"])
        };
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), disabled);
        assert!(run(&mut tool, "echo hi", None).is_denied());

        let mut tool = TerminalTool::new(dir.path().to_path_buf(), config(&[]));
        assert!(run(&mut tool, "echo hi", None).is_denied());
    }

    #[test]
    fn parent_and_absolute_cwd_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), config(&["echo"]));
        assert!(run(&mut tool, "echo hi", Some("..")).is_denied());
        assert!(run(&mut tool, "echo hi", Some("sub/../..")).is_denied());
        assert!(run(&mut tool, "echo hi", Some("/tmp")).is_denied());
    }

    #[test]
    fn symlink_cwd_escape_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), config(&["echo"]));
        assert!(run(&mut tool, "echo hi", Some("escape")).is_denied());
    }

    #[test]
    fn timeout_kills_sleep() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = TerminalConfig {
            timeout_secs: 1,
            ..config(&["sleep"])
        };
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), cfg);
        let started = Instant::now();
        let out = parse(run(&mut tool, "sleep 5", None));
        assert_eq!(out["timed_out"], true);
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn output_is_bounded_and_marked_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = TerminalConfig {
            max_output_bytes: 256,
            ..config(&["seq"])
        };
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), cfg);
        let out = parse(run(&mut tool, "seq 1 100000", None));
        assert_eq!(out["truncated"], true);
        let stdout = out["stdout"].as_str().unwrap();
        assert!(stdout.contains("truncated"), "{stdout}");
        assert!(stdout.len() <= 256 + TRUNCATION_MARKER.len());
        assert_eq!(out["exit_code"], 0);
    }

    #[test]
    fn tokenizer_handles_quotes() {
        assert_eq!(
            tokenize(r#"echo "hello world" 'a b' c"#).unwrap(),
            vec!["echo", "hello world", "a b", "c"]
        );
        assert_eq!(
            tokenize(r#"echo "a\"b" c\ d"#).unwrap(),
            vec!["echo", "a\"b", "c d"]
        );
        assert!(tokenize("echo \"unterminated").is_err());
        assert!(tokenize("   ").unwrap().is_empty());
    }

    #[test]
    fn shell_metacharacters_are_literal_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), config(&["echo"]));
        let out = parse(run(&mut tool, "echo a; rm -rf /", None));
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"], "a; rm -rf /\n");
    }

    #[test]
    fn basename_match_allows_absolute_program_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), config(&["echo"]));
        let out = parse(run(&mut tool, "/bin/echo hi", None));
        assert_eq!(out["stdout"], "hi\n");
    }

    #[test]
    fn shell_mode_runs_pipes_redirections_and_word_splitting() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), shell_config());
        let out = parse(run(
            &mut tool,
            "printf 'a b c' | tr ' ' '-' > out.txt && cat out.txt",
            None,
        ));
        assert_eq!(out["exit_code"], 0, "{out}");
        assert_eq!(out["stdout"], "a-b-c");
        assert!(dir.path().join("out.txt").exists());
    }

    #[test]
    fn shell_mode_needs_no_allowlist_but_disabled_still_denies() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), shell_config());
        let out = parse(run(&mut tool, "echo shell-ok", None));
        assert_eq!(out["stdout"], "shell-ok\n");

        let disabled = TerminalConfig {
            enabled: false,
            ..shell_config()
        };
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), disabled);
        assert!(run(&mut tool, "echo shell-ok", None).is_denied());
    }

    #[test]
    fn shell_mode_keeps_cwd_confinement() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), shell_config());
        assert!(run(&mut tool, "echo hi", Some("..")).is_denied());
        assert!(run(&mut tool, "echo hi", Some("/tmp")).is_denied());

        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let out = parse(run(&mut tool, "pwd", Some("sub")));
        assert_eq!(
            out["stdout"].as_str().unwrap().trim(),
            sub.canonicalize().unwrap().to_str().unwrap()
        );
    }

    #[test]
    fn shell_mode_timeout_kills_children_holding_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = TerminalConfig {
            timeout_secs: 1,
            ..shell_config()
        };
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), cfg);
        let started = Instant::now();
        // The background child inherits stdout; without process-group kill the
        // reader threads would block until it exits on its own.
        let out = parse(run(&mut tool, "sleep 30 | cat", None));
        assert_eq!(out["timed_out"], true);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timed out in {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn shell_mode_clears_parent_environment() {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY-adjacent: setting an env var for this process is fine in tests.
        std::env::set_var("PICOCHILI_TEST_SHELL_SECRET", "leak");
        let mut tool = TerminalTool::new(dir.path().to_path_buf(), shell_config());
        let out = parse(run(
            &mut tool,
            "printf '%s' \"$PICOCHILI_TEST_SHELL_SECRET\"",
            None,
        ));
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"], "");
        std::env::remove_var("PICOCHILI_TEST_SHELL_SECRET");
    }

    #[test]
    fn shell_mode_spec_description_mentions_shell() {
        let dir = tempfile::tempdir().unwrap();
        let tool = TerminalTool::new(dir.path().to_path_buf(), shell_config());
        let specs = tool.specs();
        assert!(
            specs[0].description.contains("/bin/sh -c"),
            "{}",
            specs[0].description
        );
    }
}
