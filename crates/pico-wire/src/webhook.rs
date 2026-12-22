//! Bounded plain-HTTP/1.1 webhook server.
//!
//! Serving plain HTTP is intentional: deploy behind a TLS-terminating reverse
//! proxy. The server is deliberately minimal and bounded:
//!
//! * one configured path prefix: `{path}` and any path starting with it (e.g.
//!   `{path}api/chat`) reach the handler, which decides what to do; other
//!   paths get 404; `GET` and `POST` only;
//! * authentication via `x-pico-secret` header or `?secret=` query parameter,
//!   compared in constant time (secrets are never logged);
//! * request head <= 8 KiB, body <= `max_body` (413 before buffering);
//! * response body <= 1 MiB (replaced by a JSON 500 when exceeded);
//! * per-connection read timeout (408 on expiry);
//! * at most `max_connections` concurrent requests (extra connections get 503);
//! * every response carries `Connection: close`.
//!
//! Plain HTTP is intentional: this server is for loopback/local use or must sit
//! behind a TLS-terminating reverse proxy.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// Maximum request line plus header bytes accepted (8 KiB).
pub const MAX_HEAD_BYTES: usize = 8 * 1024;
/// Maximum response body bytes written by [`serve`] (1 MiB).
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Maximum number of request headers accepted.
pub const MAX_HEADERS: usize = 64;

const READ_CHUNK: usize = 2048;
const ACCEPT_POLL: Duration = Duration::from_millis(100);

/// Server configuration for [`serve`].
#[derive(Clone)]
pub struct WebhookConfig {
    /// Listen address, e.g. `127.0.0.1:8080`.
    pub bind: String,
    /// Exact request path to accept, e.g. `/webhook`.
    pub path: String,
    /// Shared secret required in `x-pico-secret` or `?secret=`.
    pub secret: String,
    /// Maximum accepted request body size in bytes.
    pub max_body: usize,
    /// Maximum concurrent connections handled at once.
    pub max_connections: usize,
    /// Per-connection read timeout in seconds.
    pub read_timeout_secs: u64,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:0".to_owned(),
            path: "/".to_owned(),
            secret: String::new(),
            max_body: 65_536,
            max_connections: 8,
            read_timeout_secs: 5,
        }
    }
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("bind", &self.bind)
            .field("path", &self.path)
            .field("secret", &"<redacted>")
            .field("max_body", &self.max_body)
            .field("max_connections", &self.max_connections)
            .field("read_timeout_secs", &self.read_timeout_secs)
            .finish()
    }
}

/// Parsed inbound webhook request handed to a [`WebhookHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookRequest {
    /// Request method (`GET` or `POST`).
    pub method: String,
    /// Request path without the query string.
    pub path: String,
    /// Request headers with lowercase names and trimmed values.
    pub headers: Vec<(String, String)>,
    /// Bounded request body.
    pub body: Vec<u8>,
}

/// Full HTTP response returned by [`WebhookHandler::respond`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookResponse {
    /// HTTP status code (`100..=599`; invalid values become a JSON 500).
    pub status: u16,
    /// Value of the `Content-Type` response header.
    pub content_type: String,
    /// Response body (capped at [`MAX_RESPONSE_BYTES`] by [`serve`]).
    pub body: Vec<u8>,
}

impl WebhookResponse {
    /// JSON response with the default body: `{"ok":true}` for 2xx, empty for
    /// 204, and `{"ok":false,"error":"<reason>"}` otherwise.
    pub fn json(status: u16) -> Self {
        let body = if status == 204 {
            Vec::new()
        } else if (200..300).contains(&status) {
            b"{\"ok\":true}".to_vec()
        } else {
            let phrase = reason_phrase(status);
            let reason = if (400..600).contains(&status) {
                phrase.to_ascii_lowercase()
            } else {
                "error".to_owned()
            };
            error_json(&reason)
        };
        Self {
            status,
            content_type: "application/json".to_owned(),
            body,
        }
    }

