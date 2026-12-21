//! Minimal IMAP + SMTP email client with pure RFC 822 and IMAP parsers.
//!
//! IMAP always uses implicit TLS (port 993 by default). SMTP uses implicit TLS
//! on port 465 and STARTTLS on other ports (587 by default). Passwords are read
//! once from `password_file` at construction and are never included in errors or
//! `Debug` output.

use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::ClientConfig;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use crate::channel::ChannelMessage;
use crate::tls::{self, TlsClient, TlsError};

/// Maximum accepted raw message / IMAP literal size (64 KiB).
pub const MAX_EMAIL_MESSAGE: usize = 64 * 1024;
/// Maximum protocol response line length.
pub const MAX_EMAIL_LINE: usize = 16 * 1024;
/// Maximum password file size read at construction.
pub const MAX_SECRET_BYTES: usize = 8 * 1024;
/// Maximum unseen UIDs handled by one `fetch_unseen` call.
pub const MAX_UNSEEN_BATCH: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Email client error.
#[derive(Debug)]
pub enum EmailError {
    /// Invalid configuration, password file or outgoing field.
    Config(String),
    /// Network I/O error.
    Io(std::io::Error),
    /// Connect, TLS or command timeout.
    Timeout,
    /// TLS configuration or handshake failure.
    Tls(String),
    /// Protocol violation or unexpected server response.
    Protocol(String),
    /// Message, line or literal exceeded a bound.
    TooLarge(String),
    /// Authentication was rejected.
    Auth(String),
    /// Outgoing header field contained CR/LF or another control.
    InvalidHeader(String),
}

impl fmt::Display for EmailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EmailError::Config(s) => write!(f, "invalid email configuration: {s}"),
            EmailError::Io(e) => write!(f, "email network I/O error: {e}"),
            EmailError::Timeout => f.write_str("email operation timed out"),
            EmailError::Tls(s) => write!(f, "email TLS error: {s}"),
            EmailError::Protocol(s) => write!(f, "email protocol error: {s}"),
            EmailError::TooLarge(s) => write!(f, "email payload too large: {s}"),
            EmailError::Auth(s) => write!(f, "email authentication failed: {s}"),
            EmailError::InvalidHeader(s) => write!(f, "invalid email header: {s}"),
        }
    }
}

impl std::error::Error for EmailError {}

impl From<std::io::Error> for EmailError {
    fn from(value: std::io::Error) -> Self {
        EmailError::Io(value)
    }
}

impl From<TlsError> for EmailError {
    fn from(value: TlsError) -> Self {
        match value {
            TlsError::Timeout => EmailError::Timeout,
            TlsError::Io(e) => EmailError::Io(e),
            other => EmailError::Tls(other.to_string()),
        }
    }
}

/// Email channel configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailConfig {
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: String,
    pub password_file: PathBuf,
    pub mailbox: String,
    pub allowed_senders: Vec<String>,
}

impl EmailConfig {
    /// Build a configuration with defaults: IMAP 993, SMTP 587, mailbox INBOX
    /// and no sender restriction.
    pub fn new(
        imap_host: impl Into<String>,
        smtp_host: impl Into<String>,
        username: impl Into<String>,
        password_file: impl Into<PathBuf>,
    ) -> Self {
        Self {
            imap_host: imap_host.into(),
            imap_port: 993,
            smtp_host: smtp_host.into(),
            smtp_port: 587,
            username: username.into(),
            password_file: password_file.into(),
            mailbox: "INBOX".to_owned(),
            allowed_senders: Vec::new(),
        }
    }

    /// Restrict inbound messages to the given sender addresses.
    pub fn with_allowed_senders(mut self, senders: Vec<String>) -> Self {
        self.allowed_senders = senders;
        self
    }
}

/// Parsed RFC 822 message fields needed by the channel adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEmail {
    pub from: String,
    pub message_id: String,
    pub subject: String,
    pub body: String,
}

/// Split headers and body at the first blank line.
fn split_header_body(raw: &[u8]) -> (&[u8], &[u8]) {
    let mut pos = 0usize;
    while pos < raw.len() {
        let (content_end, next_start) = next_line(raw, pos);
        if content_end == pos {
            return (&raw[..pos], &raw[next_start..]);
        }
        if next_start == pos {
            break;
        }
        pos = next_start;
    }
    (raw, &[])
}

/// Return `(content_end_without_crlf, next_line_start)` for the line at `start`.
fn next_line(data: &[u8], start: usize) -> (usize, usize) {
    match data[start..].iter().position(|&b| b == b'\n') {
        Some(relative) => {
            let newline = start + relative;
            let content_end = if newline > start && data[newline - 1] == b'\r' {
                newline - 1
            } else {
                newline
            };
            (content_end, newline + 1)
        }
        None => (data.len(), data.len()),
    }
}

fn trim_line(mut line: &[u8]) -> &[u8] {
    if line.last() == Some(&b'\n') {
        line = &line[..line.len() - 1];
    }
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    line
}

