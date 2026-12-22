//! Native SSH client support (Addendum v13).
//!
//! The default `ssh` cargo feature compiles the real client on `russh` 0.66
//! with the `ring` crypto backend (selected per Addendum v13 dependency
//! policy: C/assembly is allowed for audited security-critical crates while
//! PicoHermes code stays 100% Rust). Without the feature a stub returns
//! `Denied("ssh feature not built (no pure-Rust SSH backend)")`.
//!
//! The module keeps its pure, network-free parsers:
//!
//! * [`HostSpec`] / [`parse_host_spec`]: `user@host[:port]` parsing, including
//!   bracketed IPv6 literals, with port 22 as the default.
//! * [`KnownHosts`]: `known_hosts` parsing and strict host-key matching by
//!   host pattern + port + key type + decoded key blob. Wildcards and negated
//!   patterns are supported; hashed host names are intentionally unsupported
//!   and never match (fail closed); `@revoked` keys are rejected;
//!   `@cert-authority` lines are ignored rather than trusted.
//! * [`fingerprint_sha256`] / [`fingerprint_base64`]: OpenSSH
//!   `SHA256:<base64-no-padding>` fingerprint formatting.
//! * [`check_key_file_permissions`]: private-key file check (regular file,
//!   no group/other permission bits).
//! * [`SshConfig`] with the documented defaults and [`SshTool`].
//!
//! Execution contract: one `exec` channel, the remote command passed as-is
//! (no local shell expansion), host key strictly verified against
//! `known_hosts_file` (unknown host, mismatch and `@revoked` are refused;
//! never accept-on-first-use), public-key authentication from `key_file`
//! (mode 0600 required; passphrase-protected keys are rejected with a clear
//! message), combined stdout+stderr bounded by `max_output_bytes` with excess
//! drained rather than buffered, overall timeout `timeout_secs` (default 15)
//! disconnecting the session and reporting `timed_out: true`, and JSON output
//! `{"exit_code":Option<u32>,"stdout":"...","stderr":"...","timed_out":bool,
//! "truncated":bool}`. The async session runs on a dedicated worker thread
//! with its own current-thread runtime and a bounded result channel so the
//! synchronous [`ToolExecutor`] is safe to call from inside a Tokio runtime.

use std::fmt;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};

use pico_agent::{ToolExecutor, ToolOutcome, ToolSpec};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::schema::MAX_ARGS_BYTES;

/// Message returned by `ssh_exec` when no SSH backend is compiled in.
pub const SSH_BACKEND_UNAVAILABLE: &str = "ssh feature not built (no pure-Rust SSH backend)";
/// Maximum accepted `host` argument length in bytes.
pub const MAX_HOST_SPEC_BYTES: usize = 512;
/// Maximum accepted remote command length in bytes.
pub const MAX_COMMAND_BYTES: usize = 8 * 1024;
/// Default TCP port for SSH.
pub const DEFAULT_SSH_PORT: u16 = 22;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshError {
    InvalidHostSpec(String),
    InvalidBase64(String),
    InsecureKeyFile(String),
    Io(String),
}

impl fmt::Display for SshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SshError::InvalidHostSpec(msg)
            | SshError::InvalidBase64(msg)
            | SshError::InsecureKeyFile(msg)
            | SshError::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SshError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyError {
    UnknownHost { host: String, port: u16 },
    KeyMismatch { host: String, port: u16 },
    RevokedKey { host: String, port: u16 },
    InvalidKey(String),
}

impl fmt::Display for HostKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostKeyError::UnknownHost { host, port } => {
                write!(
                    f,
                    "host key for {host}:{port} is not present in known_hosts"
                )
            }
            HostKeyError::KeyMismatch { host, port } => {
                write!(f, "host key for {host}:{port} does not match known_hosts")
            }
            HostKeyError::RevokedKey { host, port } => {
                write!(
                    f,
                    "host key for {host}:{port} is marked revoked in known_hosts"
                )
            }
            HostKeyError::InvalidKey(msg) => write!(f, "invalid host key: {msg}"),
        }
    }
}

impl std::error::Error for HostKeyError {}

// ---------------------------------------------------------------------------
// Host spec parsing
// ---------------------------------------------------------------------------

/// Parsed `user@host:port` target. `host` has no IPv6 brackets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSpec {
    pub user: String,
    pub host: String,
    pub port: u16,
}

impl HostSpec {
    pub fn parse(input: &str) -> Result<Self, SshError> {
        parse_host_spec(input)
    }
}

/// Parse `user@host[:port]`, with bracketed IPv6 literals such as
/// `user@[2001:db8::1]:2222`. Port defaults to 22 and must be 1..=65535.
pub fn parse_host_spec(input: &str) -> Result<HostSpec, SshError> {
    if input.is_empty() {
        return Err(SshError::InvalidHostSpec("host spec is empty".to_string()));
    }
    if input.len() > MAX_HOST_SPEC_BYTES {
        return Err(SshError::InvalidHostSpec(format!(
            "host spec exceeds {MAX_HOST_SPEC_BYTES} bytes"
        )));
    }
    if !input.is_ascii() || input.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(SshError::InvalidHostSpec(
            "host spec must be visible ASCII without whitespace or controls".to_string(),
        ));
    }
    let Some((user, rest)) = input.split_once('@') else {
        return Err(SshError::InvalidHostSpec(
            "host spec must be `user@host[:port]`".to_string(),
        ));
    };
    if rest.contains('@') {
        return Err(SshError::InvalidHostSpec(
            "host spec contains more than one `@`".to_string(),
        ));
    }
    if user.is_empty() || user.len() > 64 {
        return Err(SshError::InvalidHostSpec(
            "user must be 1..=64 bytes".to_string(),
        ));
    }
    if !user
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(SshError::InvalidHostSpec(
            "user contains invalid characters".to_string(),
        ));
    }

    let (host, port) = if let Some(after_bracket) = rest.strip_prefix('[') {
        let Some(close) = after_bracket.find(']') else {
            return Err(SshError::InvalidHostSpec(
                "unterminated IPv6 literal".to_string(),
            ));
        };
        let host = &after_bracket[..close];
        if host.is_empty() || host.parse::<Ipv6Addr>().is_err() {
            return Err(SshError::InvalidHostSpec(
                "invalid IPv6 literal".to_string(),
            ));
        }
        let remainder = &after_bracket[close + 1..];
        let port = if remainder.is_empty() {
            DEFAULT_SSH_PORT
        } else if let Some(port) = remainder.strip_prefix(':') {
            parse_port(port)?
        } else {
            return Err(SshError::InvalidHostSpec(
                "invalid text after IPv6 literal".to_string(),
            ));
        };
        (host.to_string(), port)
    } else {
        let (host, port) = match rest.rsplit_once(':') {
            Some((host, port)) => {
                if host.contains(':') {
                    return Err(SshError::InvalidHostSpec(
                        "IPv6 literal must be bracketed".to_string(),
                    ));
                }
                (host, parse_port(port)?)
            }
            None => (rest, DEFAULT_SSH_PORT),
        };
        if host.is_empty() || host.len() > 255 {
            return Err(SshError::InvalidHostSpec(
                "host must be 1..=255 bytes".to_string(),
            ));
        }
        if !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            || !host.as_bytes()[0].is_ascii_alphanumeric()
            || !host.as_bytes()[host.len() - 1].is_ascii_alphanumeric()
        {
            return Err(SshError::InvalidHostSpec(
                "host contains invalid characters".to_string(),
            ));
        }
        (host.to_string(), port)
    };

    Ok(HostSpec {
        user: user.to_string(),
        host,
        port,
    })
}

