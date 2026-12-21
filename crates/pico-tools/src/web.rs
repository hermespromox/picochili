//! Model-facing `web_fetch` and `web_search` tools (Addendum v6).
//!
//! Blocking, bounded HTTP/1.1:
//!
//! * plain `http://` is implemented directly over [`std::net::TcpStream`] with
//!   connect/read/write timeouts and is only permitted for loopback hosts when
//!   `allow_private` is enabled;
//! * `https://` uses the verified `pico-wire` TLS client (webpki roots plus an
//!   optional `ca_file` PEM bundle, certificate and hostname validation always
//!   enabled) driven from a short-lived single-threaded runtime on a worker
//!   thread so the synchronous [`ToolExecutor`] can be called from any context.
//!
//! SSRF protection refuses non-http(s) schemes and literal private, loopback,
//! link-local, unspecified, CGNAT, documentation and multicast IP addresses
//! unless `allow_private` is set. Hostnames are *not* resolved for this check
//! (no DNS-rebinding deep check), which is documented behaviour; `localhost`
//! names are refused alongside literal loopback addresses.
//!
//! Redirects are followed at most 3 times, only within the same scheme, and
//! every redirect target is re-validated by the same URL policy. Response
//! bodies are capped at `max_bytes`, stripped from HTML to text without any
//! external dependency, and truncated to `max_text_bytes` with an explicit
//! marker.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use pico_agent::{bound_tool_output, ToolExecutor, ToolOutcome, ToolSpec};
use pico_wire::client::HttpClient;
use pico_wire::http::MAX_RESPONSE_BYTES;
use pico_wire::tls::MAX_ROOT_PEM_BYTES;
use pico_wire::HttpLimits;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::schema::MAX_ARGS_BYTES;

/// Maximum accepted URL length (mirrors the TLS client bound).
pub const MAX_URL_BYTES: usize = 8 * 1024;
/// Maximum accepted `web_search` query length in bytes.
pub const MAX_SEARCH_QUERY_BYTES: usize = 512;
/// Maximum number of search results returned by `web_search`.
pub const MAX_SEARCH_RESULTS: usize = 8;
/// Maximum redirects followed by one `web_fetch` call.
pub const MAX_REDIRECTS: usize = 3;
/// Maximum response head size accepted by the plain HTTP reader.
const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Maximum chunk-size line length accepted by the plain HTTP reader.
const MAX_CHUNK_LINE_BYTES: usize = 1024;
/// Maximum number of response headers accepted by the plain HTTP reader.
const MAX_HEADERS: usize = 128;

/// Search backend configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchBackend {
    /// Web search is disabled; `web_search` returns a denial outcome.
    None,
    /// SearxNG instance exposing `GET {base}/search?q=...&format=json`.
    Searxng { base_url: String },
    /// Brave Web Search API using the `X-Subscription-Token` header.
    Brave { api_key: String },
}

/// Configuration for [`WebTools`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebConfig {
    pub search: SearchBackend,
    pub ca_file: Option<PathBuf>,
    /// Connect, read and write timeout in seconds (default 10).
    pub timeout_secs: u64,
    /// Maximum response body bytes read from a backend (default 256 KiB).
    pub max_bytes: usize,
    /// Maximum text bytes exposed to the model (default 16 KiB).
    pub max_text_bytes: usize,
    /// Allow plain HTTP and private/loopback/link-local literal IP targets.
    pub allow_private: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            search: SearchBackend::None,
            ca_file: None,
            timeout_secs: 10,
            max_bytes: 256 * 1024,
            max_text_bytes: 16 * 1024,
            allow_private: false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchArgs {
    url: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
}

fn fetch_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": {"type": "string", "description": "Absolute http(s) URL to fetch"}
        },
        "required": ["url"],
        "additionalProperties": false
    })
}

fn search_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "Search query (at most 512 bytes)"}
        },
        "required": ["query"],
        "additionalProperties": false
    })
}

/// `ToolExecutor` exposing `web_fetch` and `web_search`.
#[derive(Debug, Clone)]
pub struct WebTools {
    config: WebConfig,
}

impl WebTools {
    pub fn new(config: WebConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &WebConfig {
        &self.config
    }
}

impl ToolExecutor for WebTools {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec::new(
                "web_fetch",
                "Fetch an http(s) URL with bounded blocking HTTP/1.1, follow up to 3 same-scheme redirects, strip HTML to text and return JSON {status,url,text,truncated}.",
                fetch_parameters(),
            ),
            ToolSpec::new(
                "web_search",
                "Search the web with the configured SearxNG or Brave backend and return a bounded text list of up to 8 results.",
                search_parameters(),
            ),
        ]
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        match name {
            "web_fetch" => execute_fetch(&self.config, arguments_json),
            "web_search" => execute_search(&self.config, arguments_json),
            other => ToolOutcome::Denied(format!("tool `{other}` is not available")),
        }
    }
}

// ---------------------------------------------------------------------------
// URL parsing and policy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Http,
    Https,
}