fn parse_headers(header_bytes: &[u8]) -> Result<Vec<(String, String)>, EmailError> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for raw_line in header_bytes.split(|&b| b == b'\n') {
        let mut line = raw_line;
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            continue;
        }
        if line[0] == b' ' || line[0] == b'\t' {
            let Some(last) = headers.last_mut() else {
                return Err(EmailError::Protocol(
                    "folded email header without a preceding header".to_owned(),
                ));
            };
            let continuation = String::from_utf8_lossy(&line[1..]);
            let continuation = continuation.trim();
            if !continuation.is_empty() {
                if !last.1.is_empty() {
                    last.1.push(' ');
                }
                last.1.push_str(continuation);
            }
            continue;
        }
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            return Err(EmailError::Protocol(
                "malformed email header line".to_owned(),
            ));
        };
        let name = String::from_utf8_lossy(&line[..colon])
            .trim()
            .to_ascii_lowercase();
        if name.is_empty()
            || name
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(EmailError::Protocol(
                "invalid email header field name".to_owned(),
            ));
        }
        let value = String::from_utf8_lossy(&line[colon + 1..])
            .trim()
            .to_owned();
        headers.push((name, value));
    }
    Ok(headers)
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// Parse an RFC 822 message: folded headers, From / Message-ID / Subject and
/// the first text/plain body (multipart, base64 and quoted-printable aware).
pub fn parse_rfc822(raw: &[u8]) -> Result<ParsedEmail, EmailError> {
    let (header_bytes, body_bytes) = split_header_body(raw);
    let headers = parse_headers(header_bytes)?;
    let from = header_value(&headers, "from").unwrap_or("").to_owned();
    let message_id = header_value(&headers, "message-id")
        .unwrap_or("")
        .to_owned();
    let subject = header_value(&headers, "subject").unwrap_or("").to_owned();
    let content_type = header_value(&headers, "content-type");
    let cte = header_value(&headers, "content-transfer-encoding");
    let body = extract_text_body(body_bytes, content_type, cte)?;
    Ok(ParsedEmail {
        from,
        message_id,
        subject,
        body,
    })
}

#[derive(Debug, Clone)]
struct ContentType {
    media: String,
    params: Vec<(String, String)>,
}

fn parse_content_type(value: &str) -> ContentType {
    let mut parts = value.split(';');
    let media = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let media = if media.is_empty() {
        "text/plain".to_owned()
    } else {
        media
    };
    let mut params = Vec::new();
    for part in parts {
        let Some((name, val)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let mut val = val.trim();
        if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
            val = &val[1..val.len() - 1];
        }
        params.push((name, val.to_owned()));
    }
    ContentType { media, params }
}

fn content_param<'a>(content: &'a ContentType, name: &str) -> Option<&'a str> {
    content
        .params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn extract_text_body(
    body: &[u8],
    content_type: Option<&str>,
    cte: Option<&str>,
) -> Result<String, EmailError> {
    let parsed = parse_content_type(content_type.unwrap_or("text/plain"));
    if parsed.media.starts_with("multipart/") {
        let boundary = content_param(&parsed, "boundary").ok_or_else(|| {
            EmailError::Protocol("multipart email has no boundary parameter".to_owned())
        })?;
        return extract_multipart_text(body, boundary);
    }
    let decoded = decode_transfer(body, cte)?;
    Ok(decode_bytes(&decoded, content_param(&parsed, "charset")))
}

fn is_boundary_line(line: &[u8], delimiter: &[u8]) -> bool {
    if line.len() < delimiter.len() || &line[..delimiter.len()] != delimiter {
        return false;
    }
    let rest = &line[delimiter.len()..];
    let closing = rest.starts_with(b"--") && rest[2..].iter().all(|b| b.is_ascii_whitespace());
    closing || rest.iter().all(|b| b.is_ascii_whitespace())
}

fn is_closing_boundary(line: &[u8], delimiter: &[u8]) -> bool {
    if line.len() < delimiter.len() || &line[..delimiter.len()] != delimiter {
        return false;
    }
    let rest = &line[delimiter.len()..];
    rest.starts_with(b"--") && rest[2..].iter().all(|b| b.is_ascii_whitespace())
}

fn extract_multipart_text(body: &[u8], boundary: &str) -> Result<String, EmailError> {
    if boundary.is_empty() || boundary.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err(EmailError::Protocol(
            "invalid multipart boundary parameter".to_owned(),
        ));
    }
    let delimiter = format!("--{boundary}").into_bytes();
    let mut parts: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    let mut in_part = false;
    let mut part_start = 0usize;
    let mut previous_content_end = 0usize;
    while pos < body.len() {
        let (content_end, next_start) = next_line(body, pos);
        let line = &body[pos..content_end];
        if is_boundary_line(line, &delimiter) {
            if in_part {
                parts.push((part_start, previous_content_end));
                in_part = false;
            }
            if is_closing_boundary(line, &delimiter) {
                break;
            }
            in_part = true;
            part_start = next_start;
            previous_content_end = next_start;
        } else if in_part {
            previous_content_end = content_end;
        }
        if next_start == pos {
            break;
        }
        pos = next_start;
    }
    if in_part {
        parts.push((part_start, body.len()));
    }
    if parts.is_empty() {
        return Err(EmailError::Protocol(
            "multipart email contains no parts".to_owned(),
        ));
    }
    for (start, end) in parts {
        let part = &body[start..end];
        let (part_headers_raw, part_body) = split_header_body(part);
        let part_headers = parse_headers(part_headers_raw)?;
        let part_type =
            parse_content_type(header_value(&part_headers, "content-type").unwrap_or("text/plain"));
        if part_type.media == "text/plain" {
            let decoded = decode_transfer(
                part_body,
                header_value(&part_headers, "content-transfer-encoding"),
            )?;
            return Ok(decode_bytes(&decoded, content_param(&part_type, "charset")));
        }
    }
    Err(EmailError::Protocol(
        "multipart email has no text/plain part".to_owned(),
    ))
}

