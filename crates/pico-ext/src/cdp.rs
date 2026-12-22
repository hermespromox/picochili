//! Chrome DevTools Protocol (CDP) discovery parsers and a minimal loopback
//! WebSocket client.
//!
//! Only plain `ws://` connections to loopback hosts (`localhost`, `127.0.0.0/8`,
//! `::1`) are supported. `wss://` (TLS) is explicitly out of scope: the crate
//! has no TLS dependency and `#![forbid(unsafe_code)]`. Frame payloads and
//! assembled messages are bounded to 16 MiB, and all TCP operations use a 15
//! second timeout.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum WebSocket frame or assembled message payload size (16 MiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Default TCP connect/handshake/read/write timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 15;
/// Maximum number of entries returned by [`parse_targets`].
const MAX_TARGETS: usize = 256;
/// Maximum handshake response header size.
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
/// RFC 6455 WebSocket GUID used for `Sec-WebSocket-Accept`.
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Parsed `/json/version` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpVersion {
    #[serde(rename = "Browser", default)]
    pub browser: String,
    #[serde(rename = "Protocol-Version", default)]
    pub protocol_version: String,
    #[serde(rename = "User-Agent", default)]
    pub user_agent: String,
    #[serde(rename = "V8-Version", default)]
    pub v8_version: String,
    #[serde(rename = "WebKit-Version", default)]
    pub webkit_version: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: String,
}

/// Parse a CDP `/json/version` response body.
pub fn parse_version(body: &[u8]) -> Result<CdpVersion, String> {
    let version: CdpVersion =
        serde_json::from_slice(body).map_err(|e| format!("invalid CDP version JSON: {e}"))?;
    if version.web_socket_debugger_url.trim().is_empty() {
        return Err("missing 'webSocketDebuggerUrl' in CDP version response".to_string());
    }
    if !(version.web_socket_debugger_url.starts_with("ws://")
        || version.web_socket_debugger_url.starts_with("wss://"))
    {
        return Err(format!(
            "invalid 'webSocketDebuggerUrl': {}",
            version.web_socket_debugger_url
        ));
    }
    Ok(version)
}

/// A CDP target from `/json/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: String,
}

/// Parse a CDP `/json/list` response body.
///
/// Malformed entries (missing/empty `id` or `webSocketDebuggerUrl`) are
/// skipped. A non-array body yields an empty list.
pub fn parse_targets(body: &[u8]) -> Vec<CdpTarget> {
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let items = match value.as_array() {
        Some(items) => items,
        None => return Vec::new(),
    };
    let mut targets = Vec::new();
    for item in items.iter().take(MAX_TARGETS) {
        let target: CdpTarget = match serde_json::from_value(item.clone()) {
            Ok(target) => target,
            Err(_) => continue,
        };
        if target.id.trim().is_empty() || target.web_socket_debugger_url.trim().is_empty() {
            continue;
        }
        targets.push(target);
    }
    targets
}

// ---------------------------------------------------------------------------
// Hash / encoding helpers (no external dependencies)
// ---------------------------------------------------------------------------

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    if let Ok(mut file) = File::open("/dev/urandom") {
        if file.read_exact(&mut out).is_ok() {
            return out;
        }
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    for byte in out.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = (state & 0xFF) as u8;
    }
    out
}

// ---------------------------------------------------------------------------
// RFC 6455 handshake
// ---------------------------------------------------------------------------

/// Compute the `Sec-WebSocket-Accept` value for a client key.
pub fn handshake_accept(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&input))
}

/// Generate a random base64-encoded 16-byte `Sec-WebSocket-Key`.
pub fn generate_ws_key() -> String {
    base64_encode(&random_bytes::<16>())
}

/// Build an HTTP/1.1 WebSocket upgrade request.
pub fn build_handshake_request(host_header: &str, path: &str, key: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    )
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Validate a WebSocket handshake response and return the offset where the
/// response body (first WebSocket frame) begins.
pub fn parse_handshake_response(response: &[u8], key: &str) -> Result<usize, String> {
    let header_end = find_subslice(response, b"\r\n\r\n")
        .ok_or_else(|| "incomplete WebSocket handshake response".to_string())?;
    let headers = std::str::from_utf8(&response[..header_end])
        .map_err(|e| format!("handshake headers are not UTF-8: {e}"))?;
    let mut lines = headers.split("\r\n");
    let status_line = lines.next().ok_or("empty handshake response")?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or("");
    let status = status_parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.1") || status != "101" {
        return Err(format!(
            "expected HTTP/1.1 101 response, got '{status_line}'"
        ));
    }

    let mut upgrade_ok = false;
    let mut connection_ok = false;
    let mut accept_ok = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("upgrade") {
            upgrade_ok = value.eq_ignore_ascii_case("websocket");
        } else if name.eq_ignore_ascii_case("connection") {
            connection_ok = value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
        } else if name.eq_ignore_ascii_case("sec-websocket-accept") {
            accept_ok = value == handshake_accept(key);
        }
    }
    if !upgrade_ok {
        return Err("handshake missing 'Upgrade: websocket'".to_string());
    }
    if !connection_ok {
        return Err("handshake missing 'Connection: Upgrade'".to_string());
    }
    if !accept_ok {
        return Err("handshake 'Sec-WebSocket-Accept' mismatch".to_string());
    }
    Ok(header_end + 4)
}