    /// HTML response with the given body.
    pub fn html(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type: "text/html; charset=utf-8".to_owned(),
            body: body.into(),
        }
    }

    /// JSON response serializing the given value as the body.
    pub fn json_body(status: u16, value: &serde_json::Value) -> Self {
        let body = serde_json::to_vec(value)
            .unwrap_or_else(|_| b"{\"ok\":false,\"error\":\"internal error\"}".to_vec());
        Self {
            status,
            content_type: "application/json".to_owned(),
            body,
        }
    }

    /// Plain-text response with the given body.
    pub fn text(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".to_owned(),
            body: body.into(),
        }
    }
}

/// Callback invoked for each authenticated request.
pub trait WebhookHandler {
    /// Return the HTTP status to send (`Ok(status)`) or an error message that
    /// is reported as a JSON 500 response.
    fn handle(&self, req: &WebhookRequest) -> Result<u16, String>;

    /// Return the full response for a request.
    ///
    /// The default implementation delegates to [`WebhookHandler::handle`]:
    /// 2xx becomes `{"ok":true}` (204 is empty), any other status becomes a
    /// JSON error, and `Err(message)` becomes a JSON 500.
    fn respond(&self, req: &WebhookRequest) -> WebhookResponse {
        match self.handle(req) {
            Ok(status) if (100..=599).contains(&status) => WebhookResponse::json(status),
            Ok(_) => WebhookResponse::json_body(
                500,
                &serde_json::json!({
                    "ok": false,
                    "error": "handler returned an invalid status code"
                }),
            ),
            Err(message) => WebhookResponse::json_body(
                500,
                &serde_json::json!({ "ok": false, "error": message }),
            ),
        }
    }
}

/// Run the webhook server until `stop` is set.
///
/// The stop flag is polled between accepts; the function returns `Ok(())`
/// within roughly one accept poll interval after it is set.
pub async fn serve(
    config: WebhookConfig,
    handler: Arc<dyn WebhookHandler + Send + Sync>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let listener = TcpListener::bind(&config.bind)
        .await
        .map_err(|e| format!("webhook bind {} failed: {e}", config.bind))?;
    let config = Arc::new(config);
    let semaphore = Arc::new(Semaphore::new(config.max_connections.max(1)));
    let read_timeout = Duration::from_secs(config.read_timeout_secs.max(1));

    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let accepted = tokio::time::timeout(ACCEPT_POLL, listener.accept()).await;
        let (mut stream, _peer) = match accepted {
            Ok(Ok(pair)) => pair,
            Ok(Err(_)) => {
                // Transient accept failure: avoid a hot spin.
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            Err(_elapsed) => continue,
        };
        let _ = stream.set_nodelay(true);

        match semaphore.clone().try_acquire_owned() {
            Ok(permit) => {
                let config = Arc::clone(&config);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_connection(stream, &config, &*handler, read_timeout).await;
                });
            }
            Err(_exhausted) => {
                // At capacity: answer 503 and close without occupying a slot.
                tokio::spawn(async move {
                    write_response(
                        &mut stream,
                        503,
                        "application/json",
                        b"{\"ok\":false,\"error\":\"busy\"}",
                        read_timeout,
                    )
                    .await;
                });
            }
        }
    }
}

enum Reject {
    BadRequest,
    HeadTooLarge,
    BodyTooLarge,
}

struct Head {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    leftover: Vec<u8>,
}