fn decode_transfer(body: &[u8], cte: Option<&str>) -> Result<Vec<u8>, EmailError> {
    let Some(cte) = cte else {
        return Ok(body.to_vec());
    };
    let cte = cte.trim().to_ascii_lowercase();
    if cte.starts_with("base64") {
        base64_decode(body)
    } else if cte.starts_with("quoted-printable") {
        Ok(quoted_printable_decode(body))
    } else {
        Ok(body.to_vec())
    }
}

fn decode_bytes(bytes: &[u8], charset: Option<&str>) -> String {
    match charset.map(|value| value.to_ascii_lowercase()) {
        Some(charset)
            if charset.contains("iso-8859-1")
                || charset.contains("latin1")
                || charset == "latin-1" =>
        {
            bytes.iter().map(|&byte| char::from(byte)).collect()
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Minimal standard base64 decoder (ignores ASCII whitespace, stops at `=`).
pub fn base64_decode(input: &[u8]) -> Result<Vec<u8>, EmailError> {
    let mut output = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for &byte in input {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            break;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => {
                return Err(EmailError::Protocol(
                    "invalid character in base64 payload".to_owned(),
                ))
            }
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
            buffer &= (1u32 << bits) - 1;
        }
    }
    Ok(output)
}

/// Minimal standard base64 encoder used for SMTP `AUTH LOGIN`.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let triple = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        output.push(char::from(TABLE[((triple >> 18) & 0x3f) as usize]));
        output.push(char::from(TABLE[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            output.push(char::from(TABLE[((triple >> 6) & 0x3f) as usize]));
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(char::from(TABLE[(triple & 0x3f) as usize]));
        } else {
            output.push('=');
        }
    }
    output
}

/// Minimal quoted-printable decoder (`=XX` and soft line breaks).
pub fn quoted_printable_decode(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0usize;
    while index < input.len() {
        if input[index] != b'=' {
            output.push(input[index]);
            index += 1;
            continue;
        }
        if input.get(index + 1) == Some(&b'\n') {
            index += 2;
            continue;
        }
        if input.get(index + 1) == Some(&b'\r') && input.get(index + 2) == Some(&b'\n') {
            index += 3;
            continue;
        }
        if let (Some(high), Some(low)) = (
            input.get(index + 1).and_then(|&b| hex_value(b)),
            input.get(index + 2).and_then(|&b| hex_value(b)),
        ) {
            output.push((high << 4) | low);
            index += 3;
            continue;
        }
        output.push(b'=');
        index += 1;
    }
    output
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Parse an IMAP `UID SEARCH` response (`* SEARCH 1 2 3`), sorted and deduped.
pub fn parse_imap_search_response(data: &[u8]) -> Result<Vec<u32>, EmailError> {
    let mut uids = Vec::new();
    for raw_line in data.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(trim_line(raw_line));
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("* SEARCH") else {
            continue;
        };
        for token in rest.split_whitespace() {
            let uid: u32 = token.parse().map_err(|_| {
                EmailError::Protocol("invalid UID in IMAP SEARCH response".to_owned())
            })?;
            uids.push(uid);
        }
    }
    uids.sort_unstable();
    uids.dedup();
    Ok(uids)
}

fn parse_literal_size(line: &[u8]) -> Result<Option<usize>, EmailError> {
    if !line.ends_with(b"}") {
        return Ok(None);
    }
    let Some(open) = line.iter().rposition(|&b| b == b'{') else {
        return Ok(None);
    };
    let inner = &line[open + 1..line.len() - 1];
    let digits = inner.strip_suffix(b"+").unwrap_or(inner);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return Err(EmailError::Protocol(
            "malformed IMAP literal size".to_owned(),
        ));
    }
    let text = std::str::from_utf8(digits)
        .map_err(|_| EmailError::Protocol("malformed IMAP literal size".to_owned()))?;
    let size = text
        .parse::<usize>()
        .map_err(|_| EmailError::TooLarge("IMAP literal size overflows".to_owned()))?;
    Ok(Some(size))
}

fn parse_fetch_uid(line: &str) -> Option<u32> {
    let cleaned = line.replace(['(', ')'], " ");
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    for (index, token) in tokens.iter().enumerate() {
        if token.eq_ignore_ascii_case("UID") {
            return tokens.get(index + 1).and_then(|value| value.parse().ok());
        }
    }
    None
}

/// Parse an IMAP `UID FETCH ... BODY[]` response into `(uid, raw_message)`.
///
/// Supports `{n}` and `{n+}` literal syntax. Only the first literal of each
/// FETCH entry is returned and oversized literals are rejected.
pub fn parse_imap_fetch_response(data: &[u8]) -> Result<Vec<(u32, Vec<u8>)>, EmailError> {
    let mut results = Vec::new();
    let mut position = 0usize;
    while position < data.len() {
        let (content_end, next_start) = next_line(data, position);
        let line = &data[position..content_end];
        let line_text = String::from_utf8_lossy(line);
        let is_fetch =
            line.starts_with(b"* ") && line_text.to_ascii_uppercase().contains(" FETCH ");
        if is_fetch {
            let uid = parse_fetch_uid(&line_text).ok_or_else(|| {
                EmailError::Protocol("IMAP FETCH response is missing UID".to_owned())
            })?;
            if let Some(size) = parse_literal_size(line)? {
                if size > MAX_EMAIL_MESSAGE {
                    return Err(EmailError::TooLarge(format!(
                        "IMAP literal exceeds {MAX_EMAIL_MESSAGE} bytes"
                    )));
                }
                let literal_start = next_start;
                let literal_end = literal_start.checked_add(size).ok_or_else(|| {
                    EmailError::TooLarge("IMAP literal offset overflow".to_owned())
                })?;
                if literal_end > data.len() {
                    return Err(EmailError::Protocol(
                        "truncated IMAP literal in FETCH response".to_owned(),
                    ));
                }
                results.push((uid, data[literal_start..literal_end].to_vec()));
                position = literal_end;
            } else {
                position = next_start;
            }
        } else {
            position = next_start;
        }
    }
    Ok(results)
}

/// Extract the bare email address from a `From` header value.
pub fn extract_email_address(raw: &str) -> Option<String> {
    if let Some(start) = raw.rfind('<') {
        if let Some(relative) = raw[start..].find('>') {
            let address = raw[start + 1..start + relative].trim();
            if !address.is_empty() {
                return Some(address.to_owned());
            }
        }
    }
    let trimmed = raw.trim();
    if trimmed.contains('@') && !trimmed.chars().any(char::is_whitespace) {
        return Some(trimmed.to_owned());
    }
    for token in trimmed.split_whitespace() {
        if token.contains('@') {
            let cleaned =
                token.trim_matches(|c| matches!(c, '<' | '>' | '(' | ')' | ',' | ';' | '"' | '\''));
            if !cleaned.is_empty() {
                return Some(cleaned.to_owned());
            }
        }
    }
    None
}

fn sender_allowed(from: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let Some(address) = extract_email_address(from) else {
        return false;
    };
    allowed.iter().any(|entry| {
        entry.trim().eq_ignore_ascii_case(&address)
            || extract_email_address(entry)
                .is_some_and(|allowed_address| allowed_address.eq_ignore_ascii_case(&address))
    })
}

/// Email client with IMAP fetch and SMTP send.
pub struct EmailClient {
    config: EmailConfig,
    password: String,
    tls_config: Arc<ClientConfig>,
}

impl fmt::Debug for EmailClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailClient")
            .field("config", &self.config)
            .field("password", &"[redacted]")
            .finish_non_exhaustive()
    }
}