/// Validate a WebSocket handshake response.
pub fn validate_handshake_response(response: &[u8], key: &str) -> Result<(), String> {
    parse_handshake_response(response, key).map(|_| ())
}

// ---------------------------------------------------------------------------
// RFC 6455 frame codec
// ---------------------------------------------------------------------------

/// WebSocket frame opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opcode {
    Continuation,
    Text,
    Binary,
    Close,
    Ping,
    Pong,
}

impl Opcode {
    fn code(self) -> u8 {
        match self {
            Opcode::Continuation => 0x0,
            Opcode::Text => 0x1,
            Opcode::Binary => 0x2,
            Opcode::Close => 0x8,
            Opcode::Ping => 0x9,
            Opcode::Pong => 0xA,
        }
    }

    fn from_code(code: u8) -> Result<Self, String> {
        match code {
            0x0 => Ok(Opcode::Continuation),
            0x1 => Ok(Opcode::Text),
            0x2 => Ok(Opcode::Binary),
            0x8 => Ok(Opcode::Close),
            0x9 => Ok(Opcode::Ping),
            0xA => Ok(Opcode::Pong),
            other => Err(format!("unsupported WebSocket opcode 0x{other:x}")),
        }
    }

    fn is_control(self) -> bool {
        matches!(self, Opcode::Close | Opcode::Ping | Opcode::Pong)
    }
}

/// A decoded or to-be-encoded WebSocket frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub fin: bool,
    pub opcode: Opcode,
    pub payload: Vec<u8>,
    /// Whether the frame carried a masking key on the wire.
    pub masked: bool,
}