fn parse_port(text: &str) -> Result<u16, SshError> {
    if text.is_empty() || text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SshError::InvalidHostSpec("invalid port".to_string()));
    }
    let port: u16 = text
        .parse()
        .map_err(|_| SshError::InvalidHostSpec("invalid port".to_string()))?;
    if port == 0 {
        return Err(SshError::InvalidHostSpec(
            "port 0 is not connectable".to_string(),
        ));
    }
    Ok(port)
}

// ---------------------------------------------------------------------------
// Base64 (standard alphabet, padded) and fingerprints
// ---------------------------------------------------------------------------

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_base64(input: &str) -> Result<Vec<u8>, SshError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return Err(SshError::InvalidBase64(
            "base64 length must be a multiple of 4".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let total_chunks = bytes.len() / 4;
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index + 1 == total_chunks;
        let pad = chunk.iter().filter(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return Err(SshError::InvalidBase64(
                "invalid base64 padding".to_string(),
            ));
        }
        if pad == 2
            && (chunk[0] == b'=' || chunk[1] == b'=' || chunk[2] != b'=' || chunk[3] != b'=')
        {
            return Err(SshError::InvalidBase64(
                "invalid base64 padding".to_string(),
            ));
        }
        if pad == 1
            && (chunk[0] == b'=' || chunk[1] == b'=' || chunk[2] == b'=' || chunk[3] != b'=')
        {
            return Err(SshError::InvalidBase64(
                "invalid base64 padding".to_string(),
            ));
        }
        let data_len = 4 - pad;
        let mut vals = [0u8; 4];
        for (slot, &byte) in vals.iter_mut().zip(&chunk[..data_len]) {
            *slot = b64_value(byte)
                .ok_or_else(|| SshError::InvalidBase64("invalid base64 character".to_string()))?;
        }
        let triple = (u32::from(vals[0]) << 18)
            | (u32::from(vals[1]) << 12)
            | (u32::from(vals[2]) << 6)
            | u32::from(vals[3]);
        if data_len == 2 {
            if (vals[1] & 0x0f) != 0 {
                return Err(SshError::InvalidBase64(
                    "non-canonical base64 trailing bits".to_string(),
                ));
            }
            out.push(((triple >> 16) & 0xff) as u8);
        } else if data_len == 3 {
            if (vals[2] & 0x03) != 0 {
                return Err(SshError::InvalidBase64(
                    "non-canonical base64 trailing bits".to_string(),
                ));
            }
            out.push(((triple >> 16) & 0xff) as u8);
            out.push(((triple >> 8) & 0xff) as u8);
        } else {
            out.push(((triple >> 16) & 0xff) as u8);
            out.push(((triple >> 8) & 0xff) as u8);
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

/// OpenSSH-style fingerprint of raw key blob bytes: `SHA256:<base64 without `=`>`.
pub fn fingerprint_sha256(key_blob: &[u8]) -> String {
    let digest = Sha256::digest(key_blob);
    let encoded = encode_base64(&digest);
    format!("SHA256:{}", encoded.trim_end_matches('='))
}

/// Fingerprint of a base64-encoded key blob as found in `known_hosts` or
/// authorized-key files.
pub fn fingerprint_base64(key_base64: &str) -> Result<String, SshError> {
    let blob = decode_base64(key_base64)?;
    if blob.is_empty() {
        return Err(SshError::InvalidBase64("key blob is empty".to_string()));
    }
    Ok(fingerprint_sha256(&blob))
}

// ---------------------------------------------------------------------------
// known_hosts parsing and matching
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownHostMarker {
    PublicKey,
    Revoked,
}

/// One parsed `known_hosts` key line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHostEntry {
    pub line: usize,
    pub marker: KnownHostMarker,
    pub hosts: Vec<String>,
    pub key_type: String,
    pub key_base64: String,
    pub key_blob: Vec<u8>,
    pub comment: Option<String>,
}

/// Parsed `known_hosts` file. Malformed lines, comments, blank lines,
/// `@cert-authority` lines and hashed-host entries (`|1|...`) are never used
/// to accept a key. Hashed entries are not matched because SHA-1 is not
/// available in this crate's dependency set; verification fails closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnownHosts {
    entries: Vec<KnownHostEntry>,
}

impl KnownHosts {
    /// Parse `known_hosts` text, skipping unsupported or malformed entries.
    pub fn parse(text: &str) -> Self {
        let mut entries = Vec::new();
        for (index, raw_line) in text.lines().enumerate() {
            let line_no = index + 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut tokens = line.split_whitespace();
            let Some(first) = tokens.next() else {
                continue;
            };
            let (marker, hosts_field) = if let Some(marker) = first.strip_prefix('@') {
                match marker {
                    "revoked" => (KnownHostMarker::Revoked, tokens.next()),
                    // `@cert-authority` is a CA key, not a pinned host key.
                    _ => continue,
                }
            } else {
                (KnownHostMarker::PublicKey, Some(first))
            };
            let Some(hosts_field) = hosts_field else {
                continue;
            };
            let Some(key_type) = tokens.next() else {
                continue;
            };
            let Some(key_base64) = tokens.next() else {
                continue;
            };
            if key_type.is_empty() || key_base64.is_empty() {
                continue;
            }
            let Ok(key_blob) = decode_base64(key_base64) else {
                continue;
            };
            if key_blob.is_empty() {
                continue;
            }
            if hosts_field.starts_with('|') {
                // Hashed host names are unsupported (fail closed).
                continue;
            }
            let hosts: Vec<String> = hosts_field
                .split(',')
                .filter(|pattern| !pattern.is_empty())
                .map(str::to_string)
                .collect();
            if hosts.is_empty() {
                continue;
            }
            let comment_parts: Vec<&str> = tokens.collect();
            let comment = if comment_parts.is_empty() {
                None
            } else {
                Some(comment_parts.join(" "))
            };
            entries.push(KnownHostEntry {
                line: line_no,
                marker,
                hosts,
                key_type: key_type.to_string(),
                key_base64: key_base64.to_string(),
                key_blob,
                comment,
            });
        }
        Self { entries }
    }

    /// Whether any entry (public key or revocation) applies to `host:port`.
    /// Used to fail closed on unknown hosts before opening a TCP connection.
    pub fn has_host(&self, host: &str, port: u16) -> bool {
        self.entries
            .iter()
            .any(|entry| entry_host_matches(entry, host, port))
    }

    /// Load and parse a `known_hosts` file.
    pub fn load(path: &Path) -> Result<Self, SshError> {
        let text = std::fs::read_to_string(path).map_err(|error| {
            SshError::Io(format!(
                "cannot read known_hosts {}: {error}",
                path.display()
            ))
        })?;
        Ok(Self::parse(&text))
    }

    pub fn entries(&self) -> &[KnownHostEntry] {
        &self.entries
    }

    /// Strictly verify a server host key against `host:port`.
    pub fn verify_key(
        &self,
        host: &str,
        port: u16,
        key_type: &str,
        key_base64: &str,
    ) -> Result<(), HostKeyError> {
        let key_blob = decode_base64(key_base64)
            .map_err(|error| HostKeyError::InvalidKey(error.to_string()))?;
        if key_blob.is_empty() {
            return Err(HostKeyError::InvalidKey(
                "host key blob is empty".to_string(),
            ));
        }
        let mut host_present = false;
        let mut key_match = false;
        let mut revoked_match = false;
        for entry in &self.entries {
            if !entry_host_matches(entry, host, port) {
                continue;
            }
            let same_key =
                entry.key_type.eq_ignore_ascii_case(key_type) && entry.key_blob == key_blob;
            match entry.marker {
                KnownHostMarker::Revoked => {
                    if same_key {
                        revoked_match = true;
                    }
                }
                KnownHostMarker::PublicKey => {
                    host_present = true;
                    if same_key {
                        key_match = true;
                    }
                }
            }
        }
        if revoked_match {
            return Err(HostKeyError::RevokedKey {
                host: host.to_string(),
                port,
            });
        }
        if key_match {
            return Ok(());
        }
        if host_present {
            return Err(HostKeyError::KeyMismatch {
                host: host.to_string(),
                port,
            });
        }
        Err(HostKeyError::UnknownHost {
            host: host.to_string(),
            port,
        })
    }

    /// Strictly verify a server host key for a parsed [`HostSpec`].
    pub fn verify(
        &self,
        spec: &HostSpec,
        key_type: &str,
        key_base64: &str,
    ) -> Result<(), HostKeyError> {
        self.verify_key(&spec.host, spec.port, key_type, key_base64)
    }
}

/// Parse `known_hosts` text and verify one host key against it.
pub fn verify_host_key(
    known_hosts_text: &str,
    spec: &HostSpec,
    key_type: &str,
    key_base64: &str,
) -> Result<(), HostKeyError> {
    KnownHosts::parse(known_hosts_text).verify(spec, key_type, key_base64)
}

fn entry_host_matches(entry: &KnownHostEntry, host: &str, port: u16) -> bool {
    let target = pattern_target(host, port);
    let mut matched = false;
    let mut negated = false;
    for pattern in &entry.hosts {
        // Hashed host names are unsupported and must not match.
        if pattern.starts_with('|') {
            continue;
        }
        if let Some(negated_pattern) = pattern.strip_prefix('!') {
            if wildcard_match(negated_pattern, &target) {
                negated = true;
            }
        } else if wildcard_match(pattern, &target) {
            matched = true;
        }
    }
    matched && !negated
}

fn pattern_target(host: &str, port: u16) -> String {
    if port == DEFAULT_SSH_PORT {
        host.to_ascii_lowercase()
    } else {
        format!("[{}]:{port}", host.to_ascii_lowercase())
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let text: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

// ---------------------------------------------------------------------------
// Configuration and key-file checks
// ---------------------------------------------------------------------------

/// Configuration for [`SshTool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConfig {
    /// Whether `ssh_exec` is enabled (disabled by default; opt-in config
    /// wiring in the binary is separate).
    pub enabled: bool,
    /// Path to the `known_hosts` file used for strict host-key verification.
    pub known_hosts_file: PathBuf,
    /// Private key for public-key authentication (mode 0600 required).
    pub key_file: Option<PathBuf>,
    /// Overall operation timeout in seconds (default 15).
    pub timeout_secs: u64,
    /// Maximum combined stdout+stderr bytes returned (default 16 KiB).
    pub max_output_bytes: usize,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            known_hosts_file: default_known_hosts_path(),
            key_file: None,
            timeout_secs: 15,
            max_output_bytes: 16 * 1024,
        }
    }
}