impl EmailClient {
    /// Build a client, reading the password file once at construction.
    pub fn new(config: EmailConfig) -> Result<Self, EmailError> {
        Self::new_with_roots(config, None)
    }

    /// Build a client with optional extra PEM trust roots (private CA tests).
    pub fn new_with_roots(
        config: EmailConfig,
        custom_roots_pem: Option<&[u8]>,
    ) -> Result<Self, EmailError> {
        validate_config(&config)?;
        let password = read_password_file(&config.password_file)?;
        let tls = TlsClient::new(custom_roots_pem).map_err(|e| EmailError::Tls(e.to_string()))?;
        Ok(Self {
            config,
            password,
            tls_config: tls.tls_config(),
        })
    }

    /// Fetch unseen messages, filter by `allowed_senders`, mark them `\Seen`
    /// and return channel messages.
    pub async fn fetch_unseen(&self) -> Result<Vec<ChannelMessage>, EmailError> {
        let stream = tls::connect_raw_tls(
            &self.config.imap_host,
            self.config.imap_port,
            self.tls_config.clone(),
            CONNECT_TIMEOUT,
        )
        .await?;
        let mut reader = BufReader::new(stream);
        let greeting =
            tokio::time::timeout(IO_TIMEOUT, read_bounded_line(&mut reader, MAX_EMAIL_LINE))
                .await
                .map_err(|_| EmailError::Timeout)??;
        let Some(greeting) = greeting else {
            return Err(EmailError::Protocol(
                "IMAP connection closed before greeting".to_owned(),
            ));
        };
        check_imap_greeting(&greeting)?;

        let mut tag_counter = 0u32;
        let tag = next_tag(&mut tag_counter);
        let login = format!(
            "LOGIN {} {}",
            imap_quote(&self.config.username)?,
            imap_quote(&self.password)?
        );
        imap_command(&mut reader, &tag, &login, 16 * 1024).await?;

        let tag = next_tag(&mut tag_counter);
        let select = format!("SELECT {}", imap_quote(&self.config.mailbox)?);
        imap_command(&mut reader, &tag, &select, 64 * 1024).await?;

        let tag = next_tag(&mut tag_counter);
        let search = imap_command(&mut reader, &tag, "UID SEARCH UNSEEN", 64 * 1024).await?;
        let uids = parse_imap_search_response(&search)?;
        let mut messages = Vec::new();
        let ts = unix_secs();
        for uid in uids.into_iter().take(MAX_UNSEEN_BATCH) {
            let tag = next_tag(&mut tag_counter);
            let fetch = imap_command(
                &mut reader,
                &tag,
                &format!("UID FETCH {uid} BODY.PEEK[]"),
                MAX_EMAIL_MESSAGE + 16 * 1024,
            )
            .await?;
            let mut entries = parse_imap_fetch_response(&fetch)?;
            let Some(index) = entries.iter().position(|(entry_uid, _)| *entry_uid == uid) else {
                return Err(EmailError::Protocol(
                    "IMAP FETCH response did not match requested UID".to_owned(),
                ));
            };
            let raw = entries.swap_remove(index).1;
            let email = parse_rfc822(&raw)?;

            let tag = next_tag(&mut tag_counter);
            imap_command(
                &mut reader,
                &tag,
                &format!("UID STORE {uid} +FLAGS (\\Seen)"),
                16 * 1024,
            )
            .await?;

            if !sender_allowed(&email.from, &self.config.allowed_senders) {
                continue;
            }
            let message_id = email.message_id.trim();
            let id = if message_id.is_empty() {
                format!("email:{uid}@unix:{ts}")
            } else {
                message_id.to_owned()
            };
            let chat_id =
                extract_email_address(&email.from).unwrap_or_else(|| email.from.trim().to_owned());
            let body = email.body.trim_end_matches(['\r', '\n']);
            messages.push(ChannelMessage {
                id,
                sender_id: email.from,
                chat_id,
                text: format!("{}\n\n{body}", email.subject),
                edited: false,
            });
        }
        Ok(messages)
    }