impl Scheme {
    fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetUrl {
    scheme: Scheme,
    /// Host without IPv6 brackets.
    host: String,
    port: u16,
    host_header: String,
    /// Request target beginning with `/`, including any query string.
    path: String,
}

impl TargetUrl {
    fn to_url(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme.as_str(),
            self.host_header,
            self.path
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UrlError {
    UnsupportedScheme(String),
    Invalid(String),
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UrlError::UnsupportedScheme(msg) | UrlError::Invalid(msg) => f.write_str(msg),
        }
    }
}

fn parse_url(url: &str) -> Result<TargetUrl, UrlError> {
    if url.len() > MAX_URL_BYTES {
        return Err(UrlError::Invalid("URL exceeds 8 KiB".to_string()));
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f || !b.is_ascii()) {
        return Err(UrlError::Invalid(
            "URL must be visible ASCII without controls or spaces".to_string(),
        ));
    }
    let Some((scheme_text, rest)) = url.split_once("://") else {
        return Err(UrlError::UnsupportedScheme(
            "URL must be an absolute http:// or https:// URL".to_string(),
        ));
    };
    let scheme = if scheme_text.eq_ignore_ascii_case("https") {
        Scheme::Https
    } else if scheme_text.eq_ignore_ascii_case("http") {
        Scheme::Http
    } else {
        return Err(UrlError::UnsupportedScheme(format!(
            "unsupported URL scheme `{scheme_text}`: only http and https are allowed"
        )));
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    if authority.is_empty() {
        return Err(UrlError::Invalid("URL is missing a host".to_string()));
    }
    if authority.contains('@') {
        return Err(UrlError::Invalid("URL userinfo is not allowed".to_string()));
    }
    if tail.contains('#') {
        return Err(UrlError::Invalid(
            "URL fragments are not allowed".to_string(),
        ));
    }
    let (host, port, bracketed) = parse_authority(authority, scheme.default_port())?;
    let path = if tail.is_empty() {
        "/".to_string()
    } else if tail.starts_with('?') {
        format!("/{tail}")
    } else if tail.starts_with('/') {
        tail.to_string()
    } else {
        return Err(UrlError::Invalid("invalid request target".to_string()));
    };
    let host_display = if bracketed {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let host_header = if port == scheme.default_port() {
        host_display
    } else {
        format!("{host_display}:{port}")
    };
    Ok(TargetUrl {
        scheme,
        host,
        port,
        host_header,
        path,
    })
}

fn parse_authority(authority: &str, default_port: u16) -> Result<(String, u16, bool), UrlError> {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let close = after_bracket
            .find(']')
            .ok_or_else(|| UrlError::Invalid("unterminated IPv6 literal".to_string()))?;
        let host = &after_bracket[..close];
        if host.is_empty() || host.parse::<Ipv6Addr>().is_err() {
            return Err(UrlError::Invalid("invalid IPv6 literal".to_string()));
        }
        let remainder = &after_bracket[close + 1..];
        let port = if remainder.is_empty() {
            default_port
        } else if let Some(port) = remainder.strip_prefix(':') {
            parse_port(port)?
        } else {
            return Err(UrlError::Invalid(
                "invalid authority after IPv6 literal".to_string(),
            ));
        };
        Ok((host.to_string(), port, true))
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err(UrlError::Invalid("invalid brackets in host".to_string()));
        }
        let (host, port) = if let Some((host, port)) = authority.rsplit_once(':') {
            if host.contains(':') {
                return Err(UrlError::Invalid(
                    "IPv6 literal must be bracketed".to_string(),
                ));
            }
            (host, parse_port(port)?)
        } else {
            (authority, default_port)
        };
        if host.is_empty() {
            return Err(UrlError::Invalid("missing host".to_string()));
        }
        let host_ok = host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        if !host_ok {
            return Err(UrlError::Invalid("invalid character in host".to_string()));
        }
        Ok((host.to_string(), port, false))
    }
}

fn parse_port(text: &str) -> Result<u16, UrlError> {
    if text.is_empty() || text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UrlError::Invalid("invalid port".to_string()));
    }
    let port: u16 = text
        .parse()
        .map_err(|_| UrlError::Invalid("invalid port".to_string()))?;
    if port == 0 {
        return Err(UrlError::Invalid("port 0 is not connectable".to_string()));
    }
    Ok(port)
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// Literal IP classification for SSRF refusal.
///
/// Hostnames are intentionally not resolved; this only classifies IP literals
/// and the special `localhost` name.
fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 0
                || o[0] == 10
                || o[0] == 127
                || (o[0] == 100 && (64..=127).contains(&o[1]))
                || (o[0] == 169 && o[1] == 254)
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 192 && o[1] == 0 && o[2] == 2)
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 224
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] & 0xff00) == 0xff00
                || (s[0] == 0
                    && s[1] == 0
                    && s[2] == 0
                    && s[3] == 0
                    && s[4] == 0
                    && s[5] == 0xffff
                    && is_blocked_ip(IpAddr::V4(Ipv4Addr::new(
                        (s[6] >> 8) as u8,
                        (s[6] & 0xff) as u8,
                        (s[7] >> 8) as u8,
                        (s[7] & 0xff) as u8,
                    ))))
        }
    }
}

fn check_url_policy(target: &TargetUrl, allow_private: bool) -> Result<(), String> {
    match target.scheme {
        Scheme::Http => {
            if !allow_private {
                return Err(
                    "plain http is only allowed for loopback hosts when allow_private is enabled"
                        .to_string(),
                );
            }
            if !is_loopback_host(&target.host) {
                return Err(
                    "plain http is only allowed for loopback hosts (use https for public hosts)"
                        .to_string(),
                );
            }
        }
        Scheme::Https => {
            if !allow_private {
                let host_lower = target.host.to_ascii_lowercase();
                if host_lower == "localhost" || host_lower.ends_with(".localhost") {
                    return Err(format!(
                        "refusing to fetch loopback host `{}` without allow_private",
                        target.host
                    ));
                }
                if let Ok(ip) = target.host.parse::<IpAddr>() {
                    if is_blocked_ip(ip) {
                        return Err(format!(
                            "refusing to fetch private, loopback or link-local address `{}`",
                            target.host
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

fn resolve_target(url: &str, allow_private: bool) -> Result<TargetUrl, ToolOutcome> {
    let target = parse_url(url).map_err(|err| match err {
        UrlError::UnsupportedScheme(msg) => ToolOutcome::Denied(msg),
        UrlError::Invalid(msg) => ToolOutcome::Err(msg),
    })?;
    check_url_policy(&target, allow_private).map_err(ToolOutcome::Denied)?;
    Ok(target)
}

fn resolve_redirect_url(current: &TargetUrl, location: &str) -> Result<String, String> {
    let location = location.trim();
    if location.is_empty() {
        return Err("redirect response has an empty Location header".to_string());
    }
    let location = location.split('#').next().unwrap_or(location);
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_string());
    }
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("{}://{rest}", current.scheme.as_str()));
    }
    let origin = format!("{}://{}", current.scheme.as_str(), current.host_header);
    if location.starts_with('/') {
        return Ok(format!("{origin}{location}"));
    }
    // Relative reference: resolve against the directory of the current path.
    let path_only = current.path.split('?').next().unwrap_or(&current.path);
    let base = match path_only.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/"),
        None => "/".to_string(),
    };
    Ok(format!("{origin}{base}{location}"))
}

// ---------------------------------------------------------------------------
// HTTP/1.1 requests
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RawResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    truncated: bool,
}

impl RawResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn is_redirect(&self) -> bool {
        matches!(self.status, 301 | 302 | 303 | 307 | 308)
    }
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..0x7f).contains(&b))
}