/// `$HOME/.ssh/known_hosts` when `HOME` is set, otherwise `.ssh/known_hosts`.
pub fn default_known_hosts_path() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(".ssh").join("known_hosts"),
        _ => PathBuf::from(".ssh").join("known_hosts"),
    }
}

/// Require a private key file to be a regular file with no group/other
/// permission bits (i.e. 0600 or stricter).
#[cfg(unix)]
pub fn check_key_file_permissions(path: &Path) -> Result<(), SshError> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path).map_err(|error| {
        SshError::Io(format!("cannot stat key file {}: {error}", path.display()))
    })?;
    if !metadata.is_file() {
        return Err(SshError::InsecureKeyFile(format!(
            "key file {} is not a regular file",
            path.display()
        )));
    }
    let mode = metadata.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(SshError::InsecureKeyFile(format!(
            "key file {} has mode {mode:04o}; expected 0600 or stricter",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn check_key_file_permissions(_path: &Path) -> Result<(), SshError> {
    Err(SshError::InsecureKeyFile(
        "key file permission checks are only supported on Unix".to_string(),
    ))
}

// ---------------------------------------------------------------------------
// Tool executor
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshExecArgs {
    host: String,
    command: String,
}

fn ssh_exec_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "host": {
                "type": "string",
                "description": "SSH target as user@host[:port] (port defaults to 22; bracket IPv6 literals)"
            },
            "command": {
                "type": "string",
                "description": "Single remote command passed to the SSH exec channel as-is"
            }
        },
        "required": ["host", "command"],
        "additionalProperties": false
    })
}

/// `ToolExecutor` exposing `ssh_exec`.
///
/// Disabled unless [`SshConfig::enabled`] is set. With the default `ssh`
/// feature the call runs a real russh session; without it, calls are denied.
#[derive(Debug, Clone)]
pub struct SshTool {
    config: SshConfig,
}

impl SshTool {
    pub fn new(config: SshConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &SshConfig {
        &self.config
    }
}

impl ToolExecutor for SshTool {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec::new(
            "ssh_exec",
            "Execute one command on a remote SSH host with strict known_hosts verification, public-key authentication and bounded output.",
            ssh_exec_parameters(),
        )]
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        match name {
            "ssh_exec" => execute_ssh(&self.config, arguments_json),
            other => ToolOutcome::Denied(format!("tool `{other}` is not available")),
        }
    }
}

