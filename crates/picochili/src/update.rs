//! Safe opt-in upgrade lifecycle: `update --check`, `--apply`, `--rollback`.
//!
//! Guarantees:
//! * unsupported OS/architectures are refused before any network or disk I/O;
//! * `--check` only reads the published `SHA256SUMS` and the current binary
//!   (never modifies the filesystem);
//! * `--apply` verifies the exact target artifact checksum before touching the
//!   install directory, writes a staged sibling file with the current file
//!   permissions, keeps the previous binary as `<name>.previous`, performs an
//!   atomic rename, and rolls back if the new binary fails a `--version`
//!   health check;
//! * no automatic privilege escalation and no automatic restart;
//! * stale staged files are cleaned and an interrupted swap (missing target
//!   with a previous binary present) is repaired before a new apply.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

/// Default release base URL (GitHub Releases).
pub const DEFAULT_BASE_URL: &str = "https://github.com/hermespromox/picochili/releases";
/// Env override for the release base URL (must be HTTPS).
pub const BASE_URL_ENV: &str = "PICOCHILI_UPDATE_BASE_URL";
/// Bounded response cap for updater downloads (16 MiB; release binaries are < 7 MiB).
pub const MAX_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;
/// Maximum redirects followed for release assets (GitHub redirects to a CDN).
pub const MAX_REDIRECTS: usize = 5;
/// Maximum time allowed for a staged binary's `--version` health check.
pub const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Which updater operation to run from the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMode {
    Check,
    Apply,
    Rollback,
}

/// Map an OS / architecture pair to the published release asset name.
/// Only Linux targets with prebuilt static/cross assets are supported.
pub fn target_asset_for(os: &str, arch: &str) -> Result<&'static str, String> {
    if os != "linux" {
        return Err(format!(
            "unsupported platform '{os}': prebuilt updates are Linux only"
        ));
    }
    match arch {
        "x86_64" => Ok("picochili-x86_64-unknown-linux-musl"),
        "aarch64" => Ok("picochili-aarch64-unknown-linux-musl"),
        "arm" => Ok("picochili-armv7-unknown-linux-musleabihf"),
        "riscv64" => Ok("picochili-riscv64gc-unknown-linux-gnu"),
        other => Err(format!(
            "unsupported architecture '{other}' (supported: x86_64, aarch64, armv7, riscv64)"
        )),
    }
}

/// Target asset for the binary currently running.
pub fn supported_target() -> Result<&'static str, String> {
    target_asset_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Minimal blocking transport so check/apply logic is testable offline.
pub trait UpdateTransport {
    fn get(&self, url: &str) -> Result<Vec<u8>, String>;
}

/// HTTPS transport using the bounded `pico-wire` client (verification always on).
pub struct HttpsTransport;

impl UpdateTransport for HttpsTransport {
    fn get(&self, url: &str) -> Result<Vec<u8>, String> {
        if !url.starts_with("https://") {
            return Err(format!("refusing non-HTTPS update URL: {url}"));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("updater runtime: {e}"))?;
        let limits = pico_wire::HttpLimits {
            response_max: MAX_DOWNLOAD_BYTES,
            ..Default::default()
        };
        let client = pico_wire::HttpClient::new(limits, None)
            .map_err(|e| format!("updater TLS setup: {e}"))?;
        let headers = vec![(
            "User-Agent".to_string(),
            format!("picochili-updater/{}", env!("CARGO_PKG_VERSION")),
        )];
        let mut url = url.to_string();
        let mut redirects = 0usize;
        loop {
            let response = runtime
                .block_on(client.send("GET", &url, &headers, None))
                .map_err(|e| format!("update request failed: {e}"))?;
            if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                if redirects >= MAX_REDIRECTS {
                    return Err(format!(
                        "update request exceeded {MAX_REDIRECTS} redirects for {url}"
                    ));
                }
                let location = response
                    .headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("location"))
                    .map(|(_, value)| value.trim().to_string())
                    .ok_or_else(|| {
                        format!(
                            "update request returned HTTP {} without Location",
                            response.status
                        )
                    })?;
                url = resolve_redirect(&url, &location)?;
                redirects += 1;
                continue;
            }
            if response.status != 200 {
                return Err(format!(
                    "update request returned HTTP {} for {url}",
                    response.status
                ));
            }
            if response.body.len() > MAX_DOWNLOAD_BYTES {
                return Err("update response exceeds download cap".to_string());
            }
            return Ok(response.body);
        }
    }
}