fn build_get_request(target: &TargetUrl, headers: &[(String, String)]) -> Result<Vec<u8>, String> {
    let mut request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: pico-web-tools/0.1\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
        target.path, target.host_header
    );
    for (name, value) in headers {
        if !valid_header_name(name) || !valid_header_value(value) {
            return Err(format!("invalid request header `{name}`"));
        }
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    Ok(request.into_bytes())
}

/// Buffered synchronous reader over any `Read` (used by the plain HTTP path).
struct SyncReader<R: Read> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
}

impl<R: Read> SyncReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn fill(&mut self) -> io::Result<bool> {
        if self.pos < self.buf.len() {
            return Ok(true);
        }
        let mut tmp = [0u8; 8192];
        loop {
            match self.inner.read(&mut tmp) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.buf.clear();
                    self.buf.extend_from_slice(&tmp[..n]);
                    self.pos = 0;
                    return Ok(true);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn read_byte(&mut self) -> Result<Option<u8>, String> {
        if !self.fill().map_err(|e| format!("read error: {e}"))? {
            return Ok(None);
        }
        let byte = self.buf[self.pos];
        self.pos += 1;
        Ok(Some(byte))
    }

    fn read_head(&mut self, limit: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        loop {
            let Some(byte) = self.read_byte()? else {
                return Err("connection closed before response head completed".to_string());
            };
            out.push(byte);
            if out.len() > limit {
                return Err(format!("response head exceeds {limit} bytes"));
            }
            if out.ends_with(b"\r\n\r\n") {
                return Ok(out);
            }
        }
    }

    fn read_line(&mut self, limit: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        loop {
            let Some(byte) = self.read_byte()? else {
                return Err("unexpected end of response while reading a line".to_string());
            };
            if byte == b'\n' {
                if out.last() == Some(&b'\r') {
                    out.pop();
                }
                return Ok(out);
            }
            out.push(byte);
            if out.len() > limit {
                return Err(format!("HTTP line exceeds {limit} bytes"));
            }
        }
    }
}

struct HeadInfo {
    status: u16,
    headers: Vec<(String, String)>,
    chunked: bool,
    content_length: Option<usize>,
}

fn parse_head(bytes: &[u8]) -> Result<HeadInfo, String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_string())?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(format!("unsupported HTTP version in `{status_line}`"));
    }
    let code_text = parts
        .next()
        .ok_or_else(|| "missing HTTP status code".to_string())?;
    let status: u16 = code_text
        .parse()
        .map_err(|_| format!("invalid HTTP status code `{code_text}`"))?;
    if !(100..=599).contains(&status) {
        return Err(format!("unexpected HTTP status code {status}"));
    }
    let mut headers = Vec::new();
    let mut chunked = false;
    let mut content_length = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err("malformed HTTP response header".to_string());
        };
        if headers.len() >= MAX_HEADERS {
            return Err("too many HTTP response headers".to_string());
        }
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if name == "transfer-encoding"
            && value
                .to_ascii_lowercase()
                .split(',')
                .any(|part| part.trim() == "chunked")
        {
            chunked = true;
        }
        if name == "content-length" {
            if let Ok(length) = value.parse::<usize>() {
                content_length = Some(length);
            }
        }
        headers.push((name, value));
    }
    Ok(HeadInfo {
        status,
        headers,
        chunked,
        content_length,
    })
}

fn read_response<R: Read>(inner: R, max_bytes: usize) -> Result<RawResponse, String> {
    let mut reader = SyncReader::new(inner);
    let head_bytes = reader.read_head(MAX_HEAD_BYTES)?;
    let head = parse_head(&head_bytes)?;
    let mut body = Vec::new();
    let mut truncated = false;
    if head.status == 204 || head.status == 304 {
        // No body by definition.
    } else if head.chunked {
        loop {
            let line = reader.read_line(MAX_CHUNK_LINE_BYTES)?;
            let size_part = line.split(|&b| b == b';').next().unwrap_or(&[]);
            let size_text = std::str::from_utf8(size_part)
                .map_err(|_| "chunk size is not ASCII".to_string())?
                .trim();
            if size_text.is_empty() || !size_text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("invalid chunk size".to_string());
            }
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| "chunk size overflow".to_string())?;
            if size == 0 {
                // Consume optional trailers up to the terminating blank line.
                loop {
                    let trailer = reader.read_line(MAX_HEAD_BYTES)?;
                    if trailer.is_empty() {
                        break;
                    }
                }
                break;
            }
            let remaining = max_bytes.saturating_sub(body.len());
            let take = size.min(remaining);
            for _ in 0..take {
                let Some(byte) = reader.read_byte()? else {
                    return Err("unexpected end of response inside a chunk".to_string());
                };
                body.push(byte);
            }
            if size > take {
                truncated = true;
                break;
            }
            let cr = reader.read_byte()?;
            let lf = reader.read_byte()?;
            if cr != Some(b'\r') || lf != Some(b'\n') {
                return Err("chunk data is not followed by CRLF".to_string());
            }
        }
    } else if let Some(length) = head.content_length {
        let take = length.min(max_bytes);
        for _ in 0..take {
            let Some(byte) = reader.read_byte()? else {
                break;
            };
            body.push(byte);
        }
        truncated = length > max_bytes;
    } else {
        loop {
            if body.len() >= max_bytes {
                if reader.read_byte()?.is_some() {
                    truncated = true;
                }
                break;
            }
            let Some(byte) = reader.read_byte()? else {
                break;
            };
            body.push(byte);
        }
    }
    Ok(RawResponse {
        status: head.status,
        headers: head.headers,
        body,
        truncated,
    })
}