    /// Send a plain-text email via SMTP (implicit TLS on 465, STARTTLS otherwise).
    pub async fn send(&self, to: &str, subject: &str, body: &str) -> Result<(), EmailError> {
        validate_recipient(to)?;
        validate_header_field("subject", subject)?;
        validate_header_field("from", &self.config.username)?;

        let mut message = build_smtp_message(&self.config.username, to, subject, body)?;
        if !message.ends_with(b"\r\n") {
            message.extend_from_slice(b"\r\n");
        }
        message.extend_from_slice(b".\r\n");

        if self.config.smtp_port == 465 {
            let mut reader = self.smtp_connect_implicit().await?;
            self.smtp_session(&mut reader, to, &message).await
        } else {
            let mut reader = self.smtp_connect_starttls().await?;
            self.smtp_session(&mut reader, to, &message).await
        }
    }

    async fn smtp_connect_implicit(&self) -> Result<BufReader<TlsStream<TcpStream>>, EmailError> {
        let stream = tls::connect_raw_tls(
            &self.config.smtp_host,
            self.config.smtp_port,
            self.tls_config.clone(),
            CONNECT_TIMEOUT,
        )
        .await?;
        let mut reader = BufReader::new(stream);
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(&mut reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 220, false)?;
        Ok(reader)
    }

    async fn smtp_connect_starttls(&self) -> Result<BufReader<TlsStream<TcpStream>>, EmailError> {
        let tcp = tls::connect_raw_tcp(
            &self.config.smtp_host,
            self.config.smtp_port,
            CONNECT_TIMEOUT,
        )
        .await?;
        let mut plain = BufReader::new(tcp);
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(&mut plain))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 220, false)?;
        smtp_write_buffered(&mut plain, b"EHLO picohermes\r\n").await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(&mut plain))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 250, false)?;
        smtp_write_buffered(&mut plain, b"STARTTLS\r\n").await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(&mut plain))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 220, false)?;
        if !plain.buffer().is_empty() {
            return Err(EmailError::Protocol(
                "unexpected buffered SMTP data before TLS handshake".to_owned(),
            ));
        }
        let tcp = plain.into_inner();
        let stream = tls::handshake_raw_tls(
            &self.config.smtp_host,
            tcp,
            self.tls_config.clone(),
            CONNECT_TIMEOUT,
        )
        .await?;
        Ok(BufReader::new(stream))
    }

    async fn smtp_session<S>(
        &self,
        reader: &mut BufReader<S>,
        to: &str,
        message: &[u8],
    ) -> Result<(), EmailError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        smtp_write_buffered(reader, b"EHLO picohermes\r\n").await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 250, false)?;

        smtp_write_buffered(reader, b"AUTH LOGIN\r\n").await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 334, true)?;

        let user = format!("{}\r\n", base64_encode(self.config.username.as_bytes()));
        smtp_write_buffered(reader, user.as_bytes()).await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 334, true)?;

        let pass = format!("{}\r\n", base64_encode(self.password.as_bytes()));
        smtp_write_buffered(reader, pass.as_bytes()).await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 235, true)?;

        let mail_from = format!("MAIL FROM:<{}>\r\n", self.config.username);
        smtp_write_buffered(reader, mail_from.as_bytes()).await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 250, false)?;

        let rcpt_to = format!("RCPT TO:<{to}>\r\n");
        smtp_write_buffered(reader, rcpt_to.as_bytes()).await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        if response.0 != 250 && response.0 != 251 {
            return Err(EmailError::Protocol(format!(
                "SMTP RCPT TO rejected with {}: {}",
                response.0, response.1
            )));
        }

        smtp_write_buffered(reader, b"DATA\r\n").await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 354, false)?;

        smtp_write_buffered(reader, message).await?;
        let response = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader))
            .await
            .map_err(|_| EmailError::Timeout)??;
        smtp_check(response.0, &response.1, 250, false)?;

        let _ = smtp_write_buffered(reader, b"QUIT\r\n").await;
        let quit = tokio::time::timeout(IO_TIMEOUT, smtp_read_response(reader)).await;
        if let Ok(Ok((status, text))) = quit {
            smtp_check(status, &text, 221, false)?;
        }
        Ok(())
    }
}

