//! Native SSH client support (Addendum v8, P1).
//!
//! **Backend status: blocked on pure-Rust feasibility.** `russh` (checked
//! 0.63.1 and 0.66.2) has no pure-Rust crypto backend: both versions emit a
//! `compile_error!` unless one of the `ring` or `aws-lc-rs` features is
//! selected, and both backends compile and link C/assembly code through `cc`
//! (`ring` / `aws-lc-sys`). Per Addendum v8, the dependency was **not** added
//! and `crates/pico-tools/Cargo.toml` was left unchanged.
//!
//! This module therefore ships the pure, network-free parts that a future
//! pure-Rust backend (or an accepted C-backed feature) can build on:
//!
//! * [`HostSpec`] / [`parse_host_spec`]: `user@host[:port]` parsing, including
//!   bracketed IPv6 literals, with port 22 as the default.
//! * [`KnownHosts`] / [`parse_known_hosts`]: `known_hosts` parsing and strict
//!   host-key matching by host pattern + port + key type + decoded key blob.
//!   Wildcards and negated patterns are supported; hashed host names are
//!   intentionally unsupported and never match (fail closed); `@revoked` keys
//!   are rejected; `@cert-authority` lines are ignored rather than trusted.
//! * [`fingerprint_sha256`] / [`fingerprint_base64`]: OpenSSH
//!   `SHA256:<base64-no-padding>` fingerprint formatting.
//! * [`check_key_file_permissions`]: private-key file check (regular file,
//!   no group/other permission bits).
//! * [`SshConfig`] with the documented defaults and [`SshTool`], which
//!   advertises the `ssh_exec` tool spec and returns
//!   `Denied("ssh feature not built (no pure-Rust SSH backend)")` for valid
//!   calls because no backend is compiled.
//!
//! The intended execution contract once a pure-Rust backend exists: one
//! `exec` channel, the remote command passed as-is (no local shell
//! expansion), host key required in `known_hosts` (never auto-accept), key
//! authentication from `key_file` (mode 0600), combined stdout/stderr bounded
//! by `max_output_bytes`, overall timeout `timeout_secs`, channel closed on
//! completion or timeout.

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
    /// Path to the `known_hosts` file used for strict host-key verification.
    pub known_hosts_file: PathBuf,
    /// Optional private key for public-key authentication.
    pub key_file: Option<PathBuf>,
    /// Overall operation timeout in seconds (default 15).
    pub timeout_secs: u64,
    /// Maximum combined stdout+stderr bytes returned (default 16 KiB).
    pub max_output_bytes: usize,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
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
/// No SSH backend is compiled in (see module docs), so valid calls return
/// `ToolOutcome::Denied("ssh feature not built (no pure-Rust SSH backend)")`.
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
            "Execute one command on a remote SSH host with pinned known_hosts verification and bounded output. Requires an optional pure-Rust SSH backend that is not built in this binary.",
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
    if let Err(error) = parse_host_spec(&args.host) {
        return ToolOutcome::Err(format!("invalid ssh_exec host: {error}"));
    }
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
    // Configuration is kept validated and ready for a future pure-Rust
    // backend (known_hosts path, key_file 0600 check, timeout, output cap).
    let _ = &config;
    ToolOutcome::Denied(SSH_BACKEND_UNAVAILABLE.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const ED25519_KEY: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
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
    fn ssh_tool_exposes_spec_and_denies_when_backend_missing() {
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
            ToolOutcome::Denied("ssh feature not built (no pure-Rust SSH backend)".to_string())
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
}