fn resolve_socket_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS resolution failed for `{host}`: {e}"))?
        .take(4)
        .collect();
    if addrs.is_empty() {
        return Err(format!("DNS resolution returned no addresses for `{host}`"));
    }
    Ok(addrs)
}

fn plain_http_request(
    target: &TargetUrl,
    headers: &[(String, String)],
    timeout: Duration,
    max_bytes: usize,
) -> Result<RawResponse, String> {
    let addrs = resolve_socket_addrs(&target.host, target.port)?;
    let mut last_error = None;
    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(conn) => {
                stream = Some(conn);
                break;
            }
            Err(err) => last_error = Some(err),
        }
    }
    let mut stream = stream.ok_or_else(|| match last_error {
        Some(err) => format!("TCP connect failed: {err}"),
        None => "TCP connect failed".to_string(),
    })?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| format!("failed to set read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| format!("failed to set write timeout: {e}"))?;
    let request = build_get_request(target, headers)?;
    stream
        .write_all(&request)
        .map_err(|e| format!("request write failed: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("request flush failed: {e}"))?;
    read_response(&mut stream, max_bytes)
}

fn read_ca_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let file = File::open(path)
        .map_err(|e| format!("failed to open CA file `{}`: {e}", path.display()))?;
    let mut buf = Vec::new();
    file.take((MAX_ROOT_PEM_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read CA file: {e}"))?;
    if buf.len() > MAX_ROOT_PEM_BYTES {
        return Err(format!("CA file exceeds {MAX_ROOT_PEM_BYTES} bytes"));
    }
    Ok(buf)
}

fn https_request(
    target: &TargetUrl,
    headers: &[(String, String)],
    config: &WebConfig,
    max_bytes: usize,
) -> Result<RawResponse, String> {
    let url = target.to_url();
    let extra_roots = match &config.ca_file {
        Some(path) => Some(read_ca_file(path)?),
        None => None,
    };
    let timeout = Duration::from_secs(config.timeout_secs.max(1));
    let effective_max = max_bytes.min(MAX_RESPONSE_BYTES);
    let limits = HttpLimits {
        connect_timeout: timeout,
        stream_idle: timeout,
        ..HttpLimits::default()
    };
    let headers = headers.to_vec();

    // Run the async pico-wire client on a dedicated thread so the synchronous
    // ToolExecutor is safe to call even when the caller is inside a runtime.
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = run_https_request(url, headers, limits, extra_roots, timeout, effective_max);
        let _ = tx.send(result);
    });
    let result = rx
        .recv()
        .map_err(|_| "TLS worker thread terminated unexpectedly".to_string())?;
    let _ = worker.join();
    result
}

fn run_https_request(
    url: String,
    headers: Vec<(String, String)>,
    limits: HttpLimits,
    extra_roots: Option<Vec<u8>>,
    timeout: Duration,
    max_bytes: usize,
) -> Result<RawResponse, String> {
    let client = HttpClient::new(limits, extra_roots)
        .map_err(|e| format!("TLS client setup failed: {e}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start TLS runtime: {e}"))?;
    runtime.block_on(async move {
        let operation = async {
            let mut stream = client
                .send_stream("GET", &url, &headers, None)
                .await
                .map_err(|e| e.to_string())?;
            let status = stream.status();
            let response_headers = stream.headers().to_vec();
            let mut body = Vec::new();
            let mut truncated = false;
            loop {
                match stream.next_chunk().await {
                    Ok(Some(chunk)) => {
                        if body.len() + chunk.len() > max_bytes {
                            let take = max_bytes - body.len();
                            body.extend_from_slice(&chunk[..take]);
                            truncated = true;
                            break;
                        }
                        body.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(pico_wire::HttpError::TooLarge(_)) => {
                        truncated = true;
                        break;
                    }
                    Err(err) => return Err(err.to_string()),
                }
            }
            Ok::<RawResponse, String>(RawResponse {
                status,
                headers: response_headers,
                body,
                truncated,
            })
        };
        tokio::time::timeout(timeout, operation)
            .await
            .map_err(|_| "request timed out".to_string())?
    })
}

fn request_once(
    target: &TargetUrl,
    headers: &[(String, String)],
    config: &WebConfig,
    max_bytes: usize,
) -> Result<RawResponse, String> {
    match target.scheme {
        Scheme::Http => {
            // Plain HTTP only gets the standard GET headers; extra headers are
            // validated the same way but currently only used over HTTPS.
            let timeout = Duration::from_secs(config.timeout_secs.max(1));
            plain_http_request(target, headers, timeout, max_bytes)
        }
        Scheme::Https => https_request(target, headers, config, max_bytes),
    }
}

// ---------------------------------------------------------------------------
// HTML stripping and text truncation
// ---------------------------------------------------------------------------

fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        let rest = &input[index..];
        if let Some(after_amp) = rest.strip_prefix('&') {
            if let Some(semi) = after_amp.find(';') {
                if semi <= 10 {
                    let entity = &after_amp[..semi];
                    let replacement = match entity {
                        "amp" => Some("&"),
                        "lt" => Some("<"),
                        "gt" => Some(">"),
                        "quot" => Some("\""),
                        "apos" => Some("'"),
                        "#39" => Some("'"),
                        "nbsp" => Some(" "),
                        _ => None,
                    };
                    if let Some(replacement) = replacement {
                        out.push_str(replacement);
                        index += 1 + semi + 1;
                        continue;
                    }
                }
            }
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn tag_starts_with(lower: &str, name: &str) -> bool {
    let Some(rest) = lower.strip_prefix(name) else {
        return false;
    };
    matches!(
        rest.as_bytes().first(),
        Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')
    )
}

/// Remove tags, comments and script/style blocks, then decode the contract
/// entities (`&amp; &lt; &gt; &quot; &#39; &nbsp;`) and collapse whitespace.
fn strip_html(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut text = String::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            if lower[index..].starts_with("<!--") {
                if let Some(end) = lower[index + 4..].find("-->") {
                    index += 4 + end + 3;
                } else {
                    break;
                }
                continue;
            }
            let block_tag = if tag_starts_with(&lower[index..], "<script") {
                Some("script")
            } else if tag_starts_with(&lower[index..], "<style") {
                Some("style")
            } else {
                None
            };
            if let Some(tag) = block_tag {
                let close = format!("</{tag}");
                if let Some(rel) = lower[index..].find(&close) {
                    let after = index + rel + close.len();
                    if let Some(gt) = lower[after..].find('>') {
                        index = after + gt + 1;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
                text.push(' ');
                continue;
            }
            // Generic tag: scan to '>' while respecting simple quotes.
            let mut cursor = index + 1;
            let mut quote: Option<u8> = None;
            while cursor < bytes.len() {
                let byte = bytes[cursor];
                if let Some(q) = quote {
                    if byte == q {
                        quote = None;
                    }
                } else if byte == b'"' || byte == b'\'' {
                    quote = Some(byte);
                } else if byte == b'>' {
                    break;
                }
                cursor += 1;
            }
            if cursor >= bytes.len() {
                break;
            }
            index = cursor + 1;
            text.push(' ');
            continue;
        }
        let Some(ch) = input[index..].chars().next() else {
            break;
        };
        text.push(ch);
        index += ch.len_utf8();
    }
    let decoded = decode_entities(&text);
    let mut out = String::with_capacity(decoded.len());
    let mut pending_space = false;
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    out
}

fn looks_like_html(content_type: &str, body: &str) -> bool {
    if content_type.to_ascii_lowercase().contains("html") {
        return true;
    }
    content_type.is_empty() && body.trim_start().starts_with('<')
}

// ---------------------------------------------------------------------------
// Tool implementations
// ---------------------------------------------------------------------------

fn execute_fetch(config: &WebConfig, args_json: &str) -> ToolOutcome {
    if args_json.len() > MAX_ARGS_BYTES {
        return ToolOutcome::Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            args_json.len(),
            MAX_ARGS_BYTES
        ));
    }
    let args: FetchArgs = match serde_json::from_str(args_json) {
        Ok(args) => args,
        Err(err) => return ToolOutcome::Err(format!("invalid web_fetch arguments: {err}")),
    };
    let mut target = match resolve_target(&args.url, config.allow_private) {
        Ok(target) => target,
        Err(outcome) => return outcome,
    };
    let mut redirects = 0usize;
    loop {
        let response = match request_once(&target, &[], config, config.max_bytes) {
            Ok(response) => response,
            Err(err) => return ToolOutcome::Err(format!("web_fetch failed: {err}")),
        };
        if response.is_redirect() {
            let Some(location) = response.header("location") else {
                // A redirect status without Location is returned as-is.
                return fetch_outcome(config, &target, &response);
            };
            if redirects >= MAX_REDIRECTS {
                return ToolOutcome::Err(format!(
                    "web_fetch failed: too many redirects (maximum {MAX_REDIRECTS})"
                ));
            }
            let location = location.to_string();
            let next_url = match resolve_redirect_url(&target, &location) {
                Ok(next) => next,
                Err(err) => return ToolOutcome::Err(format!("web_fetch failed: {err}")),
            };
            let next = match resolve_target(&next_url, config.allow_private) {
                Ok(next) => next,
                Err(outcome) => return outcome,
            };
            if next.scheme != target.scheme {
                return ToolOutcome::Denied(format!(
                    "redirect from {} to {} is refused: scheme changes are not allowed",
                    target.scheme.as_str(),
                    next.scheme.as_str()
                ));
            }
            redirects += 1;
            target = next;
            continue;
        }
        return fetch_outcome(config, &target, &response);
    }
}

fn fetch_outcome(config: &WebConfig, target: &TargetUrl, response: &RawResponse) -> ToolOutcome {
    let decoded = String::from_utf8_lossy(&response.body).into_owned();
    let content_type = response.header("content-type").unwrap_or("");
    let text = if looks_like_html(content_type, &decoded) {
        strip_html(&decoded)
    } else {
        decoded
    };
    let text_truncated = text.len() > config.max_text_bytes;
    let bounded = bound_tool_output(&text, config.max_text_bytes);
    let truncated = response.truncated || text_truncated;
    let output = json!({
        "status": response.status,
        "url": target.to_url(),
        "text": bounded,
        "truncated": truncated,
    });
    ToolOutcome::Ok(output.to_string())
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchHit {
    title: String,
    url: String,
    snippet: String,
}

fn parse_searxng_json(body: &str) -> Result<Vec<SearchHit>, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("invalid search JSON: {e}"))?;
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| "search response is missing the `results` array".to_string())?;
    Ok(results
        .iter()
        .take(MAX_SEARCH_RESULTS)
        .map(|item| SearchHit {
            title: item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            url: item
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            snippet: item
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
        .collect())
}

fn parse_brave_json(body: &str) -> Result<Vec<SearchHit>, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("invalid search JSON: {e}"))?;
    let results = value
        .get("web")
        .and_then(|web| web.get("results"))
        .and_then(Value::as_array)
        .ok_or_else(|| "search response is missing the `web.results` array".to_string())?;
    Ok(results
        .iter()
        .take(MAX_SEARCH_RESULTS)
        .map(|item| SearchHit {
            title: item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            url: item
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            snippet: item
                .get("description")
                .or_else(|| item.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
        .collect())
}

fn format_search_hits(hits: &[SearchHit]) -> String {
    if hits.is_empty() {
        return "no results".to_string();
    }
    let mut out = String::new();
    for (index, hit) in hits.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "{}. {}\n{}\n{}",
            index + 1,
            hit.title,
            hit.url,
            hit.snippet
        ));
    }
    out
}