async fn handle_connection(
    mut stream: TcpStream,
    config: &WebhookConfig,
    handler: &(dyn WebhookHandler + Send + Sync),
    read_timeout: Duration,
) {
    let parsed = tokio::time::timeout(read_timeout, read_request(&mut stream, config)).await;
    let head = match parsed {
        Ok(Ok(head)) => head,
        Ok(Err(Reject::BadRequest)) => {
            write_response(
                &mut stream,
                400,
                "application/json",
                b"{\"ok\":false,\"error\":\"bad request\"}",
                read_timeout,
            )
            .await;
            return;
        }
        Ok(Err(Reject::HeadTooLarge)) => {
            write_response(
                &mut stream,
                400,
                "application/json",
                b"{\"ok\":false,\"error\":\"headers too large\"}",
                read_timeout,
            )
            .await;
            return;
        }
        Ok(Err(Reject::BodyTooLarge)) => {
            write_response(
                &mut stream,
                413,
                "application/json",
                b"{\"ok\":false,\"error\":\"payload too large\"}",
                read_timeout,
            )
            .await;
            return;
        }
        Err(_) => {
            write_response(
                &mut stream,
                408,
                "application/json",
                b"{\"ok\":false,\"error\":\"timeout\"}",
                read_timeout,
            )
            .await;
            return;
        }
    };

    if head.method != "GET" && head.method != "POST" {
        write_response(
            &mut stream,
            405,
            "application/json",
            b"{\"ok\":false,\"error\":\"method not allowed\"}",
            read_timeout,
        )
        .await;
        return;
    }

    if !path_matches(&head.path, &config.path) || !authorized(&head, &config.secret) {
        // Wrong path and wrong secret are indistinguishable.
        write_response(
            &mut stream,
            404,
            "application/json",
            b"{\"ok\":false,\"error\":\"not found\"}",
            read_timeout,
        )
        .await;
        return;
    }

    let req = WebhookRequest {
        method: head.method,
        path: head.path,
        headers: head.headers,
        body: head.leftover,
    };

    let mut resp = handler.respond(&req);
    if !(100..=599).contains(&resp.status) {
        resp = WebhookResponse::json_body(
            500,
            &serde_json::json!({
                "ok": false,
                "error": "handler returned an invalid status code"
            }),
        );
    }
    if resp.body.len() > MAX_RESPONSE_BYTES {
        resp = WebhookResponse::json_body(
            500,
            &serde_json::json!({
                "ok": false,
                "error": "response body too large"
            }),
        );
    }
    write_response(
        &mut stream,
        resp.status,
        &resp.content_type,
        &resp.body,
        read_timeout,
    )
    .await;
}

async fn read_request(stream: &mut TcpStream, config: &WebhookConfig) -> Result<Head, Reject> {
    let mut buf: Vec<u8> = Vec::with_capacity(READ_CHUNK);
    let mut tmp = [0u8; READ_CHUNK];
    let terminator = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            if pos + 4 > MAX_HEAD_BYTES {
                return Err(Reject::HeadTooLarge);
            }
            break pos;
        }
        if buf.len() >= MAX_HEAD_BYTES {
            return Err(Reject::HeadTooLarge);
        }
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|_| Reject::BadRequest)?;
        if n == 0 {
            return Err(Reject::BadRequest);
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_bytes = buf[..terminator].to_vec();
    let leftover = buf[terminator + 4..].to_vec();
    if head_bytes.contains(&0) {
        return Err(Reject::BadRequest);
    }
    let head_text = std::str::from_utf8(&head_bytes).map_err(|_| Reject::BadRequest)?;
    let mut lines = head_text.split("\r\n");
    let request_line = lines.next().ok_or(Reject::BadRequest)?;
    let (method, target) = parse_request_line(request_line)?;

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target.to_owned(), String::new()),
    };

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            return Err(Reject::BadRequest);
        }
        if headers.len() >= MAX_HEADERS {
            return Err(Reject::BadRequest);
        }
        headers.push(parse_header_line(line)?);
    }

    let mut content_length: Option<usize> = None;
    for (name, value) in &headers {
        match name.as_str() {
            "content-length" => {
                if value.is_empty()
                    || value.len() > 18
                    || !value.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(Reject::BadRequest);
                }
                let parsed: usize = value.parse().map_err(|_| Reject::BadRequest)?;
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return Err(Reject::BadRequest);
                    }
                }
                content_length = Some(parsed);
            }
            "transfer-encoding" => {
                // Chunked request bodies are not supported; refuse them.
                return Err(Reject::BadRequest);
            }
            _ => {}
        }
    }

    let raw_len = content_length.unwrap_or(0);
    if raw_len > config.max_body {
        // Reject before reading any body bytes.
        return Err(Reject::BodyTooLarge);
    }
    if leftover.len() > raw_len {
        return Err(Reject::BadRequest);
    }
    let mut body = leftover;
    body.reserve(raw_len - body.len());
    while body.len() < raw_len {
        let want = (raw_len - body.len()).min(READ_CHUNK);
        let n = stream
            .read(&mut tmp[..want])
            .await
            .map_err(|_| Reject::BadRequest)?;
        if n == 0 {
            return Err(Reject::BadRequest);
        }
        body.extend_from_slice(&tmp[..n]);
    }

    Ok(Head {
        method: method.to_owned(),
        path,
        query,
        headers,
        leftover: body,
    })
}

