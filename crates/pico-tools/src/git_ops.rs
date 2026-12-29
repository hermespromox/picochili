//! Typed git write operations for the AIDV protocol (spec §5:
//! "Add typed Git write operations, worktrees").
//!
//! Same rules as `devtools.rs`: no shell, argv directly to `git`,
//! cleared environment (PATH, HOME=root, GIT_TERMINAL_PROMPT=0,
//! GIT_CONFIG_NOSYSTEM=1), hard timeout and bounded output. No
//! destructive operation (`reset --hard`, `clean -fd`, force-push) is exposed here.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::terminal::TRUNCATION_MARKER;

/// Git execution configuration (timeout + bounding).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWriteConfig {
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
}

impl Default for GitWriteConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 30,
            max_output_bytes: 16 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitOpError {
    /// `git` binary missing or unusable.
    Unavailable,
    /// Operation refused before execution (invalid branch name, empty
    /// message, forbidden path…).
    Refused(String),
    /// The directory is not a git repository.
    NotARepo(PathBuf),
    /// `git` returned a non-zero code.
    Command {
        args: Vec<String>,
        exit_code: Option<i32>,
        stderr: String,
    },
    /// Command interrupted by the timeout.
    Timeout(Vec<String>),
}

impl std::fmt::Display for GitOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for GitOpError {}