/// Resolve a redirect `Location` against the request URL, refusing non-HTTPS
/// and non-absolute destinations. Empty, control-character and `..` segments
/// are rejected rather than normalised, keeping the updater predictable.
pub fn resolve_redirect(base: &str, location: &str) -> Result<String, String> {
    let location = location.trim();
    if location.is_empty()
        || location.chars().any(|c| c.is_control())
        || location.contains("..")
        || (location.contains(':') && !location.starts_with("https://"))
    {
        return Err(format!("unsafe redirect location: {location:?}"));
    }
    let resolved = if location.starts_with("https://") {
        location.to_string()
    } else if location.starts_with("http://") {
        return Err("refusing redirect away from HTTPS".to_string());
    } else if let Some(rest) = location.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        let scheme_end = base
            .find("://")
            .ok_or_else(|| format!("invalid base URL: {base}"))?
            + 3;
        let authority_end = base[scheme_end..]
            .find('/')
            .map(|offset| scheme_end + offset)
            .unwrap_or(base.len());
        if location.starts_with('/') {
            format!("{}{}", &base[..authority_end], location)
        } else {
            let dir_end =
                base[..authority_end].len() + base[authority_end..].rfind('/').map_or(0, |i| i + 1);
            format!("{}{}", &base[..dir_end], location)
        }
    };
    if !resolved.starts_with("https://") || resolved.len() <= "https://".len() {
        return Err(format!("unsafe redirect destination: {resolved}"));
    }
    Ok(resolved)
}

/// Result of a non-mutating update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub tag: String,
    pub asset: String,
    pub asset_url: String,
    pub expected_sha256: String,
    pub current_sha256: String,
    pub update_available: bool,
}

/// Result of an explicit apply or rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub target: PathBuf,
    pub previous: PathBuf,
    pub sha256: String,
    pub health: String,
}

fn release_url(base_url: &str, tag: Option<&str>) -> String {
    let base = base_url.trim_end_matches('/');
    match tag {
        Some(tag) if !tag.trim().is_empty() => format!("{base}/download/{tag}"),
        _ => format!("{base}/latest/download"),
    }
}

/// Parse `SHA256SUMS` and return the lowercase hex digest for `asset`.
pub fn parse_sha256sums(text: &str, asset: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(digest) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let name = name.trim_start_matches('*').trim_start_matches("./");
        if name != asset {
            continue;
        }
        if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(digest.to_ascii_lowercase());
        }
    }
    None
}

/// Lowercase SHA-256 hex digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn read_current_hash(target: &Path) -> Result<String, String> {
    let bytes = fs::read(target)
        .map_err(|e| format!("cannot read current binary {}: {e}", target.display()))?;
    Ok(sha256_hex(&bytes))
}

/// Fetch the published checksum for the running target and compare it with the
/// installed binary. Performs no filesystem writes.
pub fn check_for_update(
    transport: &dyn UpdateTransport,
    base_url: &str,
    tag: Option<&str>,
    current_exe: &Path,
) -> Result<CheckReport, String> {
    let asset = supported_target()?;
    let release = release_url(base_url, tag);
    let sums_url = format!("{release}/SHA256SUMS");
    let sums = transport.get(&sums_url)?;
    let sums_text = String::from_utf8_lossy(&sums);
    let expected = parse_sha256sums(&sums_text, asset)
        .ok_or_else(|| format!("no checksum entry for {asset} in SHA256SUMS"))?;
    let current = read_current_hash(current_exe)?;
    Ok(CheckReport {
        tag: tag.unwrap_or("latest").to_string(),
        asset: asset.to_string(),
        asset_url: format!("{release}/{asset}"),
        expected_sha256: expected.clone(),
        current_sha256: current.clone(),
        update_available: current != expected,
    })
}