fn validate_config(config: &EmailConfig) -> Result<(), EmailError> {
    for (name, value) in [
        ("imap_host", config.imap_host.as_str()),
        ("smtp_host", config.smtp_host.as_str()),
    ] {
        if value.is_empty()
            || value
                .bytes()
                .any(|b| b == b'\r' || b == b'\n' || b == 0 || b.is_ascii_whitespace())
        {
            return Err(EmailError::Config(format!(
                "{name} must be non-empty with no whitespace or controls"
            )));
        }
    }
    if config.imap_port == 0 || config.smtp_port == 0 {
        return Err(EmailError::Config("ports must be non-zero".to_owned()));
    }
    if config.username.is_empty()
        || config
            .username
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(EmailError::Config(
            "username must be non-empty without CR, LF or NUL".to_owned(),
        ));
    }
    if config.mailbox.is_empty()
        || config
            .mailbox
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(EmailError::Config(
            "mailbox must be non-empty without CR, LF or NUL".to_owned(),
        ));
    }
    Ok(())
}

fn read_password_file(path: &Path) -> Result<String, EmailError> {
    let file = std::fs::File::open(path)
        .map_err(|e| EmailError::Config(format!("cannot open password file: {e}")))?;
    let mut buf = Vec::new();
    file.take((MAX_SECRET_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| EmailError::Config(format!("cannot read password file: {e}")))?;
    if buf.len() > MAX_SECRET_BYTES {
        return Err(EmailError::TooLarge(format!(
            "password file exceeds {MAX_SECRET_BYTES} bytes"
        )));
    }
    while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
        buf.pop();
    }
    let password = String::from_utf8(buf)
        .map_err(|_| EmailError::Config("password file is not UTF-8".to_owned()))?;
    if password.is_empty() {
        return Err(EmailError::Config("password file is empty".to_owned()));
    }
    if password.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(EmailError::Config(
            "password must not contain CR, LF or NUL".to_owned(),
        ));
    }
    Ok(password)
}

fn imap_quote(value: &str) -> Result<String, EmailError> {
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(EmailError::Config(
            "IMAP string must not contain CR, LF or NUL".to_owned(),
        ));
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        if ch == '"' || ch == '\\' {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    Ok(quoted)
}

fn next_tag(counter: &mut u32) -> String {
    *counter = counter.wrapping_add(1);
    format!("A{:04}", *counter)
}

fn check_imap_greeting(line: &[u8]) -> Result<(), EmailError> {
    let text = String::from_utf8_lossy(trim_line(line));
    let upper = text.to_ascii_uppercase();
    if upper.starts_with("* OK") || upper.starts_with("* PREAUTH") {
        Ok(())
    } else {
        Err(EmailError::Protocol(
            "unexpected IMAP server greeting".to_owned(),
        ))
    }
}

fn is_tagged_line(line: &[u8], tag: &str) -> bool {
    let tag = tag.as_bytes();
    line.len() > tag.len() && &line[..tag.len()] == tag && line[tag.len()] == b' '
}

async fn imap_command<S>(
    reader: &mut BufReader<S>,
    tag: &str,
    command: &str,
    max_response: usize,
) -> Result<Vec<u8>, EmailError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if command.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(EmailError::Config(
            "IMAP command must not contain CR, LF or NUL".to_owned(),
        ));
    }
    let line = format!("{tag} {command}\r\n");
    let stream = reader.get_mut();
    tokio::time::timeout(IO_TIMEOUT, async {
        stream.write_all(line.as_bytes()).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| EmailError::Timeout)??;

    let response = tokio::time::timeout(
        IO_TIMEOUT,
        imap_read_until_tagged(reader, tag, max_response),
    )
    .await
    .map_err(|_| EmailError::Timeout)??;
    check_tagged_ok(&response, tag)?;
    Ok(response)
}

async fn imap_read_until_tagged<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    tag: &str,
    max_response: usize,
) -> Result<Vec<u8>, EmailError> {
    let mut accumulated = Vec::new();
    loop {
        let Some(line) = read_bounded_line(reader, MAX_EMAIL_LINE).await? else {
            return Err(EmailError::Protocol(
                "IMAP connection closed before tagged response".to_owned(),
            ));
        };
        accumulated.extend_from_slice(&line);
        if accumulated.len() > max_response {
            return Err(EmailError::TooLarge(format!(
                "IMAP response exceeds {max_response} bytes"
            )));
        }
        let trimmed = trim_line(&line);
        if let Some(size) = parse_literal_size(trimmed)? {
            if size > MAX_EMAIL_MESSAGE {
                return Err(EmailError::TooLarge(format!(
                    "IMAP literal exceeds {MAX_EMAIL_MESSAGE} bytes"
                )));
            }
            if accumulated.len() + size > max_response {
                return Err(EmailError::TooLarge(format!(
                    "IMAP response exceeds {max_response} bytes"
                )));
            }
            let mut literal = vec![0u8; size];
            reader.read_exact(&mut literal).await?;
            accumulated.extend_from_slice(&literal);
            continue;
        }
        if is_tagged_line(trimmed, tag) {
            return Ok(accumulated);
        }
    }
}

