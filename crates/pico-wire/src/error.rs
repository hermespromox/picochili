//! Client limits and classified HTTP errors.

use std::fmt;
use std::time::Duration;

/// Bounds applied to every client operation. Defaults match spec §2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpLimits {
    /// TCP connect + DNS + TLS handshake timeout (5 s).
    pub connect_timeout: Duration,
    /// Per-read/write idle timeout (30 s).
    pub stream_idle: Duration,
    /// Maximum serialized request bytes (256 KiB).
    pub request_max: usize,
    /// Maximum decoded response bytes (512 KiB).
    pub response_max: usize,
    /// Maximum stream line length (32 KiB).
    pub stream_line_max: usize,
    /// Maximum assembled SSE event length (64 KiB).
    pub event_max: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            stream_idle: Duration::from_secs(30),
            request_max: 256 * 1024,
            response_max: 512 * 1024,
            stream_line_max: 32 * 1024,
            event_max: 64 * 1024,
        }
    }
}

/// Classified client error. Transport, TLS, HTTP status and policy failures
/// are kept distinct so callers can decide whether a retry is permitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// DNS resolution failed or returned no usable address.
    Dns(String),
    /// TCP connection failed.
    Connect(String),
    /// TLS configuration, handshake or certificate verification failed.
    Tls(String),
    /// A connect, idle or overall operation timeout expired.
    Timeout,
    /// 401/403 authentication or authorization failure.
    Auth(String),
    /// 429/5xx transient failure (Retry-After is preserved in the text).
    Transient(String),
    /// Malformed URL, request, HTTP framing, JSON or SSE event.
    Protocol(String),
    /// Request or response exceeded a configured size limit.
    TooLarge(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Dns(s) => write!(f, "DNS resolution failed: {s}"),
            HttpError::Connect(s) => write!(f, "TCP connect failed: {s}"),
            HttpError::Tls(s) => write!(f, "TLS failed: {s}"),
            HttpError::Timeout => f.write_str("network operation timed out"),
            HttpError::Auth(s) => write!(f, "authentication failed: {s}"),
            HttpError::Transient(s) => write!(f, "transient network error: {s}"),
            HttpError::Protocol(s) => write!(f, "HTTP protocol error: {s}"),
            HttpError::TooLarge(s) => write!(f, "network payload too large: {s}"),
        }
    }
}

impl std::error::Error for HttpError {}