fn staged_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("picochili");
    target.with_file_name(format!("{name}.staged"))
}

fn previous_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("picochili");
    target.with_file_name(format!("{name}.previous"))
}

/// Repair an interrupted prior swap: remove a stale staged file and restore
/// the previous binary if the target is missing.
pub fn recover_interrupted(target: &Path) -> Result<bool, String> {
    let mut repaired = false;
    let staged = staged_path(target);
    if staged.exists() {
        fs::remove_file(&staged)
            .map_err(|e| format!("cannot remove stale staged file {}: {e}", staged.display()))?;
    }
    let previous = previous_path(target);
    if !target.exists() && previous.exists() {
        fs::rename(&previous, target).map_err(|e| {
            format!(
                "cannot restore previous binary {} -> {}: {e}",
                previous.display(),
                target.display()
            )
        })?;
        repaired = true;
    }
    Ok(repaired)
}

fn sync_file(path: &Path) -> Result<(), String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| format!("cannot open {} for sync: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("cannot sync {}: {e}", path.display()))
}

fn write_staged(
    target: &Path,
    bytes: &[u8],
    permissions: &fs::Permissions,
) -> Result<PathBuf, String> {
    let staged = staged_path(target);
    if staged.exists() {
        fs::remove_file(&staged).map_err(|e| format!("cannot remove stale staged file: {e}"))?;
    }
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&staged)
        .map_err(|e| format!("cannot create staged binary {}: {e}", staged.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("cannot write staged binary: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("cannot sync staged binary: {e}"))?;
    drop(file);
    fs::set_permissions(&staged, permissions.clone())
        .map_err(|e| format!("cannot preserve permissions: {e}"))?;
    Ok(staged)
}

fn health_check(target: &Path) -> Result<String, String> {
    health_check_with_timeout(target, HEALTH_CHECK_TIMEOUT)
}

fn health_check_with_timeout(target: &Path, timeout: Duration) -> Result<String, String> {
    // On Linux a freshly renamed binary can briefly report ETXTBSY if a
    // concurrent writer/executor has not yet released the inode; retry a few
    // times with a short backoff before failing (observed in CI).
    let mut spawn_attempts = 0u32;
    let mut child = loop {
        match Command::new(target)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => break child,
            Err(error) if error.raw_os_error() == Some(26) && spawn_attempts < 25 => {
                spawn_attempts += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(format!("cannot execute new binary: {error}")),
        }
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "health check timed out after {} ms",
                    timeout.as_millis()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cannot wait for new binary: {e}"));
            }
        }
    };
    if !status.success() {
        return Err(format!("new binary exited with {status}"));
    }
    let mut stdout = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        // The child has exited; reading the pipe cannot block indefinitely.
        let mut buf = Vec::new();
        pipe.by_ref()
            .take(4096)
            .read_to_end(&mut buf)
            .map_err(|e| format!("cannot read --version output: {e}"))?;
        stdout = String::from_utf8_lossy(&buf).trim().to_string();
    }
    if !stdout.to_ascii_lowercase().contains("picochili") {
        return Err(format!("unexpected --version output: {stdout}"));
    }
    Ok(stdout)
}

fn restore_previous(target: &Path, previous: &Path) -> Result<(), String> {
    let bytes = fs::read(previous)
        .map_err(|e| format!("cannot read previous binary {}: {e}", previous.display()))?;
    let perms = fs::metadata(previous)
        .map_err(|e| format!("cannot stat previous binary: {e}"))?
        .permissions();
    let staged = write_staged(target, &bytes, &perms)?;
    fs::rename(&staged, target).map_err(|e| {
        let _ = fs::remove_file(&staged);
        format!("cannot restore previous binary: {e}")
    })?;
    Ok(())
}

