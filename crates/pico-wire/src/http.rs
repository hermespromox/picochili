//! Bounded HTTP/1.1 response reader.
//!
//! Only the response side of an HTTPS GET is implemented. The parser is
//! intentionally strict and allocates only inside fixed caps:
//!
//! * response head <= 16 KiB, header line <= 8 KiB, at most 64 headers;
//! * decoded body <= 512 KiB (`Content-Length` is rejected above the cap and
//!   chunked bodies are checked before each chunk is read);
//! * no automatic decompression and no `Accept-Encoding` negotiation beyond
//!   sending `identity`; a non-identity `Content-Encoding` is rejected so the
//!   decoded-size bound cannot be bypassed.

use std::fmt;

use tokio::io::{AsyncRead, AsyncReadExt};

/// Maximum total bytes of status line plus headers (including CRLFs).
pub const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Maximum number of response headers.
pub const MAX_HEADERS: usize = 64;
/// Maximum size of one header line, excluding CRLF.
pub const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
/// Maximum decoded response body size (512 KiB).
pub const MAX_RESPONSE_BYTES: usize = 512 * 1024;
/// Maximum length of a chunk-size line, including extensions.
pub const MAX_CHUNK_LINE_BYTES: usize = 1024;

const READ_CHUNK: usize = 4096;

/// HTTP version supported on the response path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpVersion {
    Http10,
    Http11,
}

/// Parsed and validated response head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    pub version: HttpVersion,
    pub status: u16,
    pub reason: String,
    headers: Vec<(String, String)>,
    content_length: Option<usize>,
    chunked: bool,
    empty_body: bool,
}

impl ResponseHead {
    /// First header value matching `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Iterate over all headers as `(lowercase-name, value)` pairs.
    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.headers.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    /// Validated `Content-Length`, if present.
    pub fn content_length(&self) -> Option<usize> {
        self.content_length
    }

    /// Whether the body uses chunked transfer coding.
    pub fn is_chunked(&self) -> bool {
        self.chunked
    }
}