fn check_tagged_ok(response: &[u8], tag: &str) -> Result<(), EmailError> {
    for raw_line in response.split(|&b| b == b'\n') {
        let trimmed = trim_line(raw_line);
        if !is_tagged_line(trimmed, tag) {
            continue;
        }
        let status = String::from_utf8_lossy(&trimmed[tag.len() + 1..]);
        let mut parts = status.split_whitespace();
        let code = parts.next().unwrap_or("");
        if code.eq_ignore_ascii_case("OK") {
            return Ok(());
        }
        return Err(EmailError::Protocol(format!(
            "IMAP server rejected command: {code}"
        )));
    }
    Err(EmailError::Protocol(
        "IMAP response missing tagged completion".to_owned(),
    ))
}

fn validate_header_field(name: &str, value: &str) -> Result<(), EmailError> {
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(EmailError::InvalidHeader(format!(
            "SMTP {name} must not contain CR, LF or NUL"
        )));
    }
    Ok(())
}

fn validate_recipient(to: &str) -> Result<(), EmailError> {
    if to.is_empty()
        || to.bytes().any(|b| {
            b == b'\r' || b == b'\n' || b == 0 || b == b'<' || b == b'>' || b.is_ascii_whitespace()
        })
    {
        return Err(EmailError::Config(
            "recipient must be a single non-empty address without CR/LF".to_owned(),
        ));
    }
    Ok(())
}

fn normalize_crlf(text: &str) -> String {
    let mut output = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                output.push_str("\r\n");
            }
            '\n' => output.push_str("\r\n"),
            _ => output.push(ch),
        }
    }
    output
}

fn dot_stuff(body: &str) -> String {
    let normalized = normalize_crlf(body);
    let mut output = String::with_capacity(normalized.len() + 16);
    for (index, line) in normalized.split("\r\n").enumerate() {
        if index > 0 {
            output.push_str("\r\n");
        }
        if line.starts_with('.') {
            output.push('.');
        }
        output.push_str(line);
    }
    output
}

/// Build an RFC 5322 text message with CRLF headers and dot-stuffed body.
///
/// Rejects CR/LF/NUL in the From, To and Subject header fields.
pub fn build_smtp_message(
    from: &str,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<Vec<u8>, EmailError> {
    validate_header_field("from", from)?;
    validate_header_field("to", to)?;
    validate_header_field("subject", subject)?;
    let headers = format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n"
    );
    let mut output = headers.into_bytes();
    output.extend_from_slice(dot_stuff(body).as_bytes());
    Ok(output)
}

async fn smtp_write_buffered<S>(reader: &mut BufReader<S>, bytes: &[u8]) -> Result<(), EmailError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let stream = reader.get_mut();
    tokio::time::timeout(IO_TIMEOUT, async {
        stream.write_all(bytes).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| EmailError::Timeout)??;
    Ok(())
}

async fn smtp_read_response<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<(u16, String), EmailError> {
    let mut status: Option<u16> = None;
    let mut text = String::new();
    let mut lines = 0usize;
    loop {
        lines += 1;
        if lines > 64 {
            return Err(EmailError::Protocol(
                "SMTP response has too many continuation lines".to_owned(),
            ));
        }
        let Some(line) = read_bounded_line(reader, MAX_EMAIL_LINE).await? else {
            return Err(EmailError::Protocol(
                "SMTP connection closed while waiting for response".to_owned(),
            ));
        };
        let trimmed = trim_line(&line);
        if trimmed.len() < 3 || !trimmed[..3].iter().all(u8::is_ascii_digit) {
            return Err(EmailError::Protocol(
                "malformed SMTP response line".to_owned(),
            ));
        }
        let code: u16 = std::str::from_utf8(&trimmed[..3])
            .ok()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| EmailError::Protocol("invalid SMTP status code".to_owned()))?;
        match status {
            Some(existing) if existing != code => {
                return Err(EmailError::Protocol(
                    "SMTP continuation status code mismatch".to_owned(),
                ));
            }
            _ => status = Some(code),
        }
        let separator = trimmed.get(3).copied().unwrap_or(b' ');
        let message = if trimmed.len() > 4 {
            String::from_utf8_lossy(&trimmed[4..]).into_owned()
        } else {
            String::new()
        };
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&message);
        if separator == b' ' {
            return Ok((status.unwrap_or(code), text));
        }
        if separator != b'-' {
            return Err(EmailError::Protocol(
                "malformed SMTP response separator".to_owned(),
            ));
        }
    }
}