/// Verify checksum, stage, back up and atomically replace `target`, then
/// health-check the result. Rolls back to the preserved previous binary when
/// the new binary fails the health check.
pub fn apply_update(
    transport: &dyn UpdateTransport,
    base_url: &str,
    tag: Option<&str>,
    target: &Path,
) -> Result<ApplyReport, String> {
    let asset = supported_target()?;
    if !target.is_file() {
        return Err(format!(
            "install target is not a regular file: {}",
            target.display()
        ));
    }
    let release = release_url(base_url, tag);
    let sums_url = format!("{release}/SHA256SUMS");
    let sums = transport.get(&sums_url)?;
    let sums_text = String::from_utf8_lossy(&sums);
    let expected = parse_sha256sums(&sums_text, asset)
        .ok_or_else(|| format!("no checksum entry for {asset} in SHA256SUMS"))?;
    let asset_url = format!("{release}/{asset}");
    let bytes = transport.get(&asset_url)?;
    if bytes.is_empty() {
        return Err("downloaded artifact is empty".to_string());
    }
    let actual = sha256_hex(&bytes);
    if actual != expected {
        return Err(format!(
            "checksum mismatch for {asset}: expected {expected}, got {actual}; nothing was modified"
        ));
    }
    // Preserve file permissions and the previous binary.
    let permissions = fs::metadata(target)
        .map_err(|e| format!("cannot stat install target: {e}"))?
        .permissions();
    recover_interrupted(target)?;
    if !target.is_file() {
        return Err("install target disappeared before staging".to_string());
    }
    let previous = previous_path(target);
    let previous_tmp = target.with_file_name(format!(
        "{}.previous.new",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("picochili")
    ));
    fs::copy(target, &previous_tmp).map_err(|e| format!("cannot back up previous binary: {e}"))?;
    fs::set_permissions(&previous_tmp, permissions.clone())
        .map_err(|e| format!("cannot preserve previous binary permissions: {e}"))?;
    sync_file(&previous_tmp)?;
    if previous.exists() {
        let _ = fs::remove_file(&previous);
    }
    fs::rename(&previous_tmp, &previous)
        .map_err(|e| format!("cannot finalize previous binary backup: {e}"))?;

    let staged = write_staged(target, &bytes, &permissions)?;
    let staged_hash =
        sha256_hex(&fs::read(&staged).map_err(|e| format!("cannot verify staged binary: {e}"))?);
    if staged_hash != expected {
        let _ = fs::remove_file(&staged);
        return Err("staged binary checksum changed before replace".to_string());
    }
    if let Err(error) = fs::rename(&staged, target) {
        let _ = fs::remove_file(&staged);
        return Err(format!("atomic replace failed: {error}"));
    }
    if let Err(error) = health_check(target) {
        restore_previous(target, &previous)?;
        return Err(format!(
            "new binary failed health check ({error}); rolled back to previous binary, unchanged"
        ));
    }
    let health = health_check(target)?;
    Ok(ApplyReport {
        target: target.to_path_buf(),
        previous,
        sha256: actual,
        health,
    })
}

/// Explicit rollback to the preserved previous binary.
pub fn rollback_update(target: &Path) -> Result<ApplyReport, String> {
    if !target.is_file() {
        return Err(format!(
            "install target is not a regular file: {}",
            target.display()
        ));
    }
    let previous = previous_path(target);
    if !previous.is_file() {
        return Err(format!(
            "no previous binary found at {}",
            previous.display()
        ));
    }
    let previous_hash = read_current_hash(&previous)?;
    restore_previous(target, &previous)?;
    let health =
        health_check(target).map_err(|e| format!("restored binary failed health check: {e}"))?;
    Ok(ApplyReport {
        target: target.to_path_buf(),
        previous,
        sha256: previous_hash,
        health,
    })
}