/// Encode a single WebSocket frame.
///
/// When `mask` is `Some`, the payload is masked with the 4-byte key per
/// RFC 6455 (required for all client-to-server frames).
pub fn encode_frame(
    fin: bool,
    opcode: Opcode,
    payload: &[u8],
    mask: Option<[u8; 4]>,
) -> Result<Vec<u8>, String> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(format!(
            "frame payload {} exceeds limit {}",
            payload.len(),
            MAX_FRAME_BYTES
        ));
    }
    if opcode.is_control() && (payload.len() > 125 || !fin) {
        return Err("control frames must be final with payload <= 125 bytes".to_string());
    }
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push((if fin { 0x80 } else { 0 }) | opcode.code());
    let mask_bit = if mask.is_some() { 0x80u8 } else { 0 };
    let len = payload.len();
    if len <= 125 {
        out.push(mask_bit | len as u8);
    } else if len <= u16::MAX as usize {
        out.push(mask_bit | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    match mask {
        Some(key) => {
            out.extend_from_slice(&key);
            for (i, byte) in payload.iter().enumerate() {
                out.push(byte ^ key[i % 4]);
            }
        }
        None => out.extend_from_slice(payload),
    }
    Ok(out)
}

/// Encode a masked client text frame.
pub fn encode_text_frame(payload: &[u8], mask: [u8; 4]) -> Result<Vec<u8>, String> {
    encode_frame(true, Opcode::Text, payload, Some(mask))
}

/// Encode a masked client ping frame.
pub fn encode_ping_frame(payload: &[u8], mask: [u8; 4]) -> Result<Vec<u8>, String> {
    encode_frame(true, Opcode::Ping, payload, Some(mask))
}

/// Encode a masked client pong frame.
pub fn encode_pong_frame(payload: &[u8], mask: [u8; 4]) -> Result<Vec<u8>, String> {
    encode_frame(true, Opcode::Pong, payload, Some(mask))
}

/// Encode a close frame (optionally masked).
pub fn encode_close_frame(
    code: u16,
    reason: &str,
    mask: Option<[u8; 4]>,
) -> Result<Vec<u8>, String> {
    let reason_bytes = reason.as_bytes();
    if reason_bytes.len() > 123 {
        return Err("close reason exceeds 123 bytes".to_string());
    }
    let mut payload = Vec::with_capacity(2 + reason_bytes.len());
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(reason_bytes);
    encode_frame(true, Opcode::Close, &payload, mask)
}

/// Attempt to decode one frame from the start of `buf`.
///
/// Returns `Ok(None)` when more bytes are needed, `Ok(Some((frame, consumed)))`
/// on success, or `Err` for malformed frames or payloads exceeding
/// `max_payload`.
pub fn try_decode_frame(buf: &[u8], max_payload: usize) -> Result<Option<(Frame, usize)>, String> {
    if buf.len() < 2 {
        return Ok(None);
    }
    if buf[0] & 0x70 != 0 {
        return Err("reserved WebSocket RSV bits set".to_string());
    }
    let fin = buf[0] & 0x80 != 0;
    let opcode = Opcode::from_code(buf[0] & 0x0F)?;
    let masked = buf[1] & 0x80 != 0;
    let len_code = buf[1] & 0x7F;

    let mut offset = 2usize;
    let payload_len: u64 = match len_code {
        126 => {
            if buf.len() < 4 {
                return Ok(None);
            }
            let v = u16::from_be_bytes([buf[2], buf[3]]);
            offset = 4;
            u64::from(v)
        }
        127 => {
            if buf.len() < 10 {
                return Ok(None);
            }
            let mut len_bytes = [0u8; 8];
            len_bytes.copy_from_slice(&buf[2..10]);
            if len_bytes[0] & 0x80 != 0 {
                return Err("invalid 64-bit WebSocket payload length".to_string());
            }
            offset = 10;
            u64::from_be_bytes(len_bytes)
        }
        n => u64::from(n),
    };
    if payload_len > max_payload as u64 {
        return Err(format!(
            "frame payload {payload_len} exceeds limit {max_payload}"
        ));
    }
    if opcode.is_control() && (payload_len > 125 || !fin) {
        return Err("control frames must be final with payload <= 125 bytes".to_string());
    }

    let mask_key = if masked {
        if buf.len() < offset + 4 {
            return Ok(None);
        }
        let mut key = [0u8; 4];
        key.copy_from_slice(&buf[offset..offset + 4]);
        offset += 4;
        Some(key)
    } else {
        None
    };

    let len = payload_len as usize;
    let total = offset.checked_add(len).ok_or("frame length overflow")?;
    if buf.len() < total {
        return Ok(None);
    }
    let mut payload = buf[offset..total].to_vec();
    if let Some(key) = mask_key {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= key[i % 4];
        }
    }
    Ok(Some((
        Frame {
            fin,
            opcode,
            payload,
            masked,
        },
        total,
    )))
}

/// Decode a complete frame, returning the frame and bytes consumed.
pub fn decode_frame(buf: &[u8], max_payload: usize) -> Result<(Frame, usize), String> {
    try_decode_frame(buf, max_payload)?.ok_or_else(|| "incomplete WebSocket frame".to_string())
}

/// Decode a complete server-to-client frame, rejecting masked frames.
pub fn decode_server_frame(buf: &[u8]) -> Result<(Frame, usize), String> {
    let (frame, consumed) = decode_frame(buf, MAX_FRAME_BYTES)?;
    if frame.masked {
        return Err("server WebSocket frame must not be masked".to_string());
    }
    Ok((frame, consumed))
}

// ---------------------------------------------------------------------------
// Loopback WebSocket client
// ---------------------------------------------------------------------------

struct WsUrl {
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

fn parse_ws_url(url: &str) -> Result<WsUrl, String> {
    let rest = if let Some(rest) = url.strip_prefix("ws://") {
        rest
    } else if url.starts_with("wss://") {
        return Err(
            "wss:// (TLS) is not supported; only ws:// loopback connections are implemented"
                .to_string(),
        );
    } else {
        return Err("WebSocket URL must start with ws://".to_string());
    };

    let (authority, path) = match rest.find(['/', '?']) {
        Some(index) => {
            let (authority, tail) = rest.split_at(index);
            let path = if tail.starts_with('?') {
                format!("/{tail}")
            } else {
                tail.to_string()
            };
            (authority, path)
        }
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() {
        return Err("WebSocket URL is missing a host".to_string());
    }
    if authority.contains('@') {
        return Err("userinfo in WebSocket URLs is not supported".to_string());
    }

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(close) = after_bracket.find(']') else {
            return Err("unterminated IPv6 host in WebSocket URL".to_string());
        };
        let host = after_bracket[..close].to_string();
        let remainder = &after_bracket[close + 1..];
        let port = if remainder.is_empty() {
            80
        } else if let Some(port_str) = remainder.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port '{port_str}'"))?
        } else {
            return Err("invalid authority in WebSocket URL".to_string());
        };
        (host, port)
    } else if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err("IPv6 hosts must be enclosed in brackets".to_string());
        }
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port '{port_str}'"))?;
        (host.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if port == 0 {
        return Err("port 0 is not a valid WebSocket port".to_string());
    }
    if host.is_empty() {
        return Err("WebSocket URL is missing a host".to_string());
    }

    let is_localhost = host.eq_ignore_ascii_case("localhost");
    let is_loopback_ip = IpAddr::from_str(&host)
        .map(|ip| ip.is_loopback())
        .unwrap_or(false);
    if !is_localhost && !is_loopback_ip {
        return Err(format!(
            "refusing non-loopback WebSocket host '{host}' (loopback only)"
        ));
    }

    let host_header = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Ok(WsUrl {
        host,
        port,
        host_header,
        path,
    })
}