fn smtp_check(status: u16, text: &str, expected: u16, auth_phase: bool) -> Result<(), EmailError> {
    if status == expected {
        return Ok(());
    }
    let message = format!("SMTP server returned {status}: {text}");
    if auth_phase && status == 535 {
        Err(EmailError::Auth(message))
    } else {
        Err(EmailError::Protocol(message))
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> Result<Option<Vec<u8>>, EmailError> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            return Ok(Some(line));
        }
        if let Some(position) = available.iter().position(|&b| b == b'\n') {
            let take = position + 1;
            if line.len() + take > max {
                return Err(EmailError::TooLarge(format!(
                    "email protocol line exceeds {max} bytes"
                )));
            }
            line.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(Some(line));
        }
        let len = available.len();
        if line.len() + len > max {
            return Err(EmailError::TooLarge(format!(
                "email protocol line exceeds {max} bytes"
            )));
        }
        line.extend_from_slice(available);
        reader.consume(len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_rfc822_and_folded_headers() {
        let raw = b"From: Alice <alice@example.com>\r\nTo: bot@example.com\r\nSubject: Hello\r\n  world\r\n\r\nBody text\r\n";
        let email = parse_rfc822(raw).expect("parse");
        assert_eq!(email.from, "Alice <alice@example.com>");
        assert_eq!(email.subject, "Hello world");
        assert_eq!(email.body, "Body text\r\n");
        assert_eq!(
            extract_email_address(&email.from).as_deref(),
            Some("alice@example.com")
        );
    }

    #[test]
    fn parses_multipart_prefers_first_text_plain() {
        let raw = concat!(
            "From: bob@example.com\r\n",
            "Message-ID: <m1@example.com>\r\n",
            "Subject: Multi\r\n",
            "Content-Type: multipart/alternative; boundary=\"b1\"\r\n",
            "\r\n",
            "--b1\r\n",
            "Content-Type: text/html\r\n",
            "\r\n",
            "<p>ignored</p>\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "SGVsbG8gV29ybGQ=\r\n",
            "--b1--\r\n"
        );
        let email = parse_rfc822(raw.as_bytes()).expect("parse multipart");
        assert_eq!(email.message_id, "<m1@example.com>");
        assert_eq!(email.body, "Hello World");
    }

    #[test]
    fn parses_quoted_printable_and_base64() {
        let raw = b"From: a@b.c\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nCaf=C3=A9 =\r\nline\r\n";
        let email = parse_rfc822(raw).expect("parse qp");
        assert_eq!(email.body, "Caf\u{e9} line\r\n");

        assert_eq!(base64_decode(b"SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(base64_encode(b"Hello"), "SGVsbG8=");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(quoted_printable_decode(b"a=3Db="), b"a=b=");
    }

    #[test]
    fn parses_imap_fetch_response_with_literals() {
        let first = b"Subject: Hi\r\n\r\nBody text\r\n";
        let fetched = format!("* 1 FETCH (UID 42 BODY[] {{{}}}\r\n", first.len());
        let mut response = fetched.into_bytes();
        response.extend_from_slice(first);
        response.extend_from_slice(b")\r\nA003 OK FETCH completed\r\n");
        let parsed = parse_imap_fetch_response(&response).expect("parse fetch");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, 42);
        assert_eq!(parsed[0].1, first.to_vec());

        let second = b"Hello";
        let mut two = format!("* 1 FETCH (UID 7 BODY[] {{{}}}\r\n", first.len()).into_bytes();
        two.extend_from_slice(first);
        two.extend_from_slice(b")\r\n* 2 FETCH (UID 8 BODY.PEEK[] {5+}\r\n");
        two.extend_from_slice(second);
        two.extend_from_slice(b")\r\nA004 OK done\r\n");
        let parsed = parse_imap_fetch_response(&two).expect("parse two fetches");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1], (8, b"Hello".to_vec()));

        let truncated = b"* 1 FETCH (UID 1 BODY[] {100}\r\nshort\r\n";
        assert!(parse_imap_fetch_response(truncated).is_err());
    }

    #[test]
    fn parses_imap_search_response() {
        let parsed =
            parse_imap_search_response(b"* SEARCH 9 3 9 12\r\nA001 OK SEARCH completed\r\n")
                .expect("parse search");
        assert_eq!(parsed, vec![3, 9, 12]);
        assert!(parse_imap_search_response(b"* SEARCH\r\nA001 OK\r\n")
            .unwrap()
            .is_empty());
        assert!(parse_imap_search_response(b"* SEARCH xyz\r\n").is_err());
    }

    #[test]
    fn builds_smtp_message_with_dot_stuffing_and_rejects_headers() {
        let message = build_smtp_message(
            "me@example.com",
            "you@example.com",
            "Hi",
            ".hidden\n..two\nok",
        )
        .expect("build");
        let text = String::from_utf8(message).expect("utf8");
        assert!(text.contains("From: me@example.com\r\n"));
        assert!(text.contains("\r\n..hidden\r\n...two\r\nok"));
        assert!(build_smtp_message(
            "me@example.com",
            "you@example.com",
            "bad\r\nsubject",
            "body"
        )
        .is_err());
        assert!(build_smtp_message("me\r\nexample.com", "you@example.com", "ok", "body").is_err());
        assert!(build_smtp_message("me@example.com", "you\r\n@example.com", "ok", "body").is_err());
    }

    #[test]
    fn sender_filter_matches_case_insensitively() {
        let allowed = vec!["alice@example.com".to_owned()];
        assert!(sender_allowed("Alice <ALICE@example.com>", &allowed));
        assert!(!sender_allowed("Bob <bob@example.com>", &allowed));
        assert!(sender_allowed("anyone@example.com", &[]));
    }

    #[test]
    fn reads_password_file_at_construction_and_redacts_debug() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("pico-wire-email-secret-{}", std::process::id()));
        std::fs::write(&path, "s3cr3t-password\n").expect("write secret");
        let config = EmailConfig::new(
            "imap.example.com",
            "smtp.example.com",
            "user@example.com",
            &path,
        );
        let client = EmailClient::new(config).expect("client");
        let debug = format!("{client:?}");
        assert!(!debug.contains("s3cr3t-password"));
        assert!(debug.contains("[redacted]"));
        let _ = std::fs::remove_file(&path);

        let missing = EmailConfig::new(
            "imap.example.com",
            "smtp.example.com",
            "user@example.com",
            "/nonexistent/pico-wire/password",
        );
        assert!(EmailClient::new(missing).is_err());
    }
}
