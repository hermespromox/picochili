//! Isolated executor for repository commands (spec §5 "Permissions and
//! isolation"): network cut, read-only filesystem except the
//! worktree, cleared environment, timeout + bounded output, and **fail-closed**:
//! if isolation is unavailable, launch is refused
//! (`SandboxError::Unavailable`).
//!
//! v1 backend: bubblewrap (`bwrap`). Probe and execution share the
//! same path: same flags `--ro-bind / /`, `--bind workdir workdir`,
//! `--unshare-net`, `--unshare-pid`, `--clearenv`, `--die-with-parent`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::terminal::TRUNCATION_MARKER;

/// Short timeout for the isolation probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum output size kept by the probe (diagnostic).
const PROBE_OUTPUT_CAP: usize = 4 * 1024;
/// Usual `bwrap` paths if `PATH` does not contain it.
const BWRAP_FALLBACK_PATHS: [&str; 2] = ["/usr/bin/bwrap", "/bin/bwrap"];

/// Isolated execution configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 30,
            max_output_bytes: 16 * 1024,
        }
    }
}

/// Isolation probe result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxProbe {
    pub available: bool,
    pub detail: String,
}

/// Bounded output of an isolated command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// Isolation unavailable → the operation must be blocked (fail closed).
    Unavailable(String),
    /// Workdir missing or not a directory.
    InvalidWorkdir(String),
    /// Unable to launch the backend.
    Spawn(String),
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for SandboxError {}

/// Probe: `bwrap` must exist AND succeed at a trivial launch
/// (`--ro-bind / / --dev /dev --proc /proc --unshare-net --clearenv` + `/bin/true`).
pub fn probe_sandbox() -> SandboxProbe {
    probe_internal().0
}