fn execute_ssh(config: &SshConfig, arguments_json: &str) -> ToolOutcome {
    if arguments_json.len() > MAX_ARGS_BYTES {
        return ToolOutcome::Err(format!("ssh_exec arguments exceed {MAX_ARGS_BYTES} bytes"));
    }
    let args: SshExecArgs = match serde_json::from_str(arguments_json) {
        Ok(args) => args,
        Err(error) => {
            return ToolOutcome::Err(format!("invalid ssh_exec arguments: {error}"));
        }
    };
    let spec = match parse_host_spec(&args.host) {
        Ok(spec) => spec,
        Err(error) => return ToolOutcome::Err(format!("invalid ssh_exec host: {error}")),
    };
    if args.command.trim().is_empty() {
        return ToolOutcome::Err("ssh_exec command must not be empty".to_string());
    }
    if args.command.len() > MAX_COMMAND_BYTES {
        return ToolOutcome::Err(format!(
            "ssh_exec command exceeds {MAX_COMMAND_BYTES} bytes"
        ));
    }
    if args.command.contains('\0') {
        return ToolOutcome::Err("ssh_exec command must not contain NUL".to_string());
    }
    if !config.enabled {
        return ToolOutcome::Denied("ssh tool is disabled".to_string());
    }
    #[cfg(not(feature = "ssh"))]
    {
        let _ = spec;
        ToolOutcome::Denied(SSH_BACKEND_UNAVAILABLE.to_string())
    }
    #[cfg(feature = "ssh")]
    backend::execute(config, spec, args.command)
}

#[cfg(feature = "ssh")]
mod backend {
    use super::*;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    use russh::client::{self, Handler};
    use russh::keys::{load_secret_key, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
    use russh::{ChannelMsg, Disconnect};
    use tokio::net::TcpStream;
    use tokio::time::{timeout, Instant};

    #[derive(Debug)]
    struct ExecResult {
        exit_code: Option<u32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        timed_out: bool,
        truncated: bool,
    }

    struct StrictHostKeyHandler {
        spec: HostSpec,
        known_hosts: KnownHosts,
        refusal: Arc<Mutex<Option<String>>>,
    }

    impl Handler for StrictHostKeyHandler {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            server_public_key: &PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            match server_public_key {
                PublicKeyOrCertificate::PublicKey { key, .. } => {
                    match verify_host_public_key(&self.known_hosts, &self.spec, key) {
                        Ok(()) => Ok(true),
                        Err(error) => {
                            if let Ok(mut slot) = self.refusal.lock() {
                                *slot = Some(error.to_string());
                            }
                            Ok(false)
                        }
                    }
                }
                PublicKeyOrCertificate::Certificate(_) => {
                    // Only pinned plain host keys in known_hosts are trusted.
                    if let Ok(mut slot) = self.refusal.lock() {
                        *slot = Some(
                            "host certificates are not accepted; pin the host key in known_hosts"
                                .to_string(),
                        );
                    }
                    Ok(false)
                }
            }
        }
    }

    pub(super) fn verify_host_public_key(
        known_hosts: &KnownHosts,
        spec: &HostSpec,
        key: &russh::keys::ssh_key::PublicKey,
    ) -> Result<(), HostKeyError> {
        let key_type = key.algorithm().as_str().to_string();
        let blob = key
            .to_bytes()
            .map_err(|error| HostKeyError::InvalidKey(error.to_string()))?;
        let key_base64 = encode_base64(&blob);
        known_hosts.verify(spec, &key_type, &key_base64)
    }

    struct Capture {
        max_bytes: usize,
        total: usize,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        truncated: bool,
        exit_code: Option<u32>,
    }

    impl Capture {
        fn new(max_bytes: usize) -> Self {
            Self {
                max_bytes,
                total: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
                truncated: false,
                exit_code: None,
            }
        }

        fn push(&mut self, data: &[u8], stderr: bool) {
            if data.is_empty() {
                return;
            }
            let remaining = self.max_bytes.saturating_sub(self.total);
            let take = data.len().min(remaining);
            if take > 0 {
                if stderr {
                    self.stderr.extend_from_slice(&data[..take]);
                } else {
                    self.stdout.extend_from_slice(&data[..take]);
                }
                self.total += take;
            }
            if take < data.len() {
                self.truncated = true;
            }
        }

        fn snapshot(&self, timed_out: bool) -> ExecResult {
            ExecResult {
                exit_code: self.exit_code,
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
                timed_out,
                truncated: self.truncated,
            }
        }
    }

    pub(super) fn execute(config: &SshConfig, spec: HostSpec, command: String) -> ToolOutcome {
        let known_hosts = match KnownHosts::load(&config.known_hosts_file) {
            Ok(known_hosts) => known_hosts,
            Err(error) => {
                return ToolOutcome::Err(format!("ssh_exec failed: {error}"));
            }
        };
        if !known_hosts.has_host(&spec.host, spec.port) {
            let error = HostKeyError::UnknownHost {
                host: spec.host.clone(),
                port: spec.port,
            };
            return ToolOutcome::Denied(format!("ssh_exec refused: {error}"));
        }
        let Some(key_path) = config.key_file.as_deref() else {
            return ToolOutcome::Denied(
                "ssh_exec refused: no key_file configured for public-key authentication"
                    .to_string(),
            );
        };
        if let Err(error) = check_key_file_permissions(key_path) {
            return match error {
                SshError::Io(message) => ToolOutcome::Err(format!("ssh_exec failed: {message}")),
                other => ToolOutcome::Denied(format!("ssh_exec refused: {other}")),
            };
        }
        let key = match load_secret_key(key_path, None) {
            Ok(key) => Arc::new(key),
            Err(russh::keys::Error::KeyIsEncrypted) => {
                return ToolOutcome::Denied(
                    "ssh_exec refused: passphrase-protected key files are not supported"
                        .to_string(),
                );
            }
            Err(error) => {
                return ToolOutcome::Err(format!(
                    "ssh_exec failed: cannot load key file {}: {error}",
                    key_path.display()
                ));
            }
        };

        let refusal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let timeout_secs = config.timeout_secs.max(1);
        let max_output_bytes = config.max_output_bytes;

        // Dedicated worker thread + own current-thread runtime: the sync
        // ToolExecutor may itself be called from inside a Tokio runtime.
        let (tx, rx) = mpsc::sync_channel(1);
        let worker_refusal = refusal.clone();
        let worker = std::thread::Builder::new()
            .name("pico-ssh".to_string())
            .spawn(move || {
                let result = run_worker(
                    spec,
                    command,
                    known_hosts,
                    key,
                    worker_refusal,
                    timeout_secs,
                    max_output_bytes,
                );
                let _ = tx.send(result);
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                return ToolOutcome::Err(format!("ssh_exec failed: cannot spawn worker: {error}"));
            }
        };
        let result = match rx.recv() {
            Ok(result) => result,
            Err(_) => {
                let _ = worker.join();
                return ToolOutcome::Err(
                    "ssh_exec failed: SSH worker thread terminated unexpectedly".to_string(),
                );
            }
        };
        let _ = worker.join();

        match result {
            Ok(result) => {
                let output = json!({
                    "exit_code": result.exit_code,
                    "stdout": String::from_utf8_lossy(&result.stdout),
                    "stderr": String::from_utf8_lossy(&result.stderr),
                    "timed_out": result.timed_out,
                    "truncated": result.truncated,
                });
                ToolOutcome::Ok(output.to_string())
            }
            Err(error) => {
                let refusal_reason = refusal.lock().ok().and_then(|mut slot| slot.take());
                match refusal_reason {
                    Some(reason) => ToolOutcome::Denied(format!("ssh_exec refused: {reason}")),
                    None => ToolOutcome::Err(format!("ssh_exec failed: {error}")),
                }
            }
        }
    }