/// Minimal JSON-RPC 2.0 client for a CDP WebSocket endpoint.
#[derive(Debug)]
pub struct CdpClient {
    stream: TcpStream,
    read_buf: Vec<u8>,
    next_id: u64,
}

impl CdpClient {
    /// Connect to a loopback `ws://` CDP endpoint using the default timeout.
    pub fn connect(url: &str) -> Result<Self, String> {
        Self::connect_with_timeout(url, Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    /// Connect to a loopback `ws://` CDP endpoint with a custom timeout.
    pub fn connect_with_timeout(url: &str, timeout: Duration) -> Result<Self, String> {
        let parsed = parse_ws_url(url)?;
        let ip = if parsed.host.eq_ignore_ascii_case("localhost") {
            "127.0.0.1".parse::<IpAddr>().map_err(|e| e.to_string())?
        } else {
            IpAddr::from_str(&parsed.host).map_err(|e| format!("invalid host: {e}"))?
        };
        let addr = SocketAddr::new(ip, parsed.port);

        let mut stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("failed to connect to {addr}: {e}"))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| format!("failed to set read timeout: {e}"))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| format!("failed to set write timeout: {e}"))?;

        let key = generate_ws_key();
        let request = build_handshake_request(&parsed.host_header, &parsed.path, &key);
        stream
            .write_all(request.as_bytes())
            .map_err(|e| format!("failed to send WebSocket handshake: {e}"))?;
        stream
            .flush()
            .map_err(|e| format!("failed to flush WebSocket handshake: {e}"))?;