fn parse_request_line(line: &str) -> Result<(&str, &str), Reject> {
    let mut parts = line.split(' ');
    let method = parts.next().ok_or(Reject::BadRequest)?;
    let target = parts.next().ok_or(Reject::BadRequest)?;
    let version = parts.next().ok_or(Reject::BadRequest)?;
    if parts.next().is_some() {
        return Err(Reject::BadRequest);
    }
    if method.is_empty() || !method.bytes().all(is_tchar) {
        return Err(Reject::BadRequest);
    }
    if !(version == "HTTP/1.1" || version == "HTTP/1.0") {
        return Err(Reject::BadRequest);
    }
    if !target.starts_with('/') || target.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(Reject::BadRequest);
    }
    Ok((method, target))
}

fn parse_header_line(line: &str) -> Result<(String, String), Reject> {
    if line.starts_with(' ') || line.starts_with('\t') {
        return Err(Reject::BadRequest);
    }
    let Some((name, value)) = line.split_once(':') else {
        return Err(Reject::BadRequest);
    };
    if name.is_empty() || !name.bytes().all(is_tchar) {
        return Err(Reject::BadRequest);
    }
    let value = value.trim_matches(|c| c == ' ' || c == '\t');
    if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(Reject::BadRequest);
    }
    Ok((name.to_ascii_lowercase(), value.to_owned()))
}

fn authorized(head: &Head, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let header_ok = head
        .headers
        .iter()
        .filter(|(name, _)| name == "x-pico-secret")
        .any(|(_, value)| constant_time_eq(value.as_bytes(), secret.as_bytes()));
    let query_ok = query_secret(&head.query)
        .is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), secret.as_bytes()));
    header_ok || query_ok
}

fn query_secret(query: &str) -> Option<&str> {
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "secret" {
                return Some(value);
            }
        }
    }
    None
}

/// Constant-time byte comparison (lengths are not secret).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max = a.len().max(b.len());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..max {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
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

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn error_json(message: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "ok": false, "error": message }))
        .unwrap_or_else(|_| b"{\"ok\":false,\"error\":\"internal error\"}".to_vec())
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

/// Whether a request path lies at or under the configured prefix.
///
/// Sub-paths (`{path}api/chat`, `{path}tasks`, ...) are forwarded to the
/// handler, which is responsible for routing or answering 404.
fn path_matches(request_path: &str, configured: &str) -> bool {
    request_path.starts_with(configured)
}