/// HTTP decoding error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// EOF before the response head terminator.
    IncompleteHead,
    /// Response head exceeded 16 KiB or a header line exceeded 8 KiB.
    HeadTooLarge,
    /// More than 64 response headers.
    TooManyHeaders,
    /// Malformed status line.
    StatusLine(&'static str),
    /// Malformed header line.
    HeaderLine(&'static str),
    /// Status code unsupported on this path (1xx/protocol switch).
    UnsupportedStatus,
    /// Response body would exceed 512 KiB.
    ResponseTooLarge,
    /// `Content-Length` headers disagreed or conflicted with chunked framing.
    ConflictingFraming,
    /// Transfer-Encoding was present but not exactly `chunked`.
    UnsupportedTransferEncoding,
    /// Server attempted to use a content coding other than identity.
    UnsupportedContentEncoding,
    /// Body ended before the framed length.
    UnexpectedEof,
    /// A chunk-size line was malformed or too long.
    MalformedChunk(&'static str),
    /// A chunked line exceeded its line bound.
    LineTooLong,
    /// Underlying stream error.
    Io(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::IncompleteHead => f.write_str("HTTP response head ended prematurely"),
            HttpError::HeadTooLarge => f.write_str("HTTP response head exceeds 16 KiB"),
            HttpError::TooManyHeaders => f.write_str("HTTP response has more than 64 headers"),
            HttpError::StatusLine(s) => write!(f, "invalid HTTP status line: {s}"),
            HttpError::HeaderLine(s) => write!(f, "invalid HTTP header: {s}"),
            HttpError::UnsupportedStatus => f.write_str("unsupported HTTP status class"),
            HttpError::ResponseTooLarge => f.write_str("HTTP response body exceeds 512 KiB"),
            HttpError::ConflictingFraming => f.write_str("conflicting HTTP message framing"),
            HttpError::UnsupportedTransferEncoding => {
                f.write_str("unsupported HTTP transfer encoding")
            }
            HttpError::UnsupportedContentEncoding => {
                f.write_str("unsupported HTTP content encoding (decompression disabled)")
            }
            HttpError::UnexpectedEof => f.write_str("HTTP body ended prematurely"),
            HttpError::MalformedChunk(s) => write!(f, "malformed HTTP chunk: {s}"),
            HttpError::LineTooLong => f.write_str("HTTP chunked line exceeds its bound"),
            HttpError::Io(s) => write!(f, "HTTP stream I/O error: {s}"),
        }
    }
}

impl std::error::Error for HttpError {}

impl From<std::io::Error> for HttpError {
    fn from(value: std::io::Error) -> Self {
        HttpError::Io(value.to_string())
    }
}

/// Incremental buffered reader for a bounded HTTP/1.1 response.
pub struct HttpReader<R> {
    inner: R,
    buf: Vec<u8>,
    max_body: usize,
}

impl<R: AsyncRead + Unpin> HttpReader<R> {
    /// Wrap an async stream. The stream may also be a `&[u8]` in tests.
    pub fn new(inner: R) -> Self {
        Self::with_max_body(inner, MAX_RESPONSE_BYTES)
    }

    /// Wrap an async stream with an explicit response-body cap (the buffered
    /// client passes `HttpLimits::response_max`; the default stays 512 KiB).
    pub fn with_max_body(inner: R, max_body: usize) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(READ_CHUNK),
            max_body,
        }
    }

    /// Consume the reader after `read_head`, returning the stream and any
    /// already-buffered body bytes. Used by the streaming client.
    pub(crate) fn into_parts(self) -> (R, Vec<u8>) {
        (self.inner, self.buf)
    }

    /// Read and validate the status line and headers.
    pub async fn read_head(&mut self) -> Result<ResponseHead, HttpError> {
        loop {
            if let Some(pos) = find_subslice(&self.buf, b"\r\n\r\n") {
                if pos + 4 > MAX_HEAD_BYTES {
                    return Err(HttpError::HeadTooLarge);
                }
                let head_bytes = self.buf[..pos].to_vec();
                self.buf.drain(..pos + 4);
                let head = parse_head(&head_bytes)?;
                if head.content_length().is_some_and(|len| len > self.max_body) {
                    return Err(HttpError::ResponseTooLarge);
                }
                return Ok(head);
            }
            if self.buf.len() >= MAX_HEAD_BYTES {
                return Err(HttpError::HeadTooLarge);
            }
            if self.read_more().await? == 0 {
                return Err(HttpError::IncompleteHead);
            }
        }
    }

    /// Read the bounded body according to `head` framing.
    pub async fn read_body(&mut self, head: &ResponseHead) -> Result<Vec<u8>, HttpError> {
        if head.empty_body {
            return Ok(Vec::new());
        }
        let mut body = Vec::new();
        if head.chunked {
            self.read_chunked(&mut body).await?;
        } else if let Some(len) = head.content_length {
            if len > self.max_body {
                return Err(HttpError::ResponseTooLarge);
            }
            self.read_exact_append(len, &mut body).await?;
        } else {
            self.read_to_eof_bounded(&mut body).await?;
        }
        Ok(body)
    }

    async fn read_more(&mut self) -> Result<usize, HttpError> {
        let mut tmp = [0u8; READ_CHUNK];
        let n = self.inner.read(&mut tmp).await?;
        if n > 0 {
            self.buf.extend_from_slice(&tmp[..n]);
        }
        Ok(n)
    }

    async fn read_exact_into(&mut self, out: &mut [u8]) -> Result<(), HttpError> {
        let mut pos = 0usize;
        while pos < out.len() {
            if !self.buf.is_empty() {
                let take = (out.len() - pos).min(self.buf.len());
                out[pos..pos + take].copy_from_slice(&self.buf[..take]);
                self.buf.drain(..take);
                pos += take;
            } else {
                let n = self.inner.read(&mut out[pos..]).await?;
                if n == 0 {
                    return Err(HttpError::UnexpectedEof);
                }
                pos += n;
            }
        }
        Ok(())
    }

    async fn read_exact_append(&mut self, len: usize, out: &mut Vec<u8>) -> Result<(), HttpError> {
        let start = out.len();
        if len > self.max_body.saturating_sub(start) {
            return Err(HttpError::ResponseTooLarge);
        }
        while out.len() - start < len {
            if !self.buf.is_empty() {
                let need = len - (out.len() - start);
                let take = need.min(self.buf.len());
                out.extend_from_slice(&self.buf[..take]);
                self.buf.drain(..take);
            } else {
                let mut tmp = [0u8; READ_CHUNK];
                let n = self.inner.read(&mut tmp).await?;
                if n == 0 {
                    return Err(HttpError::UnexpectedEof);
                }
                let need = len - (out.len() - start);
                let take = need.min(n);
                out.extend_from_slice(&tmp[..take]);
                if take < n {
                    self.buf.extend_from_slice(&tmp[take..n]);
                }
            }
        }
        Ok(())
    }

    async fn read_to_eof_bounded(&mut self, out: &mut Vec<u8>) -> Result<(), HttpError> {
        loop {
            if !self.buf.is_empty() {
                let buf = std::mem::take(&mut self.buf);
                if out.len() + buf.len() > self.max_body {
                    return Err(HttpError::ResponseTooLarge);
                }
                out.extend_from_slice(&buf);
                self.buf = buf;
                self.buf.clear();
            }
            let mut tmp = [0u8; READ_CHUNK];
            let n = self.inner.read(&mut tmp).await?;
            if n == 0 {
                return Ok(());
            }
            if out.len() + n > self.max_body {
                return Err(HttpError::ResponseTooLarge);
            }
            out.extend_from_slice(&tmp[..n]);
        }
    }

    async fn read_line_bounded(&mut self, max: usize) -> Result<Vec<u8>, HttpError> {
        loop {
            if let Some(pos) = find_subslice(&self.buf, b"\r\n") {
                if pos > max {
                    return Err(HttpError::LineTooLong);
                }
                let line = self.buf[..pos].to_vec();
                self.buf.drain(..pos + 2);
                return Ok(line);
            }
            if self.buf.len() > max + 1 {
                return Err(HttpError::LineTooLong);
            }
            if self.read_more().await? == 0 {
                return Err(HttpError::UnexpectedEof);
            }
        }
    }

    async fn read_chunked(&mut self, out: &mut Vec<u8>) -> Result<(), HttpError> {
        loop {
            let line = self.read_line_bounded(MAX_CHUNK_LINE_BYTES).await?;
            let size_part = match line.iter().position(|&b| b == b';') {
                Some(i) => &line[..i],
                None => &line[..],
            };
            if size_part.is_empty() || size_part.len() > 16 {
                return Err(HttpError::MalformedChunk("invalid chunk size"));
            }
            if !size_part.iter().all(u8::is_ascii_hexdigit) {
                return Err(HttpError::MalformedChunk("chunk size is not hex"));
            }
            let size_str = std::str::from_utf8(size_part)
                .map_err(|_| HttpError::MalformedChunk("chunk size not UTF-8"))?;
            let size = u64::from_str_radix(size_str, 16)
                .map_err(|_| HttpError::MalformedChunk("chunk size overflow"))?;
            if size > self.max_body as u64 || out.len() as u64 + size > self.max_body as u64 {
                return Err(HttpError::ResponseTooLarge);
            }
            if size == 0 {
                self.read_trailers().await?;
                return Ok(());
            }
            self.read_exact_append(size as usize, out).await?;
            let mut crlf = [0u8; 2];
            self.read_exact_into(&mut crlf).await.map_err(|e| match e {
                HttpError::UnexpectedEof => {
                    HttpError::MalformedChunk("missing CRLF after chunk data")
                }
                other => other,
            })?;
            if &crlf != b"\r\n" {
                return Err(HttpError::MalformedChunk("chunk data not followed by CRLF"));
            }
        }
    }

    async fn read_trailers(&mut self) -> Result<(), HttpError> {
        let mut bytes = 0usize;
        let mut count = 0usize;
        loop {
            let line = self.read_line_bounded(MAX_HEADER_LINE_BYTES).await?;
            bytes += line.len() + 2;
            if bytes > MAX_HEAD_BYTES {
                return Err(HttpError::HeadTooLarge);
            }
            if line.is_empty() {
                return Ok(());
            }
            count += 1;
            if count > MAX_HEADERS {
                return Err(HttpError::TooManyHeaders);
            }
            parse_header_line(&line)?;
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_head(bytes: &[u8]) -> Result<ResponseHead, HttpError> {
    if bytes.is_empty() {
        return Err(HttpError::StatusLine("empty response head"));
    }
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    loop {
        if let Some(rel) = find_subslice(&bytes[start..], b"\r\n") {
            let line = &bytes[start..start + rel];
            lines.push(line);
            start += rel + 2;
            if start > bytes.len() {
                break;
            }
            if start == bytes.len() {
                lines.push(&[]);
                break;
            }
        } else {
            lines.push(&bytes[start..]);
            break;
        }
    }
    for line in &lines {
        if line.contains(&b'\r') || line.contains(&b'\n') {
            return Err(HttpError::StatusLine("bare CR or LF in head"));
        }
    }
    let status_line = lines[0];
    if status_line.len() > MAX_HEADER_LINE_BYTES {
        return Err(HttpError::HeadTooLarge);
    }
    let (version, status, reason) = parse_status_line(status_line)?;
    if status < 200 {
        return Err(HttpError::UnsupportedStatus);
    }

    let mut headers = Vec::new();
    for line in &lines[1..] {
        if line.is_empty() {
            return Err(HttpError::HeaderLine("empty header line"));
        }
        if line.len() > MAX_HEADER_LINE_BYTES {
            return Err(HttpError::HeadTooLarge);
        }
        if headers.len() >= MAX_HEADERS {
            return Err(HttpError::TooManyHeaders);
        }
        headers.push(parse_header_line(line)?);
    }

    let mut content_lengths: Vec<usize> = Vec::new();
    let mut transfer_codings: Vec<String> = Vec::new();
    let mut has_non_identity_encoding = false;
    for (name, value) in &headers {
        match name.as_str() {
            "content-length" => {
                let trimmed = value.trim();
                if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(HttpError::HeaderLine("invalid Content-Length"));
                }
                if trimmed.len() > 10 {
                    return Err(HttpError::ResponseTooLarge);
                }
                let parsed: usize = trimmed.parse().map_err(|_| HttpError::ResponseTooLarge)?;
                if let Some(prev) = content_lengths.first() {
                    if *prev != parsed {
                        return Err(HttpError::ConflictingFraming);
                    }
                }
                content_lengths.push(parsed);
            }
            "transfer-encoding" => {
                for token in value.split(',') {
                    let token = token.trim();
                    if token.is_empty() {
                        return Err(HttpError::UnsupportedTransferEncoding);
                    }
                    transfer_codings.push(token.to_ascii_lowercase());
                }
            }
            "content-encoding" => {
                for token in value.split(',') {
                    let token = token.trim();
                    if token.is_empty() {
                        return Err(HttpError::UnsupportedContentEncoding);
                    }
                    if !token.eq_ignore_ascii_case("identity") {
                        has_non_identity_encoding = true;
                    }
                }
            }
            _ => {}
        }
    }
    if has_non_identity_encoding {
        return Err(HttpError::UnsupportedContentEncoding);
    }
    if !transfer_codings.is_empty() {
        if !content_lengths.is_empty() {
            return Err(HttpError::ConflictingFraming);
        }
        if transfer_codings.len() != 1 || transfer_codings[0] != "chunked" {
            return Err(HttpError::UnsupportedTransferEncoding);
        }
    }
    let chunked = !transfer_codings.is_empty();
    let content_length = content_lengths.first().copied();
    let empty_body = matches!(status, 204 | 304);

    Ok(ResponseHead {
        version,
        status,
        reason,
        headers,
        content_length,
        chunked,
        empty_body,
    })
}

fn parse_status_line(line: &[u8]) -> Result<(HttpVersion, u16, String), HttpError> {
    let text = std::str::from_utf8(line).map_err(|_| HttpError::StatusLine("not UTF-8"))?;
    let (version, rest) = if let Some(rest) = text.strip_prefix("HTTP/1.1 ") {
        (HttpVersion::Http11, rest)
    } else if let Some(rest) = text.strip_prefix("HTTP/1.0 ") {
        (HttpVersion::Http10, rest)
    } else {
        return Err(HttpError::StatusLine("unsupported version"));
    };
    let bytes = rest.as_bytes();
    if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_digit) {
        return Err(HttpError::StatusLine("invalid status code"));
    }
    let status: u16 = rest[..3]
        .parse()
        .map_err(|_| HttpError::StatusLine("invalid status code"))?;
    if !(100..=599).contains(&status) {
        return Err(HttpError::StatusLine("status code out of range"));
    }
    let reason = if bytes.len() == 3 {
        String::new()
    } else if bytes[3] == b' ' {
        let reason = &rest[4..];
        if reason.chars().any(|c| c.is_control() && c != '\t') {
            return Err(HttpError::StatusLine("control character in reason"));
        }
        reason.to_owned()
    } else {
        return Err(HttpError::StatusLine("missing space after status"));
    };
    Ok((version, status, reason))
}