/// Run the CLI-visible updater using the default HTTPS transport.
pub fn run(
    mode: UpdateMode,
    tag: Option<&str>,
    base_url: Option<&str>,
) -> Result<Vec<String>, String> {
    let current_exe =
        std::env::current_exe().map_err(|e| format!("cannot locate current executable: {e}"))?;
    let base = base_url
        .map(str::to_string)
        .or_else(|| std::env::var(BASE_URL_ENV).ok())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    if !base.starts_with("https://") {
        return Err("update base URL must use HTTPS".to_string());
    }
    match mode {
        UpdateMode::Check => {
            let report = check_for_update(&HttpsTransport, &base, tag, &current_exe)?;
            Ok(vec![
                format!("update-check: asset={} tag={}", report.asset, report.tag),
                format!("current_sha256: {}", report.current_sha256),
                format!("published_sha256: {}", report.expected_sha256),
                format!(
                    "status: {}",
                    if report.update_available {
                        "update-available (run `picochili update --apply`)"
                    } else {
                        "up-to-date"
                    }
                ),
                "system: not modified (check only)".to_string(),
            ])
        }
        UpdateMode::Apply => {
            let report = apply_update(&HttpsTransport, &base, tag, &current_exe)?;
            Ok(vec![
                format!("updated: {} -> {}", report.target.display(), report.health),
                format!("sha256: {}", report.sha256),
                format!("previous binary preserved: {}", report.previous.display()),
                "restart the daemon/service to hand off to the new binary".to_string(),
            ])
        }
        UpdateMode::Rollback => {
            let report = rollback_update(&current_exe)?;
            Ok(vec![
                format!(
                    "rolled back: {} -> {}",
                    report.target.display(),
                    report.health
                ),
                format!("sha256: {}", report.sha256),
                "restart the daemon/service to hand off to the restored binary".to_string(),
            ])
        }
    }
}

/// One-line check used by chat `/update` (never applies automatically).
pub fn check_summary_for_chat() -> String {
    let current = std::env::current_exe().ok();
    let Some(current) = current else {
        return "update check unavailable: cannot locate current executable".to_string();
    };
    let base = std::env::var(BASE_URL_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    match check_for_update(&HttpsTransport, &base, None, &current) {
        Ok(report) => format!(
            "update check: {} ({}) — {}",
            report.asset,
            report.tag,
            if report.update_available {
                "update available; run `/update apply` (or `picochili update --apply` on the host)"
            } else {
                "up-to-date, nothing to do"
            }
        ),
        Err(error) => format!("update check failed: {error} (system not modified)"),
    }
}

/// Set once a verified apply replaced the running binary in this process.
static RESTART_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Woken after a chat `/update` reply had time to leave the outbox; the daemon
/// then shuts down cleanly and the CLI re-execs the new binary with the same
/// PID/argv (like Hermes restarting its gateway on the updated code).
pub static RESTART_NOTIFY: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Whether the running daemon should re-exec the freshly installed binary.
pub fn restart_requested() -> bool {
    RESTART_REQUESTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Schedule a graceful in-place restart shortly after the current reply is
/// returned to the outbox. Safe to call only inside a Tokio runtime.
pub fn schedule_restart_after_reply() {
    RESTART_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        RESTART_NOTIFY.notify_waiters();
    });
}

/// Re-exec the current binary with the original arguments/environment.
/// On Unix this keeps the PID, cgroup and service unit, so the daemon comes
/// back on the new code without systemd/launchd privileges. Never returns on
/// success.
pub fn exec_self() -> Result<Vec<String>, String> {
    let exe = std::env::current_exe().map_err(|error| format!("restart failed: {error}"))?;
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(&exe).args(&args).exec();
        Err(format!("restart failed: {error}"))
    }
    #[cfg(not(unix))]
    {
        let _ = (exe, args);
        Err("restart failed: in-place restart is only supported on Unix".to_string())
    }
}