        let mut read_buf = Vec::new();
        loop {
            if find_subslice(&read_buf, b"\r\n\r\n").is_some() {
                break;
            }
            if read_buf.len() > MAX_HANDSHAKE_BYTES {
                return Err("WebSocket handshake response headers too large".to_string());
            }
            let mut chunk = [0u8; 4096];
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("failed to read WebSocket handshake response: {e}"))?;
            if n == 0 {
                return Err("connection closed during WebSocket handshake".to_string());
            }
            read_buf.extend_from_slice(&chunk[..n]);
        }
        let body_start = parse_handshake_response(&read_buf, &key)?;
        read_buf.drain(..body_start);

        Ok(Self {
            stream,
            read_buf,
            next_id: 0,
        })
    }

    fn write_frame(&mut self, opcode: Opcode, payload: &[u8]) -> Result<(), String> {
        let mask = random_bytes::<4>();
        let frame = encode_frame(true, opcode, payload, Some(mask))?;
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("failed to write WebSocket frame: {e}"))?;
        self.stream
            .flush()
            .map_err(|e| format!("failed to flush WebSocket frame: {e}"))
    }

    fn read_frame(&mut self) -> Result<Frame, String> {
        loop {
            if let Some((frame, consumed)) = try_decode_frame(&self.read_buf, MAX_FRAME_BYTES)? {
                self.read_buf.drain(..consumed);
                if frame.masked {
                    return Err("server sent a masked WebSocket frame".to_string());
                }
                return Ok(frame);
            }
            if self.read_buf.len() > MAX_FRAME_BYTES + 16 {
                return Err("WebSocket frame exceeds 16 MiB limit".to_string());
            }
            let mut chunk = [0u8; 8192];
            let n = self.stream.read(&mut chunk).map_err(|e| match e.kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                    format!("WebSocket read timed out after {}s", DEFAULT_TIMEOUT_SECS)
                }
                _ => format!("failed to read WebSocket frame: {e}"),
            })?;
            if n == 0 {
                return Err("WebSocket connection closed".to_string());
            }
            self.read_buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn handle_rpc_message(
        &self,
        opcode: Opcode,
        payload: &[u8],
        id: u64,
        method: &str,
    ) -> Result<Option<Value>, String> {
        if opcode == Opcode::Binary {
            return Ok(None);
        }
        let text = std::str::from_utf8(payload)
            .map_err(|e| format!("invalid UTF-8 in WebSocket message: {e}"))?;
        let value: Value =
            serde_json::from_str(text).map_err(|e| format!("invalid JSON-RPC message: {e}"))?;
        let Some(object) = value.as_object() else {
            return Err("JSON-RPC message must be a JSON object".to_string());
        };
        let Some(response_id) = object.get("id") else {
            // Event notification; ignore.
            return Ok(None);
        };
        if response_id.as_u64() != Some(id) {
            return Ok(None);
        }
        if let Some(error) = object.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let code = error.get("code").and_then(Value::as_i64);
            return Err(match code {
                Some(code) => format!("CDP error {code} for {method}: {message}"),
                None => format!("CDP error for {method}: {message}"),
            });
        }
        Ok(Some(object.get("result").cloned().unwrap_or(Value::Null)))
    }

    /// Send a JSON-RPC 2.0 request and wait for the matching response result.
    ///
    /// Server events (messages without an `id`) and notification frames are
    /// skipped. Server pings are answered automatically with a pong. A
    /// JSON-RPC `error` object is returned as `Err`.
    pub fn send(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let payload = serde_json::to_vec(&request)
            .map_err(|e| format!("failed to serialize JSON-RPC request: {e}"))?;
        self.write_frame(Opcode::Text, &payload)?;

        let mut fragments: Option<(Opcode, Vec<u8>)> = None;
        let mut skipped = 0usize;
        loop {
            let frame = self.read_frame()?;
            match frame.opcode {
                Opcode::Ping => self.write_frame(Opcode::Pong, &frame.payload)?,
                Opcode::Pong => {}
                Opcode::Close => {
                    let code = if frame.payload.len() >= 2 {
                        u16::from_be_bytes([frame.payload[0], frame.payload[1]])
                    } else {
                        0
                    };
                    return Err(format!("WebSocket closed by peer (code {code})"));
                }
                Opcode::Text | Opcode::Binary => {
                    if frame.fin {
                        if let Some(result) =
                            self.handle_rpc_message(frame.opcode, &frame.payload, id, method)?
                        {
                            return Ok(result);
                        }
                        skipped += 1;
                    } else {
                        if fragments.is_some() {
                            return Err("received new message while previous one was unfinished"
                                .to_string());
                        }
                        fragments = Some((frame.opcode, frame.payload));
                    }
                }
                Opcode::Continuation => {
                    let (opcode, mut buffer) = fragments
                        .take()
                        .ok_or_else(|| "unexpected WebSocket continuation frame".to_string())?;
                    if buffer.len() + frame.payload.len() > MAX_FRAME_BYTES {
                        return Err("WebSocket message exceeds 16 MiB limit".to_string());
                    }
                    buffer.extend_from_slice(&frame.payload);
                    if frame.fin {
                        if let Some(result) =
                            self.handle_rpc_message(opcode, &buffer, id, method)?
                        {
                            return Ok(result);
                        }
                        skipped += 1;
                    } else {
                        fragments = Some((opcode, buffer));
                    }
                }
            }
            if skipped > 128 {
                return Err(format!(
                    "too many unsolicited WebSocket messages while waiting for '{method}'"
                ));
            }
        }
    }

    /// Send a `Page.navigate` command.
    pub fn page_navigate(&mut self, url: &str) -> Result<Value, String> {
        self.send("Page.navigate", serde_json::json!({ "url": url }))
    }

    /// Send a `Runtime.evaluate` command with `returnByValue` enabled.
    pub fn runtime_evaluate(&mut self, expression: &str) -> Result<Value, String> {
        self.send(
            "Runtime.evaluate",
            serde_json::json!({ "expression": expression, "returnByValue": true }),
        )
    }

    /// Send a masked WebSocket close frame and shut down the connection.
    pub fn close(&mut self) -> Result<(), String> {
        let frame = encode_close_frame(1000, "", Some(random_bytes::<4>()))?;
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("failed to write close frame: {e}"))?;
        let _ = self.stream.flush();
        self.stream
            .shutdown(std::net::Shutdown::Both)
            .map_err(|e| format!("failed to shut down WebSocket: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn sha1_and_base64_known_vectors() {
        let digest = sha1(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(
            handshake_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn handshake_request_and_response_validation() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let request = build_handshake_request("127.0.0.1:9222", "/devtools/page/1", key);
        assert!(request.starts_with("GET /devtools/page/1 HTTP/1.1\r\n"));
        assert!(request.contains("Host: 127.0.0.1:9222\r\n"));
        assert!(request.contains("Upgrade: websocket\r\n"));
        assert!(request.contains("Sec-WebSocket-Version: 13\r\n"));
        assert!(request.ends_with("\r\n\r\n"));

        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: keep-alive, Upgrade\r\n\
             Sec-WebSocket-Accept: {}\r\n\r\nEXTRA",
            handshake_accept(key)
        );
        let body_start = parse_handshake_response(response.as_bytes(), key).unwrap();
        assert_eq!(&response.as_bytes()[body_start..], b"EXTRA");
        validate_handshake_response(response.as_bytes(), key).unwrap();

        let bad_status = response.replace("101", "200");
        assert!(validate_handshake_response(bad_status.as_bytes(), key).is_err());
        let bad_accept = response.replace(&handshake_accept(key), "wrong");
        assert!(validate_handshake_response(bad_accept.as_bytes(), key).is_err());
        let bad_upgrade = response.replace("Upgrade: websocket", "Upgrade: h2c");
        assert!(validate_handshake_response(bad_upgrade.as_bytes(), key).is_err());
        let bad_connection = response.replace("keep-alive, Upgrade", "keep-alive");
        assert!(validate_handshake_response(bad_connection.as_bytes(), key).is_err());
        assert!(validate_handshake_response(b"HTTP/1.1 101 Incomplete", key).is_err());
    }

    #[test]
    fn frame_roundtrip_masking_and_lengths() {
        let mask = [0x37, 0xFA, 0x21, 0x3D];
        for len in [0usize, 1, 125, 126, 127, 1000, 65_535, 65_536] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let encoded = encode_frame(true, Opcode::Text, &payload, Some(mask)).unwrap();
            // Header length marker.
            if len <= 125 {
                assert_eq!(encoded[1] & 0x7F, len as u8);
                assert_eq!(encoded.len(), 2 + 4 + len);
            } else if len <= 65_535 {
                assert_eq!(encoded[1] & 0x7F, 126);
                assert_eq!(encoded.len(), 4 + 4 + len);
            } else {
                assert_eq!(encoded[1] & 0x7F, 127);
                assert_eq!(encoded.len(), 10 + 4 + len);
            }
            assert_eq!(encoded[1] & 0x80, 0x80);
            // Masked wire bytes must differ from plaintext.
            if !payload.is_empty() {
                let payload_start = encoded.len() - len;
                assert_eq!(encoded[payload_start], payload[0] ^ mask[0]);
                let header_and_mask = encoded.len() - len - 4;
                assert_eq!(&encoded[header_and_mask..header_and_mask + 4], &mask);
            }
            let (frame, consumed) = decode_frame(&encoded, MAX_FRAME_BYTES).unwrap();
            assert_eq!(consumed, encoded.len());
            assert!(frame.fin);
            assert!(frame.masked);
            assert_eq!(frame.opcode, Opcode::Text);
            assert_eq!(frame.payload, payload);
        }

        // Unmasked server frame.
        let encoded = encode_frame(true, Opcode::Text, b"hello", None).unwrap();
        let (frame, _) = decode_server_frame(&encoded).unwrap();
        assert!(!frame.masked);
        assert_eq!(frame.payload, b"hello");
        // Masked frame rejected by server-frame decoder.
        let masked = encode_text_frame(b"hello", mask).unwrap();
        assert!(decode_server_frame(&masked).is_err());
    }

    #[test]
    fn frame_decode_incremental_and_errors() {
        let mask = [1, 2, 3, 4];
        let encoded = encode_text_frame(b"partial", mask).unwrap();
        for cut in 0..encoded.len() {
            assert!(try_decode_frame(&encoded[..cut], MAX_FRAME_BYTES)
                .unwrap()
                .is_none());
        }
        let (frame, consumed) = try_decode_frame(&encoded, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(frame.payload, b"partial");

        // Reserved bits.
        let mut bad = encoded.clone();
        bad[0] |= 0x40;
        assert!(try_decode_frame(&bad, MAX_FRAME_BYTES).is_err());
        // Unknown opcode.
        let mut bad = encoded.clone();
        bad[0] = (bad[0] & 0xF0) | 0x3;
        assert!(try_decode_frame(&bad, MAX_FRAME_BYTES).is_err());
        // Oversized length 127 rejected from header alone.
        let mut huge = vec![0x81u8, 127];
        huge.extend_from_slice(&((MAX_FRAME_BYTES as u64) + 1).to_be_bytes());
        assert!(try_decode_frame(&huge, MAX_FRAME_BYTES).is_err());
        // High bit in 64-bit length rejected.
        let mut high_bit = vec![0x81u8, 127, 0x80, 0, 0, 0, 0, 0, 0, 0];
        assert!(try_decode_frame(&high_bit, MAX_FRAME_BYTES).is_err());
        high_bit.clear();
        // Control frames must be final and <= 125 bytes.
        assert!(encode_frame(false, Opcode::Ping, b"x", Some(mask)).is_err());
        assert!(encode_frame(true, Opcode::Ping, &[0u8; 126], Some(mask)).is_err());
        let mut bad_ping = vec![0x09u8, 126, 0, 10];
        bad_ping.extend_from_slice(&[0u8; 10]);
        assert!(try_decode_frame(&bad_ping, MAX_FRAME_BYTES).is_err());
        // Encode limit.
        assert!(encode_frame(true, Opcode::Binary, &vec![0u8; MAX_FRAME_BYTES + 1], None).is_err());
        // Incomplete complete-frame wrapper.
        assert!(decode_frame(&encoded[..2], MAX_FRAME_BYTES).is_err());
    }

    #[test]
    fn close_ping_pong_encoding() {
        let mask = [9, 8, 7, 6];
        let close = encode_close_frame(1000, "bye", Some(mask)).unwrap();
        let (frame, _) = decode_frame(&close, MAX_FRAME_BYTES).unwrap();
        assert_eq!(frame.opcode, Opcode::Close);
        assert_eq!(&frame.payload[..2], &1000u16.to_be_bytes());
        assert_eq!(&frame.payload[2..], b"bye");
        assert!(encode_close_frame(1000, &"x".repeat(124), None).is_err());

        let ping = encode_ping_frame(b"p", mask).unwrap();
        let (frame, _) = decode_frame(&ping, MAX_FRAME_BYTES).unwrap();
        assert_eq!(frame.opcode, Opcode::Ping);
        assert_eq!(frame.payload, b"p");
        let pong = encode_pong_frame(b"p", mask).unwrap();
        let (frame, _) = decode_frame(&pong, MAX_FRAME_BYTES).unwrap();
        assert_eq!(frame.opcode, Opcode::Pong);
        assert_eq!(frame.payload, b"p");
    }

    #[test]
    fn parses_version_and_targets() {
        let body = br#"{
            "Browser": "Chrome/120.0.0.0",
            "Protocol-Version": "1.3",
            "User-Agent": "Mozilla/5.0",
            "V8-Version": "12.0",
            "WebKit-Version": "537.36",
            "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/browser/abc"
        }"#;
        let version = parse_version(body).unwrap();
        assert_eq!(version.browser, "Chrome/120.0.0.0");
        assert_eq!(version.protocol_version, "1.3");
        assert_eq!(
            version.web_socket_debugger_url,
            "ws://127.0.0.1:9222/devtools/browser/abc"
        );
        assert!(parse_version(b"{}").is_err());
        assert!(parse_version(br#"{"webSocketDebuggerUrl":"http://x"}"#).is_err());
        assert!(parse_version(br#"{"webSocketDebuggerUrl":""}"#).is_err());
        assert!(parse_version(b"nope").is_err());

        let targets = br#"[
            {"id":"A","title":"Page","url":"https://a","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/A","type":"page"},
            {"id":"B","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/B"},
            {"id":"C"},
            {"title":"No id","webSocketDebuggerUrl":"ws://x"},
            {"id":"D","webSocketDebuggerUrl":""},
            42
        ]"#;
        let parsed = parse_targets(targets);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "A");
        assert_eq!(parsed[0].title, "Page");
        assert_eq!(parsed[0].url, "https://a");
        assert_eq!(parsed[1].id, "B");
        assert_eq!(parsed[1].title, "");
        assert!(parse_targets(b"{}").is_empty());
        assert!(parse_targets(b"bad").is_empty());
    }

    #[test]
    fn ws_url_loopback_validation() {
        assert!(parse_ws_url("ws://127.0.0.1:9222/devtools/page/1").is_ok());
        assert!(parse_ws_url("ws://localhost:9222").is_ok());
        assert!(parse_ws_url("ws://[::1]:9222/x").is_ok());
        assert!(parse_ws_url("wss://127.0.0.1:9222/x").is_err());
        assert!(parse_ws_url("http://127.0.0.1:9222/x").is_err());
        assert!(parse_ws_url("ws://example.com:9222/x").is_err());
        assert!(parse_ws_url("ws://192.168.1.5:9222/x").is_err());
        assert!(parse_ws_url("ws://user@127.0.0.1:9222/x").is_err());
        assert!(parse_ws_url("ws://127.0.0.1:0/x").is_err());
        assert!(parse_ws_url("ws://127.0.0.1:notaport/x").is_err());

        assert!(CdpClient::connect("wss://127.0.0.1:9222/x").is_err());
        assert!(CdpClient::connect("ws://example.com:9222/x").is_err());
    }

    // ---- in-process loopback mock WebSocket server ---- //

    fn read_ws_frame(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<Frame> {
        loop {
            match try_decode_frame(buf, MAX_FRAME_BYTES) {
                Ok(Some((frame, consumed))) => {
                    buf.drain(..consumed);
                    return Some(frame);
                }
                Ok(None) => {}
                Err(_) => return None,
            }
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    fn write_server_frame(stream: &mut TcpStream, frame: &[u8]) {
        let _ = stream.write_all(frame);
        let _ = stream.flush();
    }

    fn server_handshake(stream: &mut TcpStream, buf: &mut Vec<u8>) -> bool {
        let mut req = Vec::new();
        loop {
            if find_subslice(&req, b"\r\n\r\n").is_some() {
                break;
            }
            let mut chunk = [0u8; 1024];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return false,
                Ok(n) => req.extend_from_slice(&chunk[..n]),
            }
        }
        let text = String::from_utf8_lossy(&req);
        let key = text.split("\r\n").find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("sec-websocket-key") {
                Some(value.trim().to_string())
            } else {
                None
            }
        });
        let Some(key) = key else {
            return false;
        };
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {}\r\n\r\n",
            handshake_accept(&key)
        );
        if stream.write_all(response.as_bytes()).is_err() {
            return false;
        }
        let _ = stream.flush();
        buf.clear();
        true
    }

    #[test]
    fn cdp_client_roundtrip_with_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            // A signal delivered to the process can interrupt accept(); retry
            // so a sibling test spawning subprocesses cannot fail this mock.
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(pair) => break pair,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("accept failed: {e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut buf = Vec::new();
            if !server_handshake(&mut stream, &mut buf) {
                return;
            }
            while let Some(frame) = read_ws_frame(&mut stream, &mut buf) {
                if frame.opcode == Opcode::Close {
                    break;
                }
                if frame.opcode != Opcode::Text {
                    continue;
                }
                let request: Value = serde_json::from_slice(&frame.payload).unwrap();
                let id = request["id"].clone();
                let method = request["method"].as_str().unwrap_or("");
                // Exercise client pong handling.
                let ping = encode_frame(true, Opcode::Ping, b"hb", None).unwrap();
                write_server_frame(&mut stream, &ping);
                match method {
                    "Page.navigate" => {
                        let response = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"frameId": "F1"}
                        });
                        let bytes = serde_json::to_vec(&response).unwrap();
                        let split = bytes.len() / 2;
                        // First send an unrelated event, then a fragmented reply.
                        let event = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "Page.loadEventFired",
                            "params": {"timestamp": 1.0}
                        });
                        let event_bytes = serde_json::to_vec(&event).unwrap();
                        write_server_frame(
                            &mut stream,
                            &encode_frame(true, Opcode::Text, &event_bytes, None).unwrap(),
                        );
                        write_server_frame(
                            &mut stream,
                            &encode_frame(false, Opcode::Text, &bytes[..split], None).unwrap(),
                        );
                        write_server_frame(
                            &mut stream,
                            &encode_frame(true, Opcode::Continuation, &bytes[split..], None)
                                .unwrap(),
                        );
                    }
                    "Runtime.evaluate" => {
                        let response = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"result": {"type": "string", "value": "ok"}}
                        });
                        let bytes = serde_json::to_vec(&response).unwrap();
                        write_server_frame(
                            &mut stream,
                            &encode_frame(true, Opcode::Text, &bytes, None).unwrap(),
                        );
                    }
                    _ => {
                        let response = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "boom"}
                        });
                        let bytes = serde_json::to_vec(&response).unwrap();
                        write_server_frame(
                            &mut stream,
                            &encode_frame(true, Opcode::Text, &bytes, None).unwrap(),
                        );
                    }
                }
            }
        });

        let url = format!("ws://{addr}/devtools/page/1");
        let mut client = CdpClient::connect(&url).unwrap();
        let result = client
            .send(
                "Page.navigate",
                serde_json::json!({"url": "https://example.com"}),
            )
            .unwrap();
        assert_eq!(result["frameId"], "F1");

        let result = client.runtime_evaluate("1 + 1").unwrap();
        assert_eq!(result["result"]["value"], "ok");

        let err = client.send("Test.fail", serde_json::json!({})).unwrap_err();
        assert!(err.contains("boom"), "err: {err}");
        assert!(err.contains("-32601"), "err: {err}");

        client.close().unwrap();
        server.join().unwrap();
    }
}