/// Keep only visible ASCII in a content type to prevent header injection.
fn sanitize_content_type(content_type: &str) -> String {
    let cleaned: String = content_type
        .bytes()
        .filter(|b| (0x20..=0x7e).contains(b))
        .map(char::from)
        .collect();
    if cleaned.trim().is_empty() {
        "application/octet-stream".to_owned()
    } else {
        cleaned
    }
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    timeout: Duration,
) {
    let content_type = sanitize_content_type(content_type);
    let mut response = Vec::with_capacity(body.len() + 128);
    response.extend_from_slice(
        format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reason_phrase(status),
            body.len()
        )
        .as_bytes(),
    );
    response.extend_from_slice(body);
    let _ = tokio::time::timeout(timeout, async {
        stream.write_all(&response).await?;
        stream.shutdown().await
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingHandler {
        seen: Mutex<Vec<WebhookRequest>>,
        status: u16,
        fail: Option<String>,
    }

    impl RecordingHandler {
        fn new(status: u16) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                status,
                fail: None,
            }
        }

        fn failing(message: &str) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                status: 200,
                fail: Some(message.to_owned()),
            }
        }

        fn requests(&self) -> Vec<WebhookRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl WebhookHandler for RecordingHandler {
        fn handle(&self, req: &WebhookRequest) -> Result<u16, String> {
            self.seen.lock().unwrap().push(req.clone());
            match &self.fail {
                Some(message) => Err(message.clone()),
                None => Ok(self.status),
            }
        }
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    fn base_config(secret: &str) -> WebhookConfig {
        WebhookConfig {
            bind: format!("127.0.0.1:{}", free_port()),
            path: "/hook".to_owned(),
            secret: secret.to_owned(),
            max_body: 128,
            max_connections: 8,
            read_timeout_secs: 2,
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    async fn read_all_from(stream: &mut TcpStream) -> String {
        let mut out = Vec::new();
        let _ = stream.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    async fn send_raw(addr: &str, raw: &[u8]) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let _ = stream.write_all(raw).await;
        read_all_from(&mut stream).await
    }

    fn assert_status(response: &str, code: u16) {
        assert!(
            response.starts_with(&format!("HTTP/1.1 {code} ")),
            "expected {code}, got {response:?}"
        );
        assert!(response.contains("Connection: close\r\n"));
    }

    #[test]
    fn auth_ok_via_header_and_query() {
        runtime().block_on(async {
            let config = base_config("topsecret");
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler.clone() as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            let raw = b"GET /hook HTTP/1.1\r\nHost: x\r\nX-Pico-Secret: topsecret\r\n\r\n";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 200);
            assert!(resp.ends_with("{\"ok\":true}"));

            let raw = b"GET /hook?secret=topsecret HTTP/1.1\r\nHost: x\r\n\r\n";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 200);
            assert_eq!(handler.requests().len(), 2);

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn bad_or_missing_secret_and_wrong_path_get_404() {
        runtime().block_on(async {
            let config = base_config("topsecret");
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler.clone() as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            let cases: &[&[u8]] = &[
                b"POST /hook HTTP/1.1\r\nHost: x\r\n\r\n",
                b"POST /hook?secret=wrong HTTP/1.1\r\nHost: x\r\n\r\n",
                b"POST /hook HTTP/1.1\r\nHost: x\r\nx-pico-secret: wrong\r\n\r\n",
                b"POST /other?secret=topsecret HTTP/1.1\r\nHost: x\r\n\r\n",
            ];
            for raw in cases {
                let resp = send_raw(&addr, raw).await;
                assert_status(&resp, 404);
                assert!(!resp.contains("topsecret"));
            }
            assert!(handler.requests().is_empty());

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn post_body_delivered_to_handler() {
        runtime().block_on(async {
            let config = base_config("s3cret");
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(202));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler.clone() as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            let body = b"{\"event\":\"ping\"}";
            let raw = format!(
                "POST /hook HTTP/1.1\r\nHost: x\r\nx-pico-secret: s3cret\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                String::from_utf8_lossy(body)
            );
            let resp = send_raw(&addr, raw.as_bytes()).await;
            assert_status(&resp, 202);
            assert!(resp.ends_with("{\"ok\":true}"));

            let seen = handler.requests();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].method, "POST");
            assert_eq!(seen[0].path, "/hook");
            assert_eq!(seen[0].body, body.to_vec());
            assert!(seen[0]
                .headers
                .iter()
                .any(|(n, v)| n == "x-pico-secret" && v == "s3cret"));

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn handler_error_becomes_json_500() {
        runtime().block_on(async {
            let config = base_config("s3cret");
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::failing("boom \"quoted\""));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            let raw = b"GET /hook?secret=s3cret HTTP/1.1\r\nHost: x\r\n\r\n";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 500);
            let body = resp.split("\r\n\r\n").nth(1).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(parsed["ok"], serde_json::Value::Bool(false));
            assert_eq!(parsed["error"], "boom \"quoted\"");

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn oversized_body_rejected_413_without_reading_body() {
        runtime().block_on(async {
            let mut config = base_config("s3cret");
            config.max_body = 16;
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler.clone() as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Declare a body larger than max_body and send none of it: the
            // server must answer immediately from the header alone.
            let raw = b"POST /hook HTTP/1.1\r\nHost: x\r\nx-pico-secret: s3cret\r\nContent-Length: 17\r\n\r\n";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 413);
            assert!(handler.requests().is_empty());

            // Exactly max_body is accepted.
            let raw = b"POST /hook HTTP/1.1\r\nHost: x\r\nx-pico-secret: s3cret\r\nContent-Length: 16\r\n\r\n0123456789abcdef";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 200);
            assert_eq!(handler.requests()[0].body.len(), 16);

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn oversized_header_block_rejected_400() {
        runtime().block_on(async {
            let config = base_config("s3cret");
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            let mut raw = b"GET /hook HTTP/1.1\r\nHost: x\r\nX-Big: ".to_vec();
            raw.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES));
            raw.extend_from_slice(b"\r\n\r\n");
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            let _ = stream.write_all(&raw).await;
            let resp = read_all_from(&mut stream).await;
            assert_status(&resp, 400);

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn malformed_requests_rejected_400() {
        runtime().block_on(async {
            let config = base_config("s3cret");
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            for raw in [
                &b"GARBAGE\r\n\r\n"[..],
                &b"GET /hook HTTP/2.0\r\n\r\n"[..],
                &b"GET /hook HTTP/1.1\r\nBad Header: x\r\n\r\n"[..],
                &b"GET /hook HTTP/1.1\r\n folded: x\r\n\r\n"[..],
                &b"GET /hook HTTP/1.1\r\nContent-Length: abc\r\n\r\n"[..],
                &b"GET /hook HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"[..],
            ] {
                let resp = send_raw(&addr, raw).await;
                assert_status(&resp, 400);
            }

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn unsupported_method_rejected_405() {
        runtime().block_on(async {
            let config = base_config("s3cret");
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            let raw = b"DELETE /hook?secret=s3cret HTTP/1.1\r\nHost: x\r\n\r\n";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 405);

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn concurrent_connection_cap_returns_503() {
        runtime().block_on(async {
            let mut config = base_config("s3cret");
            config.max_connections = 1;
            config.read_timeout_secs = 5;
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Hold the single permit with an incomplete request head.
            let mut holder = TcpStream::connect(&addr).await.unwrap();
            holder
                .write_all(b"GET /hook HTTP/1.1\r\nHost: x\r\n")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;

            let mut second = TcpStream::connect(&addr).await.unwrap();
            second
                .write_all(b"GET /hook?secret=s3cret HTTP/1.1\r\nHost: x\r\n\r\n")
                .await
                .unwrap();
            let resp = read_all_from(&mut second).await;
            assert_status(&resp, 503);

            drop(holder);
            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn idle_connection_times_out() {
        runtime().block_on(async {
            let mut config = base_config("s3cret");
            config.read_timeout_secs = 1;
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream.write_all(b"GET /hook HTTP/1.1\r\n").await.unwrap();
            let resp = tokio::time::timeout(Duration::from_secs(3), read_all_from(&mut stream))
                .await
                .expect("server should close idle connection after read timeout");
            assert_status(&resp, 408);

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }

    #[test]
    fn stop_flag_exits_cleanly() {
        runtime().block_on(async {
            let config = base_config("s3cret");
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop.store(true, Ordering::SeqCst);
            let result = tokio::time::timeout(Duration::from_secs(1), server)
                .await
                .expect("serve should stop promptly")
                .unwrap();
            assert_eq!(result, Ok(()));
        });
    }

    #[test]
    fn constant_time_compare_matches_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"ab", b"abc"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    #[test]
    fn config_debug_redacts_secret() {
        let config = base_config("hide-me");
        let text = format!("{config:?}");
        assert!(!text.contains("hide-me"));
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn response_constructors_shape_status_and_body() {
        let ok = WebhookResponse::json(200);
        assert_eq!(ok.status, 200);
        assert_eq!(ok.content_type, "application/json");
        assert_eq!(ok.body, b"{\"ok\":true}");

        let no_content = WebhookResponse::json(204);
        assert!(no_content.body.is_empty());

        let not_found = WebhookResponse::json(404);
        assert_eq!(not_found.status, 404);
        let parsed: serde_json::Value = serde_json::from_slice(&not_found.body).unwrap();
        assert_eq!(parsed["ok"], serde_json::Value::Bool(false));
        assert_eq!(parsed["error"], "not found");

        let page = WebhookResponse::html(200, "<h1>x</h1>");
        assert_eq!(page.status, 200);
        assert!(page.content_type.starts_with("text/html"));
        assert_eq!(page.body, b"<h1>x</h1>");

        let custom = WebhookResponse::json_body(502, &serde_json::json!({"error": "upstream"}));
        assert_eq!(custom.status, 502);
        let parsed: serde_json::Value = serde_json::from_slice(&custom.body).unwrap();
        assert_eq!(parsed["error"], "upstream");

        let plain = WebhookResponse::text(400, "nope");
        assert_eq!(plain.status, 400);
        assert!(plain.content_type.starts_with("text/plain"));
        assert_eq!(plain.body, b"nope");
    }

    #[test]
    fn respond_default_delegates_to_handle() {
        let req = WebhookRequest {
            method: "GET".into(),
            path: "/hook".into(),
            headers: Vec::new(),
            body: Vec::new(),
        };

        let resp = RecordingHandler::new(200).respond(&req);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"{\"ok\":true}");

        let resp = RecordingHandler::new(204).respond(&req);
        assert_eq!(resp.status, 204);
        assert!(resp.body.is_empty());

        let resp = RecordingHandler::new(404).respond(&req);
        assert_eq!(resp.status, 404);
        let parsed: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(parsed["ok"], serde_json::Value::Bool(false));

        let resp = RecordingHandler::failing("boom").respond(&req);
        assert_eq!(resp.status, 500);
        let parsed: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(parsed["error"], "boom");
    }

    struct HtmlHandler {
        body_len: usize,
    }

    impl WebhookHandler for HtmlHandler {
        fn handle(&self, _req: &WebhookRequest) -> Result<u16, String> {
            Ok(200)
        }

        fn respond(&self, _req: &WebhookRequest) -> WebhookResponse {
            WebhookResponse::html(200, vec![b'a'; self.body_len])
        }
    }

    #[test]
    fn serve_uses_respond_content_type_and_caps_body_at_1mib() {
        runtime().block_on(async {
            let config = base_config("s3cret");
            let addr = config.bind.clone();
            let handler = Arc::new(HtmlHandler {
                body_len: MAX_RESPONSE_BYTES + 1,
            });
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Over the cap: the server replaces the body with a JSON 500.
            let raw = b"GET /hook?secret=s3cret HTTP/1.1\r\nHost: x\r\n\r\n";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 500);
            let body = resp.split("\r\n\r\n").nth(1).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(parsed["ok"], serde_json::Value::Bool(false));
            assert!(body.len() < 256);

            // Within the cap: HTML content type is preserved.
            let config = base_config("s3cret");
            let addr = config.bind.clone();
            let handler = Arc::new(HtmlHandler { body_len: 64 });
            let server2 = tokio::spawn(serve(
                config,
                handler as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;
            let raw = b"GET /hook?secret=s3cret HTTP/1.1\r\nHost: x\r\n\r\n";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 200);
            assert!(resp.contains("Content-Type: text/html; charset=utf-8\r\n"));
            let (head, body) = resp.split_once("\r\n\r\n").unwrap();
            assert!(head.contains("Content-Length: 64"));
            assert_eq!(body.len(), 64);

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
            server2.await.unwrap().unwrap();
        });
    }

    #[test]
    fn subpaths_under_configured_path_reach_handler() {
        runtime().block_on(async {
            let config = base_config("s3cret");
            let addr = config.bind.clone();
            let handler = Arc::new(RecordingHandler::new(200));
            let stop = Arc::new(AtomicBool::new(false));
            let server = tokio::spawn(serve(
                config,
                handler.clone() as Arc<dyn WebhookHandler + Send + Sync>,
                Arc::clone(&stop),
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Unauthenticated sub-path is still indistinguishable from 404.
            let raw = b"POST /hookapi/chat HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 404);

            let raw = b"POST /hookapi/chat HTTP/1.1\r\nHost: x\r\nx-pico-secret: s3cret\r\nContent-Length: 2\r\n\r\n{}";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 200);
            assert_eq!(handler.requests()[0].path, "/hookapi/chat");

            let raw = b"GET /unrelated?secret=s3cret HTTP/1.1\r\nHost: x\r\n\r\n";
            let resp = send_raw(&addr, raw).await;
            assert_status(&resp, 404);

            stop.store(true, Ordering::SeqCst);
            server.await.unwrap().unwrap();
        });
    }
}