fn parse_header_line(line: &[u8]) -> Result<(String, String), HttpError> {
    if line.first().is_some_and(|b| *b == b' ' || *b == b'\t') {
        return Err(HttpError::HeaderLine("obsolete line folding"));
    }
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return Err(HttpError::HeaderLine("missing colon"));
    };
    let name_bytes = &line[..colon];
    if name_bytes.is_empty() || !name_bytes.iter().all(|b| is_tchar(*b)) {
        return Err(HttpError::HeaderLine("invalid header name"));
    }
    let name = std::str::from_utf8(name_bytes)
        .map_err(|_| HttpError::HeaderLine("header name not ASCII"))?
        .to_ascii_lowercase();
    let mut value = &line[colon + 1..];
    while let Some((&first, rest)) = value.split_first() {
        if first == b' ' || first == b'\t' {
            value = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = value.split_last() {
        if last == b' ' || last == b'\t' {
            value = rest;
        } else {
            break;
        }
    }
    if value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(HttpError::HeaderLine("control character in value"));
    }
    let value = std::str::from_utf8(value)
        .map_err(|_| HttpError::HeaderLine("header value not UTF-8"))?
        .to_owned();
    Ok((name, value))
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn decode(input: &[u8]) -> Result<(ResponseHead, Vec<u8>), HttpError> {
        let mut reader = HttpReader::new(input);
        let head = reader.read_head().await?;
        let body = reader.read_body(&head).await?;
        Ok((head, body))
    }

    #[test]
    fn parses_content_length_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
        let (head, body) = futures_block_on(decode(raw)).unwrap();
        assert_eq!(head.version, HttpVersion::Http11);
        assert_eq!(head.status, 200);
        assert_eq!(head.reason, "OK");
        assert_eq!(head.header("content-type"), Some("application/json"));
        assert_eq!(head.header("CONTENT-LENGTH"), Some("11"));
        assert_eq!(head.content_length(), Some(11));
        assert!(!head.is_chunked());
        assert_eq!(body, b"{\"ok\":true}");
    }

    #[test]
    fn response_over_512k_content_length_rejected_at_head() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 524289\r\n\r\n";
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::ResponseTooLarge);

        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 524288\r\n\r\n";
        let head = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap();
        assert_eq!(head.content_length(), Some(MAX_RESPONSE_BYTES));
    }

    #[test]
    fn configured_body_limit_allows_large_release_asset_head() {
        // Updater transport uses a 16 MiB limit; the 512 KiB default stays strict.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 7408064\r\n\r\n";
        let head = futures_block_on(async {
            let mut reader = HttpReader::with_max_body(&raw[..], 16 * 1024 * 1024);
            reader.read_head().await
        })
        .unwrap();
        assert_eq!(head.content_length(), Some(7_408_064));

        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 7408064\r\n\r\n";
        let err = futures_block_on(async {
            let mut reader = HttpReader::with_max_body(&raw[..], 1024);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::ResponseTooLarge);

        // Chunked body reading honours the configured limit too (0xa > 8).
        let raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\na\r\n0123456789\r\n0\r\n\r\n";
        let err = futures_block_on(async {
            let mut reader = HttpReader::with_max_body(&raw[..], 8);
            let head = reader.read_head().await.unwrap();
            reader.read_body(&head).await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::ResponseTooLarge);
    }

    #[test]
    fn too_many_headers_rejected() {
        let mut raw = b"HTTP/1.1 200 OK\r\n".to_vec();
        for i in 0..=MAX_HEADERS {
            raw.extend_from_slice(format!("X-H-{i}: v\r\n").as_bytes());
        }
        raw.extend_from_slice(b"\r\n");
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::TooManyHeaders);
    }

    #[test]
    fn oversized_head_rejected() {
        let mut raw = b"HTTP/1.1 200 OK\r\nX-Big: ".to_vec();
        raw.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES));
        raw.extend_from_slice(b"\r\n\r\n");
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::HeadTooLarge);
    }

    #[test]
    fn oversized_header_line_rejected() {
        let mut raw = b"HTTP/1.1 200 OK\r\nX-Big: ".to_vec();
        raw.extend(std::iter::repeat_n(b'a', MAX_HEADER_LINE_BYTES));
        raw.extend_from_slice(b"\r\n\r\n");
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::HeadTooLarge);
    }

    #[test]
    fn invalid_status_lines_rejected() {
        for raw in [
            &b"HTTP/2 200 OK\r\n\r\n"[..],
            &b"http/1.1 200 OK\r\n\r\n"[..],
            &b"HTTP/1.1 20 OK\r\n\r\n"[..],
            &b"HTTP/1.1 2000 OK\r\n\r\n"[..],
            &b"HTTP/1.1 999 Weird\r\n\r\n"[..],
            &b"HTTP/1.1 200OK\r\n\r\n"[..],
        ] {
            let result = futures_block_on(async {
                let mut reader = HttpReader::new(raw);
                reader.read_head().await
            });
            assert!(
                result.is_err(),
                "expected rejection for {:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[test]
    fn informational_status_rejected() {
        let raw = b"HTTP/1.1 100 Continue\r\n\r\n";
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::UnsupportedStatus);
    }

    #[test]
    fn obs_fold_rejected() {
        let raw = b"HTTP/1.1 200 OK\r\nX-A: one\r\n two\r\n\r\n";
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert!(matches!(err, HttpError::HeaderLine(_)));
    }

    #[test]
    fn invalid_header_name_rejected() {
        let raw = b"HTTP/1.1 200 OK\r\nBad Name: v\r\n\r\n";
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert!(matches!(err, HttpError::HeaderLine(_)));
    }

    #[test]
    fn duplicate_content_length_conflict_rejected() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nx";
        let err = futures_block_on(decode(raw)).unwrap_err();
        assert_eq!(err, HttpError::ConflictingFraming);

        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx";
        let (_, body) = futures_block_on(decode(raw)).unwrap();
        assert_eq!(body, b"x");
    }

    #[test]
    fn content_length_plus_chunked_rejected() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n";
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::ConflictingFraming);
    }

    #[test]
    fn unsupported_transfer_encoding_rejected() {
        for te in [&b"gzip"[..], &b"chunked, gzip"[..], &b"identity"[..]] {
            let raw = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: {}\r\n\r\n",
                String::from_utf8_lossy(te)
            );
            let err = futures_block_on(async {
                let mut reader = HttpReader::new(raw.as_bytes());
                reader.read_head().await
            })
            .unwrap_err();
            assert_eq!(err, HttpError::UnsupportedTransferEncoding);
        }
    }

    #[test]
    fn automatic_decompression_disabled() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\nxx";
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::UnsupportedContentEncoding);

        let raw = b"HTTP/1.1 200 OK\r\nContent-Encoding: identity\r\nContent-Length: 2\r\n\r\nok";
        let (_, body) = futures_block_on(decode(raw)).unwrap();
        assert_eq!(body, b"ok");
    }

    #[test]
    fn chunked_body_decoded_with_extensions_and_trailers() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4;ext=1\r\nWiki\r\n5\r\npedia\r\n0\r\nX-Trailer: yes\r\n\r\n";
        let (head, body) = futures_block_on(decode(raw)).unwrap();
        assert!(head.is_chunked());
        assert_eq!(body, b"Wikipedia");
    }

    #[test]
    fn chunked_oversize_rejected_before_reading_data() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n80001\r\n";
        let err = futures_block_on(decode(raw)).unwrap_err();
        assert_eq!(err, HttpError::ResponseTooLarge);

        // Cumulative chunk sizes are bounded too.
        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        raw.extend_from_slice(b"40000\r\n");
        raw.extend(std::iter::repeat_n(b'a', 0x40000));
        raw.extend_from_slice(b"\r\n");
        raw.extend_from_slice(b"40001\r\n");
        let err = futures_block_on(decode(&raw)).unwrap_err();
        assert_eq!(err, HttpError::ResponseTooLarge);
    }

    #[test]
    fn malformed_chunk_size_rejected() {
        for raw in [
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n"[..],
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\r\n"[..],
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n-1\r\n"[..],
        ] {
            let err = futures_block_on(decode(raw)).unwrap_err();
            assert!(
                matches!(err, HttpError::MalformedChunk(_)),
                "unexpected {err:?} for {:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[test]
    fn chunk_missing_crlf_rejected() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWikiXX0\r\n\r\n";
        let err = futures_block_on(decode(raw)).unwrap_err();
        assert!(matches!(err, HttpError::MalformedChunk(_)));
    }

    #[test]
    fn truncated_content_length_body_rejected() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort";
        let err = futures_block_on(decode(raw)).unwrap_err();
        assert_eq!(err, HttpError::UnexpectedEof);
    }

    #[test]
    fn close_delimited_body_is_bounded() {
        let raw = b"HTTP/1.1 200 OK\r\n\r\nhello";
        let (_, body) = futures_block_on(decode(raw)).unwrap();
        assert_eq!(body, b"hello");

        let mut raw = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        raw.extend(std::iter::repeat_n(b'a', MAX_RESPONSE_BYTES + 1));
        let err = futures_block_on(decode(&raw)).unwrap_err();
        assert_eq!(err, HttpError::ResponseTooLarge);
    }

    #[test]
    fn incomplete_and_bare_lf_heads_rejected() {
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&b"HTTP/1.1 200 OK\r\n\r\n"[..0]);
            reader.read_head().await
        })
        .unwrap_err();
        assert_eq!(err, HttpError::IncompleteHead);

        let raw = b"HTTP/1.1 200 OK\nX-A: 1\n\n";
        let err = futures_block_on(async {
            let mut reader = HttpReader::new(&raw[..]);
            reader.read_head().await
        })
        .unwrap_err();
        assert!(matches!(
            err,
            HttpError::IncompleteHead | HttpError::HeadTooLarge
        ));
    }

    #[test]
    fn no_content_status_has_empty_body() {
        let raw = b"HTTP/1.1 204 No Content\r\nContent-Length: 5\r\n\r\n";
        let (head, body) = futures_block_on(decode(raw)).unwrap();
        assert_eq!(head.status, 204);
        assert!(body.is_empty());
    }

    // Minimal current-thread runtime helper so tests do not need tokio::test
    // (and therefore do not enable tokio's `macros` feature).
    fn futures_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }
}