/// Validates a branch name: non-empty, ≤ 200 bytes, ASCII
/// `[A-Za-z0-9._/-]`, no `..`, no `//`, no leading/trailing `/` or
/// `.`, no leading `-` (a name accepted as a git argument must
/// never be confused with an option).
pub fn validate_branch_name(name: &str) -> Result<(), GitOpError> {
    let refuse = |message: &str| Err(GitOpError::Refused(message.to_string()));
    if name.is_empty() {
        return refuse("empty branch name");
    }
    if name.len() > 200 {
        return refuse("branch name too long (200 bytes maximum)");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    {
        return refuse("branch name: allowed characters are [A-Za-z0-9._/-] only");
    }
    if name.contains("..") {
        return refuse("branch name: '..' sequence is forbidden");
    }
    if name.contains("//") {
        return refuse("branch name: '//' sequence is forbidden");
    }
    if name.starts_with('-') {
        return refuse("branch name: cannot start with '-'");
    }
    if name.starts_with('/') || name.ends_with('/') {
        return refuse("branch name: '/' at start or end is forbidden");
    }
    if name.starts_with('.') || name.ends_with('.') {
        return refuse("branch name: '.' at start or end is forbidden");
    }
    if name == "HEAD" {
        return refuse("branch name 'HEAD' is reserved");
    }
    Ok(())
}

/// Refuses a positional argument that could be confused with a `git`
/// option (empty or starting with `-`).
fn validate_arg_safe(label: &str, value: &str) -> Result<(), GitOpError> {
    if value.is_empty() {
        return Err(GitOpError::Refused(format!("{label} is empty")));
    }
    if value.starts_with('-') {
        return Err(GitOpError::Refused(format!(
            "{label}: cannot start with '-'"
        )));
    }
    Ok(())
}

/// Bounded output of a successful git command.
struct GitOutput {
    stdout: String,
    #[allow(dead_code)]
    stderr: String,
}

/// Git repository driven by typed operations, bounded to `root`.
pub struct GitWorkspace {
    root: PathBuf,
    config: GitWriteConfig,
}

impl GitWorkspace {
    pub fn new(root: impl AsRef<Path>, config: GitWriteConfig) -> Self {
        let root = std::fs::canonicalize(root.as_ref()).unwrap_or_else(|_| root.as_ref().to_path_buf());
        Self { root, config }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Runs `git` as direct argv, no shell, in `root` with a
    /// cleared environment. Any non-zero exit is converted to an error;
    /// the timeout kills only the child spawned here.
    fn run_git(&self, args: &[String]) -> Result<GitOutput, GitOpError> {
        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.to_string_lossy().as_ref())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            // Binary missing or unusable: never panic.
            Err(_) => return Err(GitOpError::Unavailable),
        };
        let cap = self.config.max_output_bytes;
        let stdout_handle = child
            .stdout
            .take()
            .map(|pipe| thread::spawn(move || read_bounded(pipe, cap)));
        let stderr_handle = child
            .stderr
            .take()
            .map(|pipe| thread::spawn(move || read_bounded(pipe, cap)));
        let timeout = Duration::from_secs(self.config.timeout_secs);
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
                    return Err(GitOpError::Command {
                        args: args.to_vec(),
                        exit_code: None,
                        stderr: format!("unable to wait for git: {err}"),
                    });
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
        if timed_out {
            return Err(GitOpError::Timeout(args.to_vec()));
        }
        let exit_code = status.and_then(|status| status.code());
        if exit_code != Some(0) {
            return Err(GitOpError::Command {
                args: args.to_vec(),
                exit_code,
                stderr,
            });
        }
        Ok(GitOutput { stdout, stderr })
    }

    /// True if `root` is in a git repository (`git rev-parse --git-dir` exit 0).
    pub fn is_repo(&self) -> bool {
        let args = vec!["rev-parse".to_string(), "--git-dir".to_string()];
        self.run_git(&args).is_ok()
    }

    /// Full SHA (40+ hex) of HEAD.
    pub fn head_sha(&self) -> Result<String, GitOpError> {
        let args = vec!["rev-parse".to_string(), "HEAD".to_string()];
        match self.run_git(&args) {
            Ok(out) => {
                let sha = out.stdout.trim().to_string();
                if sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    Ok(sha)
                } else {
                    Err(GitOpError::Command {
                        args,
                        exit_code: Some(0),
                        stderr: format!("unexpected rev-parse HEAD output: {sha:?}"),
                    })
                }
            }
            Err(GitOpError::Command { .. }) if !self.is_repo() => {
                Err(GitOpError::NotARepo(self.root.clone()))
            }
            Err(other) => Err(other),
        }
    }

    /// Name of the current branch, `None` if HEAD is detached.
    pub fn current_branch(&self) -> Result<Option<String>, GitOpError> {
        let args = vec![
            "symbolic-ref".to_string(),
            "--short".to_string(),
            "-q".to_string(),
            "HEAD".to_string(),
        ];
        match self.run_git(&args) {
            Ok(out) => {
                let name = out.stdout.trim();
                Ok(if name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                })
            }
            // Detached HEAD: symbolic-ref exits with an error, this is not a failure.
            Err(GitOpError::Command { .. }) => Ok(None),
            Err(other) => Err(other),
        }
    }

    /// True if `git status --porcelain` is empty (no modification).
    pub fn is_clean(&self) -> Result<bool, GitOpError> {
        let args = vec![
            "status".to_string(),
            "--porcelain".to_string(),
        ];
        let out = self.run_git(&args)?;
        Ok(out.stdout.trim().is_empty())
    }

    /// Creates a branch (`git switch -c <branch> [<start_point>]`).
    /// Refuses an invalid name (`Refused`); if the branch already exists, git
    /// fails → `Command`.
    pub fn create_branch(&self, branch: &str, start_point: Option<&str>) -> Result<(), GitOpError> {
        validate_branch_name(branch)?;
        let mut args = vec![
            "switch".to_string(),
            "-c".to_string(),
            branch.to_string(),
        ];
        if let Some(start_point) = start_point {
            validate_arg_safe("start point", start_point)?;
            args.push(start_point.to_string());
        }
        self.run_git(&args).map(|_| ())
    }

    /// `git add -A` then `git commit -m <message>` in `root`, returns the
    /// HEAD SHA after commit. Refuses an empty message (`Refused`). If there is
    /// nothing to commit, git fails → `Command`.
    pub fn commit_all(&self, message: &str) -> Result<String, GitOpError> {
        let message = message.trim();
        if message.is_empty() {
            return Err(GitOpError::Refused("empty commit message".to_string()));
        }
        // Never bypass hooks with --no-verify.
        self.run_git(&["add".to_string(), "-A".to_string()])?;
        self.run_git(&[
            "commit".to_string(),
            "-m".to_string(),
            message.to_string(),
        ])?;
        self.head_sha()
    }

    /// Creates a worktree at `path` on a new branch `branch` starting from
    /// `base` (`git worktree add -b <branch> <path> <base>`; if `base` is
    /// `None`, from HEAD). Refuses an already existing path (`Refused`) and an
    /// invalid branch name (`Refused`).
    pub fn add_worktree(
        &self,
        path: &Path,
        branch: &str,
        base: Option<&str>,
    ) -> Result<(), GitOpError> {
        validate_branch_name(branch)?;
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        if candidate.symlink_metadata().is_ok() {
            return Err(GitOpError::Refused(format!(
                "worktree path already exists: {}",
                candidate.display()
            )));
        }
        let path_str = path.to_str().ok_or_else(|| {
            GitOpError::Refused("worktree path is not UTF-8".to_string())
        })?;
        validate_arg_safe("worktree path", path_str)?;
        let mut args = vec![
            "worktree".to_string(),
            "add".to_string(),
            "-b".to_string(),
            branch.to_string(),
            path_str.to_string(),
        ];
        if let Some(base) = base {
            validate_arg_safe("worktree base", base)?;
            args.push(base.to_string());
        }
        self.run_git(&args).map(|_| ())
    }

    /// Removes a worktree (`git worktree remove <path>`, without `--force`:
    /// git itself refuses a dirty worktree → `Command`).
    pub fn remove_worktree(&self, path: &Path) -> Result<(), GitOpError> {
        let path_str = path.to_str().ok_or_else(|| {
            GitOpError::Refused("worktree path is not UTF-8".to_string())
        })?;
        validate_arg_safe("worktree path", path_str)?;
        let args = vec![
            "worktree".to_string(),
            "remove".to_string(),
            path_str.to_string(),
        ];
        self.run_git(&args).map(|_| ())
    }

    /// `git diff --stat <from>..<to>`, bounded text output.
    pub fn diff_stat(&self, from: &str, to: &str) -> Result<String, GitOpError> {
        validate_arg_safe("from reference", from)?;
        validate_arg_safe("to reference", to)?;
        let args = vec![
            "diff".to_string(),
            "--stat".to_string(),
            format!("{from}..{to}"),
        ];
        let out = self.run_git(&args)?;
        Ok(out.stdout)
    }
}

/// Reads a stream keeping only `cap + 1` bytes (truncation sentinel).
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

/// Truncates to the cap and marks the output if it was cut.
fn finalize_stream(bytes: Vec<u8>, cap: usize, truncated: &mut bool) -> String {
    if bytes.len() > cap {
        let mut cut = bytes;
        cut.truncate(cap);
        *truncated = true;
        let mut text = String::from_utf8_lossy(&cut).into_owned();
        text.push_str(TRUNCATION_MARKER);
        text
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    }
}