    fn run_worker(
        spec: HostSpec,
        command: String,
        known_hosts: KnownHosts,
        key: Arc<PrivateKey>,
        refusal: Arc<Mutex<Option<String>>>,
        timeout_secs: u64,
        max_output_bytes: usize,
    ) -> Result<ExecResult, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("failed to start SSH runtime: {error}"))?;
        runtime.block_on(run_session(
            spec,
            command,
            known_hosts,
            key,
            refusal,
            timeout_secs,
            max_output_bytes,
        ))
    }

    async fn run_session(
        spec: HostSpec,
        command: String,
        known_hosts: KnownHosts,
        key: Arc<PrivateKey>,
        refusal: Arc<Mutex<Option<String>>>,
        timeout_secs: u64,
        max_output_bytes: usize,
    ) -> Result<ExecResult, String> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let remaining = |deadline: Instant| {
            deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO)
        };
        let capture = Arc::new(Mutex::new(Capture::new(max_output_bytes)));

        let handler = StrictHostKeyHandler {
            spec: spec.clone(),
            known_hosts,
            refusal: refusal.clone(),
        };
        let connect_spec = spec.clone();
        let connect_fut = async move {
            let addrs: Vec<_> =
                tokio::net::lookup_host((connect_spec.host.as_str(), connect_spec.port))
                    .await
                    .map_err(|error| {
                        format!("DNS resolution failed for `{}`: {error}", connect_spec.host)
                    })?
                    .collect();
            if addrs.is_empty() {
                return Err(format!(
                    "DNS resolution returned no addresses for `{}`",
                    connect_spec.host
                ));
            }
            let mut stream = None;
            let mut last_error = None;
            for addr in addrs {
                match TcpStream::connect(addr).await {
                    Ok(connected) => {
                        stream = Some(connected);
                        break;
                    }
                    Err(error) => last_error = Some(error),
                }
            }
            let stream = stream.ok_or_else(|| match last_error {
                Some(error) => format!("TCP connect failed: {error}"),
                None => "TCP connect failed".to_string(),
            })?;
            let config = Arc::new(client::Config::default());
            client::connect_stream(config, stream, handler)
                .await
                .map_err(|error| error.to_string())
        };
        let mut session = match timeout(remaining(deadline), connect_fut).await {
            Ok(Ok(session)) => session,
            Ok(Err(error)) => {
                if let Some(reason) = refusal.lock().ok().and_then(|mut slot| slot.take()) {
                    return Err(reason);
                }
                return Err(format!("SSH handshake failed: {error}"));
            }
            Err(_) => {
                return Ok(capture
                    .lock()
                    .map(|cap| cap.snapshot(true))
                    .unwrap_or(ExecResult {
                        exit_code: None,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        timed_out: true,
                        truncated: false,
                    }));
            }
        };

        let auth_fut = async {
            let rsa_hash = session
                .best_supported_rsa_hash()
                .await
                .map_err(|error| error.to_string())?
                .flatten();
            let result = session
                .authenticate_publickey(
                    spec.user.clone(),
                    PrivateKeyWithHashAlg::new(key, rsa_hash),
                )
                .await
                .map_err(|error| error.to_string())?;
            if !result.success() {
                return Err("public key authentication failed".to_string());
            }
            Ok::<(), String>(())
        };
        match timeout(remaining(deadline), auth_fut).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = timeout(
                    Duration::from_secs(1),
                    session.disconnect(Disconnect::ByApplication, "", "auth failed"),
                )
                .await;
                return Err(format!("SSH authentication failed: {error}"));
            }
            Err(_) => {
                let _ = timeout(
                    Duration::from_secs(1),
                    session.disconnect(Disconnect::ByApplication, "", "timeout"),
                )
                .await;
                return Ok(capture
                    .lock()
                    .map(|cap| cap.snapshot(true))
                    .unwrap_or(ExecResult {
                        exit_code: None,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        timed_out: true,
                        truncated: false,
                    }));
            }
        }

        let exec_fut = async {
            let mut channel = session
                .channel_open_session()
                .await
                .map_err(|error| error.to_string())?;
            channel
                .exec(false, command.into_bytes())
                .await
                .map_err(|error| error.to_string())?;
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Data { data }) => {
                        if let Ok(mut cap) = capture.lock() {
                            cap.push(&data, false);
                        }
                    }
                    Some(ChannelMsg::ExtendedData { data, ext }) => {
                        if let Ok(mut cap) = capture.lock() {
                            cap.push(&data, ext == 1);
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        if let Ok(mut cap) = capture.lock() {
                            cap.exit_code = Some(exit_status);
                        }
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
            let _ = channel.close().await;
            Ok::<(), String>(())
        };
        let timed_out = match timeout(remaining(deadline), exec_fut).await {
            Ok(Ok(())) => {
                let _ = timeout(
                    Duration::from_secs(1),
                    session.disconnect(Disconnect::ByApplication, "", "done"),
                )
                .await;
                false
            }
            Ok(Err(error)) => {
                let _ = timeout(
                    Duration::from_secs(1),
                    session.disconnect(Disconnect::ByApplication, "", "exec failed"),
                )
                .await;
                return Err(format!("SSH exec failed: {error}"));
            }
            Err(_) => {
                let _ = timeout(
                    Duration::from_secs(1),
                    session.disconnect(Disconnect::ByApplication, "", "timeout"),
                )
                .await;
                true
            }
        };

        let cap = capture
            .lock()
            .map_err(|_| "ssh capture lock poisoned".to_string())?;
        Ok(cap.snapshot(timed_out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const ED25519_KEY: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
    const OTHER_ED25519_KEY: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIDIfeY+ggRmcR7EwomNgX74Ez3/SOJmPt4oSLEwf1fBn";
    const RSA_KEY: &str = "c3NoLXJzYQAAAAdzc2gtcnNhAAAAAwEAAQ==";

    fn spec(host: &str) -> HostSpec {
        HostSpec::parse(host).expect("valid host spec")
    }

    #[test]
    fn host_spec_parses_user_host_port() {
        let parsed = parse_host_spec("alice@example.com:2222").unwrap();
        assert_eq!(
            parsed,
            HostSpec {
                user: "alice".to_string(),
                host: "example.com".to_string(),
                port: 2222,
            }
        );
    }

    #[test]
    fn host_spec_defaults_port_to_22() {
        let parsed = spec("bob@server.internal");
        assert_eq!(parsed.user, "bob");
        assert_eq!(parsed.host, "server.internal");
        assert_eq!(parsed.port, 22);
    }

    #[test]
    fn host_spec_supports_bracketed_ipv6() {
        let parsed = spec("deploy@[2001:db8::1]:2200");
        assert_eq!(parsed.user, "deploy");
        assert_eq!(parsed.host, "2001:db8::1");
        assert_eq!(parsed.port, 2200);

        let default_port = spec("deploy@[::1]");
        assert_eq!(default_port.host, "::1");
        assert_eq!(default_port.port, 22);
    }

    #[test]
    fn host_spec_rejects_invalid_targets() {
        for bad in [
            "",
            "example.com",
            "@example.com",
            "alice@",
            "alice@example.com:0",
            "alice@example.com:70000",
            "alice@example.com:22x",
            "alice@example.com:",
            "alice@@example.com",
            "alice@2001:db8::1",
            "alice@[2001:db8::1",
            "alice@exa mple.com",
            "alice@-bad.example.com",
            "alice@example.com:22\n",
            "al ice@example.com",
        ] {
            assert!(parse_host_spec(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn known_hosts_parses_and_matches_default_port() {
        let known_hosts = format!(
            "# comment\n\n\
             example.com,www.example.com ssh-ed25519 {ED25519_KEY} prod host\n\
             [example.com]:2222 ssh-ed25519 {ED25519_KEY}\n\
             malformed line\n\
             @cert-authority example.com ssh-ed25519 {ED25519_KEY}\n"
        );
        let parsed = KnownHosts::parse(&known_hosts);
        assert_eq!(parsed.entries().len(), 2);
        assert_eq!(parsed.entries()[0].line, 3);
        assert_eq!(parsed.entries()[0].comment.as_deref(), Some("prod host"));
        assert_eq!(parsed.entries()[1].line, 4);

        let by_name = spec("alice@example.com");
        assert!(parsed.verify(&by_name, "ssh-ed25519", ED25519_KEY).is_ok());
        let by_alias = spec("alice@www.example.com");
        assert!(parsed.verify(&by_alias, "ssh-ed25519", ED25519_KEY).is_ok());
        let by_port = spec("alice@example.com:2222");
        assert!(parsed.verify(&by_port, "ssh-ed25519", ED25519_KEY).is_ok());
        // Bare host does not authorize a non-default port.
        let wrong_port = parsed.verify_key("example.com", 2200, "ssh-ed25519", ED25519_KEY);
        assert!(matches!(wrong_port, Err(HostKeyError::UnknownHost { .. })));
    }

    #[test]
    fn known_hosts_rejects_unknown_host() {
        let text = format!("example.com ssh-ed25519 {ED25519_KEY}\n");
        let parsed = KnownHosts::parse(&text);
        let err = parsed
            .verify(&spec("alice@other.example"), "ssh-ed25519", ED25519_KEY)
            .unwrap_err();
        assert!(matches!(err, HostKeyError::UnknownHost { .. }));
    }

    #[test]
    fn known_hosts_rejects_key_mismatch_and_wrong_type() {
        let text = format!(
            "example.com ssh-ed25519 {ED25519_KEY}\n\
             rsa.example.com ssh-rsa {RSA_KEY}\n"
        );
        let parsed = KnownHosts::parse(&text);

        let mismatch = parsed
            .verify(&spec("alice@example.com"), "ssh-ed25519", RSA_KEY)
            .unwrap_err();
        assert!(matches!(mismatch, HostKeyError::KeyMismatch { .. }));

        let wrong_type = parsed
            .verify(&spec("alice@example.com"), "ssh-rsa", ED25519_KEY)
            .unwrap_err();
        assert!(matches!(wrong_type, HostKeyError::KeyMismatch { .. }));

        // Matching key type and blob on a port-qualified host succeeds.
        let rsa_spec = spec("alice@rsa.example.com");
        assert!(parsed.verify(&rsa_spec, "ssh-rsa", RSA_KEY).is_ok());
    }

    #[test]
    fn known_hosts_wildcards_and_negation() {
        let text = format!(
            "*.example.com,!bad.example.com ssh-ed25519 {ED25519_KEY}\n\
             [*.example.com]:2222 ssh-ed25519 {ED25519_KEY}\n"
        );
        let parsed = KnownHosts::parse(&text);

        assert!(parsed
            .verify(&spec("alice@good.example.com"), "ssh-ed25519", ED25519_KEY)
            .is_ok());
        let excluded = parsed
            .verify(&spec("alice@bad.example.com"), "ssh-ed25519", ED25519_KEY)
            .unwrap_err();
        assert!(matches!(excluded, HostKeyError::UnknownHost { .. }));
        assert!(parsed
            .verify(
                &spec("alice@good.example.com:2222"),
                "ssh-ed25519",
                ED25519_KEY
            )
            .is_ok());
    }

    #[test]
    fn known_hosts_revoked_key_is_rejected() {
        let text = format!(
            "example.com ssh-ed25519 {ED25519_KEY}\n\
             @revoked example.com ssh-ed25519 {ED25519_KEY}\n"
        );
        let parsed = KnownHosts::parse(&text);
        let err = parsed
            .verify(&spec("alice@example.com"), "ssh-ed25519", ED25519_KEY)
            .unwrap_err();
        assert!(matches!(err, HostKeyError::RevokedKey { .. }));
    }

    #[test]
    fn known_hosts_hashed_and_cert_authority_entries_never_accept() {
        let text = format!(
            "|1|abcdefghijklmnopqrstuvwxyz=|1234567890123456789012345678901234567890= ssh-ed25519 {ED25519_KEY}\n\
             @cert-authority example.com ssh-ed25519 {ED25519_KEY}\n"
        );
        let parsed = KnownHosts::parse(&text);
        assert!(parsed.entries().is_empty());
        let err = parsed
            .verify(&spec("alice@example.com"), "ssh-ed25519", ED25519_KEY)
            .unwrap_err();
        assert!(matches!(err, HostKeyError::UnknownHost { .. }));
    }

    #[test]
    fn known_hosts_rejects_invalid_key_material() {
        let parsed = KnownHosts::parse(&format!("example.com ssh-ed25519 {ED25519_KEY}\n"));
        let err = parsed
            .verify(
                &spec("alice@example.com"),
                "ssh-ed25519",
                "***not-base64***",
            )
            .unwrap_err();
        assert!(matches!(err, HostKeyError::InvalidKey(_)));
    }

    #[test]
    fn fingerprint_matches_openssh_format() {
        // SHA-256 of the empty input, base64 without padding.
        assert_eq!(
            fingerprint_sha256(b""),
            "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"
        );
        let blob = decode_base64(ED25519_KEY).unwrap();
        let expected = fingerprint_sha256(&blob);
        assert!(expected.starts_with("SHA256:"));
        assert!(!expected.contains('='));
        assert_eq!(fingerprint_base64(ED25519_KEY).unwrap(), expected);
        assert!(fingerprint_base64("not base64").is_err());
        // Exact regression value for the fixture key.
        assert_eq!(
            expected,
            "SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU"
        );
    }

    #[test]
    fn config_defaults() {
        let config = SshConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.timeout_secs, 15);
        assert_eq!(config.max_output_bytes, 16 * 1024);
        assert!(config.key_file.is_none());
        assert!(config.known_hosts_file.ends_with(".ssh/known_hosts"));
    }

    #[test]
    fn key_file_permissions_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("id_ed25519");
        fs::write(&key_path, "dummy").unwrap();

        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_key_file_permissions(&key_path).is_ok());

        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(check_key_file_permissions(&key_path).is_ok());

        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = check_key_file_permissions(&key_path).unwrap_err();
        assert!(matches!(err, SshError::InsecureKeyFile(_)));

        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(check_key_file_permissions(&key_path).is_err());

        assert!(check_key_file_permissions(dir.path()).is_err());
        assert!(check_key_file_permissions(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn ssh_tool_exposes_spec_and_denies_when_disabled() {
        let mut tool = SshTool::new(SshConfig::default());
        let specs = tool.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "ssh_exec");
        let params = &specs[0].parameters;
        assert_eq!(params["required"], json!(["host", "command"]));
        assert_eq!(params["additionalProperties"], json!(false));

        let valid = json!({"host": "alice@example.com:2222", "command": "uname -a"}).to_string();
        let outcome = tool.execute("ssh_exec", &valid);
        assert_eq!(
            outcome,
            ToolOutcome::Denied("ssh tool is disabled".to_string())
        );

        let bad_host = json!({"host": "not-a-host", "command": "id"}).to_string();
        assert!(matches!(
            tool.execute("ssh_exec", &bad_host),
            ToolOutcome::Err(_)
        ));

        let empty_command = json!({"host": "alice@example.com", "command": "  "}).to_string();
        assert!(matches!(
            tool.execute("ssh_exec", &empty_command),
            ToolOutcome::Err(_)
        ));

        let unknown_field =
            json!({"host": "alice@example.com", "command": "id", "extra": true}).to_string();
        assert!(matches!(
            tool.execute("ssh_exec", &unknown_field),
            ToolOutcome::Err(_)
        ));

        assert!(matches!(
            tool.execute("other_tool", "{}"),
            ToolOutcome::Denied(_)
        ));
    }

    fn enabled_config(dir: &Path, known_hosts: &str) -> SshConfig {
        let known_hosts_path = dir.join("known_hosts");
        fs::write(&known_hosts_path, known_hosts).unwrap();
        SshConfig {
            enabled: true,
            known_hosts_file: known_hosts_path,
            key_file: None,
            timeout_secs: 1,
            max_output_bytes: 1024,
        }
    }

    #[test]
    fn ssh_refuses_unknown_host_before_network() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled_config(
            dir.path(),
            &format!("example.com ssh-ed25519 {ED25519_KEY}\n"),
        );
        let mut tool = SshTool::new(config);
        let args = json!({"host": "alice@other.example", "command": "id"}).to_string();
        let outcome = tool.execute("ssh_exec", &args);
        match outcome {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("not present in known_hosts"), "{reason}")
            }
            other => panic!("expected unknown-host denial, got {other:?}"),
        }
    }

    #[test]
    fn ssh_refuses_host_key_mismatch_and_revoked_entries() {
        let text = format!(
            "example.com ssh-ed25519 {ED25519_KEY}\n\
             revoked.example ssh-ed25519 {ED25519_KEY}\n\
             @revoked revoked.example ssh-ed25519 {ED25519_KEY}\n"
        );
        let parsed = KnownHosts::parse(&text);
        let by_name = spec("alice@example.com");
        let good_key =
            russh::keys::ssh_key::PublicKey::from_openssh(&format!("ssh-ed25519 {ED25519_KEY}"))
                .unwrap();
        let other_key = russh::keys::ssh_key::PublicKey::from_openssh(&format!(
            "ssh-ed25519 {OTHER_ED25519_KEY}"
        ))
        .unwrap();

        assert!(matches!(
            super::backend::verify_host_public_key(&parsed, &by_name, &good_key),
            Ok(())
        ));
        assert!(matches!(
            super::backend::verify_host_public_key(&parsed, &by_name, &other_key),
            Err(HostKeyError::KeyMismatch { .. })
        ));
        let revoked = spec("alice@revoked.example");
        assert!(matches!(
            super::backend::verify_host_public_key(&parsed, &revoked, &good_key),
            Err(HostKeyError::RevokedKey { .. })
        ));
    }

    /// In-process loopback russh SSH server for end-to-end tests.
    #[cfg(feature = "ssh")]
    mod loopback {
        use super::*;
        use std::net::SocketAddr;
        use std::sync::Arc;
        use std::time::Duration;

        use russh::keys::{Algorithm, PrivateKey};
        use russh::server::{
            self, Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey,
        };
        use russh::{Channel, ChannelId};
        use tokio::net::TcpListener;

        pub struct TestServer {
            pub port: u16,
            pub host_key: PrivateKey,
            pub client_key: PrivateKey,
        }

        #[derive(Clone)]
        struct TestHandler {
            authorized: russh::keys::ssh_key::PublicKey,
        }

        impl server::Server for TestHandler {
            type Handler = Self;

            fn new_client(&mut self, _: Option<SocketAddr>) -> Self {
                self.clone()
            }
        }

        impl server::Handler for TestHandler {
            type Error = russh::Error;

            async fn auth_publickey(
                &mut self,
                _user: &str,
                key: VerifiedPublicKey<'_>,
            ) -> Result<Auth, Self::Error> {
                let offered = key.public_key.to_bytes().ok();
                let expected = self.authorized.to_bytes().ok();
                if offered.is_some() && offered == expected {
                    Ok(Auth::Accept)
                } else {
                    Ok(Auth::reject())
                }
            }

            async fn channel_open_session(
                &mut self,
                _channel: Channel<Msg>,
                reply: ChannelOpenHandle,
                _session: &mut Session,
            ) -> Result<(), Self::Error> {
                reply.accept().await;
                Ok(())
            }

            async fn exec_request(
                &mut self,
                channel: ChannelId,
                data: &[u8],
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                session.channel_success(channel)?;
                let command = String::from_utf8_lossy(data).into_owned();
                let handle = session.handle();
                tokio::spawn(async move {
                    let status = if command.starts_with("sleep") {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        0
                    } else if command == "big" {
                        let _ = handle.data(channel, vec![b'A'; 4096]).await;
                        0
                    } else {
                        let _ = handle
                            .data(channel, b"hello from loopback\n".to_vec())
                            .await;
                        let _ = handle
                            .extended_data(channel, 1, b"warn from loopback\n".to_vec())
                            .await;
                        7
                    };
                    let _ = handle.exit_status_request(channel, status).await;
                    let _ = handle.eof(channel).await;
                    let _ = handle.close(channel).await;
                });
                Ok(())
            }
        }

        pub fn start() -> TestServer {
            let mut rng = rand::rng();
            let host_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).unwrap();
            let client_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).unwrap();
            let authorized = client_key.public_key().clone();
            let server_key = host_key.clone();

            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("loopback-ssh".to_string())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    runtime.block_on(async move {
                        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                        let port = listener.local_addr().unwrap().port();
                        tx.send(port).unwrap();
                        let config = Arc::new(server::Config {
                            keys: vec![server_key],
                            auth_rejection_time: Duration::from_millis(20),
                            ..Default::default()
                        });
                        let mut server = TestHandler { authorized };
                        let _ = server.run_on_socket(config, &listener).await;
                    });
                })
                .unwrap();
            let port = rx.recv().unwrap();
            TestServer {
                port,
                host_key,
                client_key,
            }
        }

        pub fn known_hosts_line(key: &PrivateKey, port: u16) -> String {
            let public = key.public_key();
            let blob = public.to_bytes().unwrap();
            format!(
                "[127.0.0.1]:{port} {} {}",
                public.algorithm().as_str(),
                encode_base64(&blob)
            )
        }

        pub fn write_client_key(key: &PrivateKey, dir: &Path) -> PathBuf {
            let path = dir.join("id_ed25519");
            let pem = key
                .to_openssh(russh::keys::ssh_key::LineEnding::LF)
                .unwrap();
            fs::write(&path, pem.as_bytes()).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            path
        }

        pub fn config(dir: &Path, known_hosts: &str, key: &PrivateKey) -> SshConfig {
            let known_hosts_path = dir.join("known_hosts");
            fs::write(&known_hosts_path, known_hosts).unwrap();
            SshConfig {
                enabled: true,
                known_hosts_file: known_hosts_path,
                key_file: Some(write_client_key(key, dir)),
                timeout_secs: 5,
                max_output_bytes: 1024,
            }
        }

        pub fn parse_ok(outcome: ToolOutcome) -> Value {
            match outcome {
                ToolOutcome::Ok(text) => serde_json::from_str(&text).unwrap(),
                other => panic!("expected Ok, got {other:?}"),
            }
        }
    }

    #[cfg(feature = "ssh")]
    #[test]
    fn loopback_ssh_exec_succeeds_with_exit_code_stdout_stderr() {
        let server = loopback::start();
        let dir = tempfile::tempdir().unwrap();
        let config = loopback::config(
            dir.path(),
            &loopback::known_hosts_line(&server.host_key, server.port),
            &server.client_key,
        );
        let mut tool = SshTool::new(config);
        let args = json!({
            "host": format!("alice@127.0.0.1:{}", server.port),
            "command": "run",
        })
        .to_string();
        let output = loopback::parse_ok(tool.execute("ssh_exec", &args));
        assert_eq!(output["exit_code"], json!(7));
        assert_eq!(output["stdout"], json!("hello from loopback\n"));
        assert_eq!(output["stderr"], json!("warn from loopback\n"));
        assert_eq!(output["timed_out"], json!(false));
        assert_eq!(output["truncated"], json!(false));
    }

    #[cfg(feature = "ssh")]
    #[test]
    fn loopback_ssh_refuses_host_key_mismatch() {
        let server = loopback::start();
        let dir = tempfile::tempdir().unwrap();
        // Pin a different ed25519 host key for the same host:port.
        let other_key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let config = loopback::config(
            dir.path(),
            &loopback::known_hosts_line(&other_key, server.port),
            &server.client_key,
        );
        let mut tool = SshTool::new(config);
        let args = json!({
            "host": format!("alice@127.0.0.1:{}", server.port),
            "command": "run",
        })
        .to_string();
        let outcome = tool.execute("ssh_exec", &args);
        let message = match outcome {
            ToolOutcome::Denied(reason) => reason,
            // The handshake records the refusal inside the worker and it may
            // surface as an error; either way no session is established.
            ToolOutcome::Err(reason) => reason,
            other => panic!("expected host-key mismatch refusal, got {other:?}"),
        };
        assert!(message.contains("does not match known_hosts"), "{message}");
    }

    #[cfg(feature = "ssh")]
    #[test]
    fn loopback_ssh_refuses_unknown_host() {
        let server = loopback::start();
        let dir = tempfile::tempdir().unwrap();
        // known_hosts only pins a different host.
        let config = loopback::config(
            dir.path(),
            &format!("other.example ssh-ed25519 {ED25519_KEY}\n"),
            &server.client_key,
        );
        let mut tool = SshTool::new(config);
        let args = json!({
            "host": format!("alice@127.0.0.1:{}", server.port),
            "command": "run",
        })
        .to_string();
        match tool.execute("ssh_exec", &args) {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("not present in known_hosts"), "{reason}")
            }
            other => panic!("expected unknown-host denial, got {other:?}"),
        }
    }

    #[cfg(feature = "ssh")]
    #[test]
    fn loopback_ssh_exec_times_out_on_sleeping_command() {
        let server = loopback::start();
        let dir = tempfile::tempdir().unwrap();
        let mut config = loopback::config(
            dir.path(),
            &loopback::known_hosts_line(&server.host_key, server.port),
            &server.client_key,
        );
        config.timeout_secs = 1;
        let mut tool = SshTool::new(config);
        let args = json!({
            "host": format!("alice@127.0.0.1:{}", server.port),
            "command": "sleep 30",
        })
        .to_string();
        let output = loopback::parse_ok(tool.execute("ssh_exec", &args));
        assert_eq!(output["timed_out"], json!(true));
        assert_eq!(output["exit_code"], json!(null));
    }

    #[cfg(feature = "ssh")]
    #[test]
    fn loopback_ssh_exec_truncates_output_at_max_output_bytes() {
        let server = loopback::start();
        let dir = tempfile::tempdir().unwrap();
        let mut config = loopback::config(
            dir.path(),
            &loopback::known_hosts_line(&server.host_key, server.port),
            &server.client_key,
        );
        config.max_output_bytes = 64;
        let mut tool = SshTool::new(config);
        let args = json!({
            "host": format!("alice@127.0.0.1:{}", server.port),
            "command": "big",
        })
        .to_string();
        let output = loopback::parse_ok(tool.execute("ssh_exec", &args));
        assert_eq!(output["truncated"], json!(true));
        assert_eq!(output["exit_code"], json!(0));
        assert_eq!(output["stdout"].as_str().unwrap().len(), 64);
        assert_eq!(output["stdout"].as_str().unwrap(), "A".repeat(64));
    }

    #[test]
    fn ssh_refuses_bad_key_permissions_and_missing_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("id_ed25519");
        fs::write(&key_path, "dummy").unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        let mut config = enabled_config(
            dir.path(),
            &format!("example.com ssh-ed25519 {ED25519_KEY}\n"),
        );
        config.key_file = Some(key_path.clone());
        let mut tool = SshTool::new(config);
        let args = json!({"host": "alice@example.com", "command": "id"}).to_string();
        match tool.execute("ssh_exec", &args) {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("mode 0644"), "{reason}")
            }
            other => panic!("expected key-permission denial, got {other:?}"),
        }

        let config = enabled_config(
            dir.path(),
            &format!("example.com ssh-ed25519 {ED25519_KEY}\n"),
        );
        let mut tool = SshTool::new(config);
        match tool.execute("ssh_exec", &args) {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("no key_file configured"), "{reason}")
            }
            other => panic!("expected missing-key denial, got {other:?}"),
        }
    }
}