/// Looks for `bwrap` in the process `PATH` then in the usual locations.
fn find_bwrap() -> Option<PathBuf> {
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("bwrap");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for candidate in BWRAP_FALLBACK_PATHS {
        let path = PathBuf::from(candidate);
        if is_executable_file(&path) {
            return Some(path);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Internal probe that also returns the path of the found `bwrap` binary,
/// so execution uses exactly the tested backend.
fn probe_internal() -> (SandboxProbe, Option<PathBuf>) {
    let Some(bwrap) = find_bwrap() else {
        return (
            SandboxProbe {
                available: false,
                detail: "bwrap not found (PATH, /usr/bin/bwrap, /bin/bwrap)".to_string(),
            },
            None,
        );
    };
    let mut command = Command::new(&bwrap);
    command.args([
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--unshare-net",
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--",
        "/bin/true",
    ]);
    match spawn_bounded(command, PROBE_TIMEOUT, PROBE_OUTPUT_CAP) {
        Ok(raw) if !raw.timed_out && raw.exit_code == Some(0) => (
            SandboxProbe {
                available: true,
                detail: format!("bwrap operational ({})", bwrap.display()),
            },
            Some(bwrap),
        ),
        Ok(raw) => {
            let detail = if raw.timed_out {
                format!("bwrap probe timed out after {}s", PROBE_TIMEOUT.as_secs())
            } else {
                let stderr = raw.stderr.trim();
                if stderr.is_empty() {
                    format!("bwrap probe failed (code {:?})", raw.exit_code)
                } else {
                    format!("bwrap probe failed (code {:?}): {stderr}", raw.exit_code)
                }
            };
            (
                SandboxProbe {
                    available: false,
                    detail,
                },
                None,
            )
        }
        Err(err) => (
            SandboxProbe {
                available: false,
                detail: format!("unable to launch bwrap: {err}"),
            },
            None,
        ),
    }
}

/// Runs `argv` in `workdir` under bubblewrap isolation:
/// - read-only root (`--ro-bind / /`), read-write `workdir`
///   (`--bind <workdir> <workdir>`), `--dev /dev --proc /proc`,
///   `--unshare-net`, `--unshare-pid`, `--die-with-parent`;
/// - `--clearenv` then only PATH=/usr/bin:/bin, HOME=<workdir> and
///   `extra_env` are set (`--setenv k v`);
/// - `--chdir <workdir>` then `-- <argv...>`; no shell;
/// - hard timeout (kill bwrap; its children die with it) and stdout /
///   stderr bounded to `max_output_bytes`.
/// If the probe fails: `SandboxError::Unavailable`.
pub fn run_isolated(
    workdir: &Path,
    argv: &[String],
    extra_env: &[(String, String)],
    config: &SandboxConfig,
) -> Result<SandboxOutput, SandboxError> {
    // (a) usable argv: non-empty program.
    let Some(program) = argv.first() else {
        return Err(SandboxError::Spawn(
            "empty argv: no program to execute".to_string(),
        ));
    };
    if program.is_empty() {
        return Err(SandboxError::Spawn(
            "empty argv[0]: missing program".to_string(),
        ));
    }
    // (b) workdir exists and is a directory.
    let meta = fs::metadata(workdir).map_err(|err| {
        SandboxError::InvalidWorkdir(format!(
            "workdir inaccessible ({}): {err}",
            workdir.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(SandboxError::InvalidWorkdir(format!(
            "workdir is not a directory: {}",
            workdir.display()
        )));
    }
    // (c) fail-closed: without verified isolation, we refuse to launch.
    let (probe, bwrap_path) = probe_internal();
    if !probe.available {
        return Err(SandboxError::Unavailable(probe.detail));
    }
    let bwrap = bwrap_path.ok_or_else(|| SandboxError::Unavailable(probe.detail))?;

    // (d) bubblewrap argv construction (no shell, literal args).
    let workdir_os = workdir.as_os_str().to_os_string();
    let mut args: Vec<OsString> = vec![
        OsString::from("--ro-bind"),
        OsString::from("/"),
        OsString::from("/"),
        OsString::from("--dev"),
        OsString::from("/dev"),
        OsString::from("--proc"),
        OsString::from("/proc"),
        OsString::from("--bind"),
        workdir_os.clone(),
        workdir_os.clone(),
        OsString::from("--unshare-net"),
        // PID namespace: needed so `--die-with-parent` actually terminates
        // the sandboxed process when bwrap is killed at the deadline.
        OsString::from("--unshare-pid"),
        OsString::from("--die-with-parent"),
        OsString::from("--clearenv"),
        OsString::from("--setenv"),
        OsString::from("PATH"),
        OsString::from("/usr/bin:/bin"),
        OsString::from("--setenv"),
        OsString::from("HOME"),
        workdir_os.clone(),
    ];
    for (key, value) in extra_env {
        args.push(OsString::from("--setenv"));
        args.push(OsString::from(key));
        args.push(OsString::from(value));
    }
    args.push(OsString::from("--chdir"));
    args.push(workdir_os);
    args.push(OsString::from("--"));
    for arg in argv {
        args.push(OsString::from(arg));
    }

    // (e) spawn + bounded read + hard deadline.
    let mut command = Command::new(&bwrap);
    command.args(&args);
    let raw = spawn_bounded(
        command,
        Duration::from_secs(config.timeout_secs.max(1)),
        config.max_output_bytes,
    )
    .map_err(SandboxError::Spawn)?;

    // (f) bounded and lossy-decoded result.
    Ok(SandboxOutput {
        exit_code: raw.exit_code,
        stdout: raw.stdout,
        stderr: raw.stderr,
        timed_out: raw.timed_out,
        truncated: raw.truncated,
    })
}

struct RawOutput {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    truncated: bool,
}

/// Duplicate of the `devtools::run_owned` pattern: launches `command` with no shell,
/// null stdin, piped stdout/stderr read in bounded threads, then kills
/// only the child at the deadline. Returns `Err(String)` if spawn fails
/// or if waiting fails.
fn spawn_bounded(mut command: Command, timeout: Duration, cap: usize) -> Result<RawOutput, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|err| format!("unable to spawn bwrap: {err}"))?;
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
                return Err(format!("unable to wait for bwrap: {err}"));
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
    Ok(RawOutput {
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