/// Chat `/update apply`: check first and only download/replace when a newer
/// asset is published. Explicit owner action; still verifies checksum, keeps
/// the previous binary and rolls back on health-check failure.
/// Returns the reply text and whether the binary on disk was replaced.
pub fn apply_summary_with_status(
    transport: &dyn UpdateTransport,
    base: &str,
    target: &Path,
) -> (String, bool) {
    match check_for_update(transport, base, None, target) {
        Ok(report) if !report.update_available => (
            format!(
                "update: {} ({}) — up-to-date, nothing changed",
                report.asset, report.tag
            ),
            false,
        ),
        Ok(report) => match apply_update(transport, base, None, target) {
            Ok(applied) => (
                format!(
                    "updated: {} ({} -> {}, sha256 {})\nprevious binary preserved: {}",
                    applied.target.display(),
                    report.tag,
                    applied.health,
                    applied.sha256,
                    applied.previous.display()
                ),
                true,
            ),
            Err(error) => (format!("update failed: {error}"), false),
        },
        Err(error) => (
            format!("update check failed: {error} (system not modified)"),
            false,
        ),
    }
}

pub fn apply_summary(transport: &dyn UpdateTransport, base: &str, target: &Path) -> String {
    apply_summary_with_status(transport, base, target).0
}