fn execute_search(config: &WebConfig, args_json: &str) -> ToolOutcome {
    if args_json.len() > MAX_ARGS_BYTES {
        return ToolOutcome::Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            args_json.len(),
            MAX_ARGS_BYTES
        ));
    }
    let args: SearchArgs = match serde_json::from_str(args_json) {
        Ok(args) => args,
        Err(err) => return ToolOutcome::Err(format!("invalid web_search arguments: {err}")),
    };
    if args.query.is_empty() || args.query.len() > MAX_SEARCH_QUERY_BYTES {
        return ToolOutcome::Err(format!(
            "web_search `query` must be 1..={MAX_SEARCH_QUERY_BYTES} bytes"
        ));
    }
    if args.query.contains('\0') {
        return ToolOutcome::Err("web_search `query` must not contain NUL".to_string());
    }
    let encoded = percent_encode(&args.query);
    let (url, headers, backend) = match &config.search {
        SearchBackend::None => return ToolOutcome::Denied("web search not configured".to_string()),
        SearchBackend::Searxng { base_url } => {
            let base = base_url.trim_end_matches('/');
            (
                format!("{base}/search?q={encoded}&format=json"),
                vec![("Accept".to_string(), "application/json".to_string())],
                SearchBackendKind::Searxng,
            )
        }
        SearchBackend::Brave { api_key } => {
            if !valid_header_value(api_key) {
                return ToolOutcome::Err(
                    "configured Brave API key contains invalid header characters".to_string(),
                );
            }
            (
                format!("https://api.search.brave.com/res/v1/web/search?q={encoded}&count={MAX_SEARCH_RESULTS}"),
                vec![
                    (
                        "X-Subscription-Token".to_string(),
                        api_key.clone(),
                    ),
                    ("Accept".to_string(), "application/json".to_string()),
                ],
                SearchBackendKind::Brave,
            )
        }
    };
    let target = match resolve_target(&url, config.allow_private) {
        Ok(target) => target,
        Err(outcome) => return outcome,
    };
    let response = match request_once(&target, &headers, config, config.max_bytes) {
        Ok(response) => response,
        Err(err) => return ToolOutcome::Err(format!("web_search failed: {err}")),
    };
    if !(200..300).contains(&response.status) {
        return ToolOutcome::Err(format!(
            "web_search failed: backend returned HTTP {}",
            response.status
        ));
    }
    let body = String::from_utf8_lossy(&response.body).into_owned();
    let hits = match backend {
        SearchBackendKind::Searxng => parse_searxng_json(&body),
        SearchBackendKind::Brave => parse_brave_json(&body),
    };
    let hits = match hits {
        Ok(hits) => hits,
        Err(err) => return ToolOutcome::Err(format!("web_search failed: {err}")),
    };
    let formatted = format_search_hits(&hits);
    ToolOutcome::Ok(bound_tool_output(&formatted, config.max_text_bytes))
}