/// Chat `/update` wrapper used by the TUI (does not restart the TUI).
pub fn apply_summary_for_chat() -> String {
    let current = std::env::current_exe().ok();
    let Some(current) = current else {
        return "update unavailable: cannot locate current executable".to_string();
    };
    let base = std::env::var(BASE_URL_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    let (text, updated) = apply_summary_with_status(&HttpsTransport, &base, &current);
    if updated {
        format!("{text}\nrestart the daemon/service to hand off to the new binary")
    } else {
        text
    }
}

/// Daemon-facing wrapper: returns the reply and whether to self-restart.
pub fn apply_summary_for_daemon() -> (String, bool) {
    let current = std::env::current_exe().ok();
    let Some(current) = current else {
        return (
            "update unavailable: cannot locate current executable".to_string(),
            false,
        );
    };
    let base = std::env::var(BASE_URL_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    let (text, updated) = apply_summary_with_status(&HttpsTransport, &base, &current);
    if updated {
        (
            format!("{text}\nrestarting daemon on the new binary (same pid/args)…"),
            true,
        )
    } else {
        (text, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeTransport {
        files: HashMap<String, Vec<u8>>,
    }

    impl UpdateTransport for FakeTransport {
        fn get(&self, url: &str) -> Result<Vec<u8>, String> {
            self.files
                .get(url)
                .cloned()
                .ok_or_else(|| format!("404 {url}"))
        }
    }

    fn script(body: &str) -> Vec<u8> {
        format!("#!/bin/sh\n{body}\n").into_bytes()
    }

    fn make_script(path: &Path, body: &str, mode: u32) {
        fs::write(path, script(body)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = mode;
    }

    fn fake_for(current: &Path, new_body: &str) -> (FakeTransport, String) {
        let asset = supported_target().unwrap();
        let bytes = script(new_body);
        let hash = sha256_hex(&bytes);
        let base = "https://example.invalid/releases";
        let sums_url = format!("{base}/latest/download/SHA256SUMS");
        let asset_url = format!("{base}/latest/download/{asset}");
        let mut files = HashMap::new();
        files.insert(sums_url, format!("{hash}  {asset}\n").into_bytes());
        files.insert(asset_url, bytes);
        let _ = current;
        (FakeTransport { files }, hash)
    }

    #[test]
    fn redirects_resolve_safely_and_refuse_non_https() {
        let base = "https://github.com/hermespromox/picochili/releases/latest/download/SHA256SUMS";
        assert_eq!(
            resolve_redirect(base, "https://objects.githubusercontent.com/x?sig=1").unwrap(),
            "https://objects.githubusercontent.com/x?sig=1"
        );
        assert_eq!(
            resolve_redirect(base, "/hermespromox/picochili/releases/download/v1/a").unwrap(),
            "https://github.com/hermespromox/picochili/releases/download/v1/a"
        );
        assert_eq!(
            resolve_redirect(base, "other.bin").unwrap(),
            "https://github.com/hermespromox/picochili/releases/latest/download/other.bin"
        );
        assert!(resolve_redirect(base, "http://example.invalid/x").is_err());
        assert!(resolve_redirect(base, "/../etc/passwd").is_err());
        assert!(resolve_redirect(base, "").is_err());
        assert!(resolve_redirect(base, "javascript:alert(1)").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn health_check_times_out_and_kills_hung_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("picochili");
        make_script(&target, "sleep 30; echo picochili 0.9.9", 0o755);
        let started = std::time::Instant::now();
        let err = health_check_with_timeout(&target, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn unsupported_platforms_are_refused_before_io() {
        assert!(target_asset_for("windows", "x86_64").is_err());
        assert!(target_asset_for("macos", "aarch64").is_err());
        assert!(target_asset_for("linux", "mips").is_err());
        assert_eq!(
            target_asset_for("linux", "x86_64").unwrap(),
            "picochili-x86_64-unknown-linux-musl"
        );
        assert_eq!(
            target_asset_for("linux", "aarch64").unwrap(),
            "picochili-aarch64-unknown-linux-musl"
        );
        assert_eq!(
            target_asset_for("linux", "arm").unwrap(),
            "picochili-armv7-unknown-linux-musleabihf"
        );
        assert_eq!(
            target_asset_for("linux", "riscv64").unwrap(),
            "picochili-riscv64gc-unknown-linux-gnu"
        );
    }

    #[test]
    fn parse_sha256sums_handles_star_and_dot_slash_and_rejects_bad_entries() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let text = format!("{a}  ./foo\n{b} *picochili-x86_64-unknown-linux-musl\nnothex  bar\n");
        assert_eq!(
            parse_sha256sums(&text, "picochili-x86_64-unknown-linux-musl"),
            Some(b)
        );
        assert_eq!(parse_sha256sums(&text, "foo"), Some(a));
        assert_eq!(parse_sha256sums(&text, "missing"), None);
    }

    #[cfg(unix)]
    #[test]
    fn check_does_not_modify_the_install_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("picochili");
        make_script(&target, "echo picochili 0.2.2", 0o755);
        let (transport, hash) = fake_for(&target, "echo picochili 0.9.9");
        let report = check_for_update(
            &transport,
            "https://example.invalid/releases",
            None,
            &target,
        )
        .unwrap();
        assert!(report.update_available);
        assert_eq!(report.expected_sha256, hash);
        let entries: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["picochili".to_string()]);
        assert!(fs::read_to_string(&target).unwrap().contains("0.2.2"));
    }

    #[cfg(unix)]
    #[test]
    fn apply_verifies_checksum_stages_preserves_permissions_and_previous() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("picochili");
        make_script(&target, "echo picochili 0.2.2", 0o750);
        let (transport, hash) = fake_for(&target, "echo picochili 0.9.9");
        let report = apply_update(
            &transport,
            "https://example.invalid/releases",
            None,
            &target,
        )
        .unwrap();
        assert_eq!(report.sha256, hash);
        assert!(
            report.health.contains("picochili 0.9.9"),
            "{}",
            report.health
        );
        assert!(fs::read_to_string(&target).unwrap().contains("0.9.9"));
        let previous = tmp.path().join("picochili.previous");
        assert!(fs::read_to_string(&previous).unwrap().contains("0.2.2"));
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750);
        assert!(!tmp.path().join("picochili.staged").exists());
        assert!(!tmp.path().join("picochili.previous.new").exists());
        assert!(fs::read_dir(tmp.path()).unwrap().all(|e| {
            let name = e.unwrap().file_name().to_string_lossy().to_string();
            name == "picochili" || name == "picochili.previous"
        }));

        let rolled = rollback_update(&target).unwrap();
        assert!(rolled.health.contains("picochili 0.2.2"));
        assert!(fs::read_to_string(&target).unwrap().contains("0.2.2"));
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750);
    }

    #[cfg(unix)]
    #[test]
    fn checksum_mismatch_refuses_without_touching_install() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("picochili");
        make_script(&target, "echo picochili 0.2.2", 0o755);
        let asset = supported_target().unwrap();
        let mut files = HashMap::new();
        files.insert(
            "https://example.invalid/releases/latest/download/SHA256SUMS".to_string(),
            format!("{}  {asset}\n", "0".repeat(64)).into_bytes(),
        );
        files.insert(
            format!("https://example.invalid/releases/latest/download/{asset}"),
            script("echo picochili 9.9.9"),
        );
        let transport = FakeTransport { files };
        let err = apply_update(
            &transport,
            "https://example.invalid/releases",
            None,
            &target,
        )
        .unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(fs::read_to_string(&target).unwrap().contains("0.2.2"));
        assert!(!tmp.path().join("picochili.previous").exists());
        assert!(!tmp.path().join("picochili.staged").exists());
    }

    #[cfg(unix)]
    #[test]
    fn unhealthy_new_binary_rolls_back_to_previous() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("picochili");
        make_script(&target, "echo picochili 0.2.2", 0o755);
        let (transport, _) = fake_for(&target, "exit 1");
        let err = apply_update(
            &transport,
            "https://example.invalid/releases",
            None,
            &target,
        )
        .unwrap_err();
        assert!(err.contains("failed health check"), "{err}");
        assert!(err.contains("rolled back"), "{err}");
        assert!(fs::read_to_string(&target).unwrap().contains("0.2.2"));
        let previous = tmp.path().join("picochili.previous");
        assert!(fs::read_to_string(&previous).unwrap().contains("0.2.2"));
        assert!(!tmp.path().join("picochili.staged").exists());
    }

    #[cfg(unix)]
    #[test]
    fn apply_summary_up_to_date_does_not_touch_install_and_outdated_applies() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("picochili");
        make_script(&target, "echo picochili 0.9.9", 0o755);
        let (transport, _) = fake_for(&target, "echo picochili 0.9.9");
        let up_to_date = apply_summary(&transport, "https://example.invalid/releases", &target);
        assert!(up_to_date.contains("up-to-date"), "{up_to_date}");
        assert!(!tmp.path().join("picochili.previous").exists());

        let (transport, _) = fake_for(&target, "echo picochili 0.9.10");
        let (applied, updated) =
            apply_summary_with_status(&transport, "https://example.invalid/releases", &target);
        assert!(updated, "{applied}");
        assert!(applied.contains("updated:"), "{applied}");
        assert!(applied.contains("0.9.10"), "{applied}");
        assert!(fs::read_to_string(&target).unwrap().contains("0.9.10"));
        let (same, updated_again) =
            apply_summary_with_status(&transport, "https://example.invalid/releases", &target);
        assert!(!updated_again, "{same}");
        assert!(same.contains("up-to-date"), "{same}");
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_swap_and_stale_staging_are_recovered() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("picochili");
        // Simulate crash after moving/removing target but before restore.
        fs::write(
            tmp.path().join("picochili.previous"),
            script("echo picochili 0.2.2"),
        )
        .unwrap();
        fs::write(tmp.path().join("picochili.staged"), b"partial").unwrap();
        assert!(recover_interrupted(&target).unwrap());
        assert!(fs::read_to_string(&target).unwrap().contains("0.2.2"));
        assert!(!tmp.path().join("picochili.staged").exists());
        assert!(!tmp.path().join("picochili.previous").exists());
    }
}