enum SearchBackendKind {
    Searxng,
    Brave,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn base_config() -> WebConfig {
        WebConfig {
            allow_private: true,
            timeout_secs: 5,
            ..WebConfig::default()
        }
    }

    fn serve(responses: Vec<Vec<u8>>) -> (u16, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let handle = thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
                                break;
                            }
                        }
                    }
                }
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf).into_owned());
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        });
        (port, requests, handle)
    }

    fn response(status: &str, content_type: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn call_fetch(tool: &mut WebTools, url: &str) -> ToolOutcome {
        tool.execute("web_fetch", &json!({"url": url}).to_string())
    }

    fn json_outcome(outcome: ToolOutcome) -> Value {
        match outcome {
            ToolOutcome::Ok(text) => serde_json::from_str(&text).expect("valid JSON output"),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn fetch_plain_http_ok() {
        let (port, requests, _handle) =
            serve(vec![response("200 OK", "text/plain", "hello plain")]);
        let mut tool = WebTools::new(base_config());
        let url = format!("http://127.0.0.1:{port}/hello?x=1");
        let value = json_outcome(call_fetch(&mut tool, &url));
        assert_eq!(value["status"], 200);
        assert_eq!(value["text"], "hello plain");
        assert_eq!(value["truncated"], false);
        assert_eq!(value["url"], url);
        let captured = requests.lock().unwrap();
        assert!(
            captured[0].starts_with("GET /hello?x=1 HTTP/1.1\r\nHost: 127.0.0.1:"),
            "request: {}",
            captured[0]
        );
        assert!(captured[0].contains("Connection: close\r\n"));
        assert!(captured[0].contains("Accept-Encoding: identity\r\n"));
    }

    #[test]
    fn fetch_chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".to_vec();
        let (port, _requests, _handle) = serve(vec![raw]);
        let mut tool = WebTools::new(base_config());
        let value = json_outcome(call_fetch(
            &mut tool,
            &format!("http://127.0.0.1:{port}/chunked"),
        ));
        assert_eq!(value["status"], 200);
        assert_eq!(value["text"], "hello world");
        assert_eq!(value["truncated"], false);
    }

    #[test]
    fn fetch_follows_same_scheme_redirect() {
        let first = b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let second = response("200 OK", "text/plain", "done");
        let (port, requests, _handle) = serve(vec![first, second]);
        let mut tool = WebTools::new(base_config());
        let start = format!("http://127.0.0.1:{port}/start");
        let value = json_outcome(call_fetch(&mut tool, &start));
        assert_eq!(value["status"], 200);
        assert_eq!(value["text"], "done");
        assert_eq!(value["url"], format!("http://127.0.0.1:{port}/final"));
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(
            captured[1].starts_with("GET /final HTTP/1.1\r\n"),
            "second request: {}",
            captured[1]
        );
    }

    #[test]
    fn fetch_refuses_cross_scheme_and_excess_redirects() {
        // Cross-scheme redirect from http to https is refused before connecting.
        let redirect = b"HTTP/1.1 302 Found\r\nLocation: https://example.com/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (port, _requests, _handle) = serve(vec![redirect]);
        let mut tool = WebTools::new(base_config());
        let out = call_fetch(&mut tool, &format!("http://127.0.0.1:{port}/start"));
        assert!(matches!(out, ToolOutcome::Denied(_)), "{out:?}");

        // Four redirects (limit is three) end in an error.
        let make_redirect = |n: usize| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: /r{n}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes()
        };
        let responses = vec![
            make_redirect(1),
            make_redirect(2),
            make_redirect(3),
            make_redirect(4),
        ];
        let (port, _requests, _handle) = serve(responses);
        let mut tool = WebTools::new(base_config());
        let out = call_fetch(&mut tool, &format!("http://127.0.0.1:{port}/r0"));
        assert!(
            matches!(out, ToolOutcome::Err(ref e) if e.contains("too many redirects")),
            "{out:?}"
        );
    }

    #[test]
    fn fetch_caps_body_at_max_bytes() {
        let body = "a".repeat(4096);
        let (port, _requests, _handle) = serve(vec![response("200 OK", "text/plain", &body)]);
        let mut config = base_config();
        config.max_bytes = 64;
        let mut tool = WebTools::new(config);
        let value = json_outcome(call_fetch(
            &mut tool,
            &format!("http://127.0.0.1:{port}/big"),
        ));
        assert_eq!(value["status"], 200);
        assert_eq!(value["truncated"], true);
        let text = value["text"].as_str().unwrap();
        assert_eq!(text.len(), 64);
        assert!(text.bytes().all(|b| b == b'a'));
    }

    #[test]
    fn fetch_truncates_text_with_marker() {
        let body = "word ".repeat(200);
        let (port, _requests, _handle) = serve(vec![response("200 OK", "text/plain", &body)]);
        let mut config = base_config();
        config.max_text_bytes = 64;
        let mut tool = WebTools::new(config);
        let value = json_outcome(call_fetch(
            &mut tool,
            &format!("http://127.0.0.1:{port}/long"),
        ));
        assert_eq!(value["truncated"], true);
        let text = value["text"].as_str().unwrap();
        assert!(text.len() <= 64, "len {}", text.len());
        assert!(text.contains("[truncated:"), "text: {text}");
    }

    #[test]
    fn fetch_strips_html_to_text() {
        let html = "<html><head><style>p{color:red}</style><script>alert(\"x\")</script></head><body><!-- hidden --><h1>Hello &amp; welcome</h1><p>Use &lt;b&gt; &quot;tags&quot; &#39;here&#39; &nbsp;now</p></body></html>";
        let (port, _requests, _handle) =
            serve(vec![response("200 OK", "text/html; charset=utf-8", html)]);
        let mut tool = WebTools::new(base_config());
        let value = json_outcome(call_fetch(
            &mut tool,
            &format!("http://127.0.0.1:{port}/page"),
        ));
        assert_eq!(value["text"], "Hello & welcome Use <b> \"tags\" 'here' now");
        assert_eq!(value["truncated"], false);
    }

    #[test]
    fn strip_html_helper_handles_blocks_and_entities() {
        let input = "<div>a<!-- c -->b</div><SCRIPT type=\"x\">bad()</SCRIPT>c<STYLE>bad{}</STYLE>d &amp;&lt;&gt;&quot;&#39;&nbsp;!";
        assert_eq!(strip_html(input), "ab c d &<>\"' !");
        assert_eq!(decode_entities("&amp;&lt;&gt;&quot;&#39;&nbsp;"), "&<>\"' ");
        assert_eq!(strip_html("plain text"), "plain text");
    }

    #[test]
    fn fetch_refuses_private_and_non_http_targets() {
        let mut tool = WebTools::new(WebConfig::default());
        for url in [
            "http://127.0.0.1:9/",
            "https://127.0.0.1/",
            "https://10.1.2.3/",
            "https://192.168.1.1/",
            "https://172.16.0.1/",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/",
            "https://[::1]/",
            "https://[fe80::1]/",
            "https://[fc00::1]/",
            "https://localhost/",
        ] {
            let out = call_fetch(&mut tool, url);
            assert!(matches!(out, ToolOutcome::Denied(_)), "{url}: {out:?}");
        }
        for url in [
            "ftp://example.com/x",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "gopher://example.com/",
        ] {
            let out = call_fetch(&mut tool, url);
            assert!(matches!(out, ToolOutcome::Denied(_)), "{url}: {out:?}");
        }
        // Plain http to a public host is refused even with allow_private.
        let mut tool = WebTools::new(base_config());
        let out = call_fetch(&mut tool, "http://example.com/");
        assert!(matches!(out, ToolOutcome::Denied(_)), "{out:?}");
    }

    #[test]
    fn fetch_rejects_malformed_arguments() {
        let mut tool = WebTools::new(base_config());
        assert!(matches!(
            tool.execute("web_fetch", "{}"),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            tool.execute("web_fetch", r#"{"url":"https://x/","extra":1}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            tool.execute("web_fetch", "not json"),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            call_fetch(&mut tool, "https://user:pass@example.com/"),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            call_fetch(&mut tool, "https://example.com/#frag"),
            ToolOutcome::Err(_)
        ));
        let huge = format!(
            r#"{{"url":"https://example.com/{}"}}"#,
            "a".repeat(MAX_ARGS_BYTES)
        );
        assert!(matches!(
            tool.execute("web_fetch", &huge),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            tool.execute("unknown_tool", "{}"),
            ToolOutcome::Denied(_)
        ));
    }

    #[test]
    fn specs_expose_both_tools() {
        let tool = WebTools::new(WebConfig::default());
        let names: Vec<String> = tool.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec!["web_fetch".to_string(), "web_search".to_string()]
        );
    }

    #[test]
    fn search_disabled_returns_denial() {
        let mut tool = WebTools::new(WebConfig::default());
        let out = tool.execute("web_search", r#"{"query":"rust"}"#);
        match out {
            ToolOutcome::Denied(reason) => {
                assert!(reason.contains("web search not configured"), "{reason}")
            }
            other => panic!("expected denial, got {other:?}"),
        }
    }

    #[test]
    fn search_parse_helpers_handle_canned_json() {
        let searx = r#"{"results":[
            {"title":"Rust","url":"https://rust-lang.org","content":"A language"},
            {"title":"Docs","url":"https://doc.rust-lang.org","content":"The book"}
        ]}"#;
        let hits = parse_searxng_json(searx).expect("parse searx");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Rust");
        assert_eq!(hits[0].url, "https://rust-lang.org");
        assert_eq!(hits[0].snippet, "A language");
        assert_eq!(hits[1].title, "Docs");

        // Only the top 8 results are kept.
        let many: Vec<String> = (0..12)
            .map(|i| format!(r#"{{"title":"T{i}","url":"https://e/{i}","content":"C{i}"}}"#))
            .collect();
        let big = format!(r#"{{"results":[{}]}}"#, many.join(","));
        assert_eq!(parse_searxng_json(&big).unwrap().len(), 8);

        let brave = r#"{"web":{"results":[
            {"title":"Rust","url":"https://rust-lang.org","description":"Systems language"}
        ]}}"#;
        let hits = parse_brave_json(brave).expect("parse brave");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Rust");
        assert_eq!(hits[0].snippet, "Systems language");

        assert!(parse_searxng_json("not json").is_err());
        assert!(parse_searxng_json("{}").is_err());
        assert!(parse_brave_json("{}").is_err());
        assert!(parse_brave_json("not json").is_err());
    }

    #[test]
    fn search_searxng_over_loopback() {
        let body = r#"{"results":[{"title":"Rust Lang","url":"https://rust-lang.org","content":"Systems language"}]}"#;
        let (port, requests, _handle) = serve(vec![response("200 OK", "application/json", body)]);
        let mut config = base_config();
        config.search = SearchBackend::Searxng {
            base_url: format!("http://127.0.0.1:{port}"),
        };
        let mut tool = WebTools::new(config);
        let out = tool.execute("web_search", &json!({"query":"rust lang"}).to_string());
        let ToolOutcome::Ok(text) = out else {
            panic!("expected Ok, got {out:?}");
        };
        assert!(text.contains("Rust Lang"), "{text}");
        assert!(text.contains("https://rust-lang.org"), "{text}");
        assert!(text.contains("Systems language"), "{text}");
        let captured = requests.lock().unwrap();
        assert!(
            captured[0].starts_with("GET /search?q=rust%20lang&format=json HTTP/1.1\r\n"),
            "request: {}",
            captured[0]
        );
    }

    #[test]
    fn search_rejects_invalid_queries() {
        let mut config = base_config();
        config.search = SearchBackend::Searxng {
            base_url: "http://127.0.0.1:9".to_string(),
        };
        let mut tool = WebTools::new(config);
        assert!(matches!(
            tool.execute("web_search", r#"{"query":""}"#),
            ToolOutcome::Err(_)
        ));
        let long = "q".repeat(MAX_SEARCH_QUERY_BYTES + 1);
        let out = tool.execute("web_search", &json!({"query": long}).to_string());
        assert!(matches!(out, ToolOutcome::Err(_)));
        assert!(matches!(
            tool.execute("web_search", r#"{"query":"x","bogus":1}"#),
            ToolOutcome::Err(_)
        ));
    }

    #[test]
    fn percent_encode_and_request_headers() {
        assert_eq!(percent_encode("rust lang"), "rust%20lang");
        assert_eq!(percent_encode("a&b=c"), "a%26b%3Dc");
        assert_eq!(percent_encode("aZ09-_.~"), "aZ09-_.~");

        let target = parse_url("https://api.example.test/v1/search?q=x").unwrap();
        let request = build_get_request(
            &target,
            &[("X-Subscription-Token".to_string(), "secret".to_string())],
        )
        .unwrap();
        let text = String::from_utf8(request).unwrap();
        assert!(
            text.contains("\r\nX-Subscription-Token: secret\r\n"),
            "{text}"
        );
        assert!(text.starts_with("GET /v1/search?q=x HTTP/1.1\r\n"));
        assert!(build_get_request(
            &target,
            &[("X-Test".to_string(), "bad\r\nvalue".to_string())]
        )
        .is_err());
    }

    #[test]
    fn url_policy_and_redirect_resolution() {
        assert!(check_url_policy(&parse_url("https://8.8.8.8/").unwrap(), false).is_ok());
        assert!(check_url_policy(&parse_url("https://192.168.0.1/").unwrap(), false).is_err());
        assert!(check_url_policy(&parse_url("http://127.0.0.1/").unwrap(), false).is_err());
        assert!(check_url_policy(&parse_url("http://127.0.0.1/").unwrap(), true).is_ok());
        assert!(check_url_policy(&parse_url("http://example.com/").unwrap(), true).is_err());

        let base = parse_url("https://example.test/a/b?q=1").unwrap();
        assert_eq!(
            resolve_redirect_url(&base, "/c").unwrap(),
            "https://example.test/c"
        );
        assert_eq!(
            resolve_redirect_url(&base, "c").unwrap(),
            "https://example.test/a/c"
        );
        assert_eq!(
            resolve_redirect_url(&base, "https://other.test/d").unwrap(),
            "https://other.test/d"
        );
    }
}
