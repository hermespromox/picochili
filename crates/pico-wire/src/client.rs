//! Async bounded HTTPS/1.1 client built on the existing rustls configuration.
//!
//! Only HTTPS URLs are accepted, verification is always enabled, there are no
//! redirects, no connection pool, no automatic decompression and every size is
//! capped by [`HttpLimits`]. Buffered bodies and streams share the strict HTTP
//! response framing in `http.rs`.

use std::sync::Arc;

use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{lookup_host, TcpStream};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::error::{HttpError, HttpLimits};
use crate::http::{self, HttpReader, ResponseHead};
use crate::request::build_request;
use crate::stream::HttpStream;
use crate::tls::{parse_https_url, ParsedUrl, TlsClient};

/// Buffered HTTP response (body capped at `limits.response_max`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Send + Sync bounded HTTPS/1.1 client.
#[derive(Debug, Clone)]
pub struct HttpClient {
    limits: HttpLimits,
    config: Arc<ClientConfig>,
}

impl HttpClient {
    /// Build a client with `webpki-roots` plus optional extra PEM trust roots.
    pub fn new(limits: HttpLimits, extra_roots_pem: Option<Vec<u8>>) -> Result<Self, HttpError> {
        let tls = TlsClient::new(extra_roots_pem.as_deref())
            .map_err(|e| HttpError::Tls(e.to_string()))?;
        Ok(Self {
            limits,
            config: tls.tls_config(),
        })
    }

    /// Configured limits.
    pub fn limits(&self) -> HttpLimits {
        self.limits
    }

    /// Buffered request; the response body is capped at `limits.response_max`.
    pub async fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<Vec<u8>>,
    ) -> Result<HttpResponse, HttpError> {
        let (mut tls, parsed) = self.connect(url).await?;
        let request = build_request(&self.limits, method, &parsed, headers, body.as_deref())?;
        self.write_request(&mut tls, &request).await?;
        let mut reader = HttpReader::with_max_body(tls, self.limits.response_max);
        let head = self.read_head(&mut reader).await?;
        self.check_response_length(&head)?;
        let body = tokio::time::timeout(self.limits.stream_idle, reader.read_body(&head))
            .await
            .map_err(|_| HttpError::Timeout)?
            .map_err(map_codec_error)?;
        if body.len() > self.limits.response_max {
            return Err(HttpError::TooLarge(format!(
                "response body exceeds {} bytes",
                self.limits.response_max
            )));
        }
        Ok(HttpResponse {
            status: head.status,
            headers: collect_headers(&head),
            body,
        })
    }

    /// Streaming request; response body bytes are pulled via
    /// [`HttpStream::next_chunk`]. Non-2xx statuses are returned as a stream so
    /// callers can read bounded error details.
    pub async fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<Vec<u8>>,
    ) -> Result<HttpStream, HttpError> {
        let (mut tls, parsed) = self.connect(url).await?;
        let request = build_request(&self.limits, method, &parsed, headers, body.as_deref())?;
        self.write_request(&mut tls, &request).await?;
        let mut reader = HttpReader::with_max_body(tls, self.limits.response_max);
        let head = self.read_head(&mut reader).await?;
        self.check_response_length(&head)?;
        let status = head.status;
        let headers = collect_headers(&head);
        let (inner, leftover) = reader.into_parts();
        Ok(HttpStream::new(
            status,
            headers,
            Box::new(inner),
            leftover,
            &head,
            self.limits,
        ))
    }

    fn check_response_length(&self, head: &ResponseHead) -> Result<(), HttpError> {
        if head
            .content_length()
            .is_some_and(|len| len > self.limits.response_max)
        {
            return Err(HttpError::TooLarge(format!(
                "response Content-Length exceeds {} bytes",
                self.limits.response_max
            )));
        }
        Ok(())
    }

    async fn connect(&self, url: &str) -> Result<(TlsStream<TcpStream>, ParsedUrl), HttpError> {
        let parsed = parse_https_url(url).map_err(|e| HttpError::Protocol(e.to_string()))?;
        let connect = async {
            let mut resolved = lookup_host((parsed.host.as_str(), parsed.port))
                .await
                .map_err(|e| HttpError::Dns(e.to_string()))?;
            let mut tcp = None;
            let mut last_error = String::from("no addresses returned");
            for _ in 0..4 {
                let Some(addr) = resolved.next() else { break };
                match TcpStream::connect(addr).await {
                    Ok(stream) => {
                        tcp = Some(stream);
                        break;
                    }
                    Err(e) => last_error = e.to_string(),
                }
            }
            let tcp = tcp.ok_or(HttpError::Connect(last_error))?;
            tcp.set_nodelay(true)
                .map_err(|e| HttpError::Connect(e.to_string()))?;
            let server_name = ServerName::try_from(parsed.host.clone())
                .map_err(|_| HttpError::Tls("invalid server name".to_owned()))?;
            let connector = TlsConnector::from(self.config.clone());
            let tls = connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| HttpError::Tls(e.to_string()))?;
            Ok::<_, HttpError>((tls, parsed.clone()))
        };
        tokio::time::timeout(self.limits.connect_timeout, connect)
            .await
            .map_err(|_| HttpError::Timeout)?
    }

    async fn write_request<W>(&self, writer: &mut W, request: &[u8]) -> Result<(), HttpError>
    where
        W: AsyncWrite + Unpin,
    {
        tokio::time::timeout(self.limits.stream_idle, async {
            writer.write_all(request).await?;
            writer.flush().await
        })
        .await
        .map_err(|_| HttpError::Timeout)?
        .map_err(|e| HttpError::Transient(format!("request write failed: {e}")))
    }

    async fn read_head<R>(&self, reader: &mut HttpReader<R>) -> Result<ResponseHead, HttpError>
    where
        R: AsyncRead + Unpin,
    {
        tokio::time::timeout(self.limits.stream_idle, reader.read_head())
            .await
            .map_err(|_| HttpError::Timeout)?
            .map_err(map_codec_error)
    }
}

fn collect_headers(head: &ResponseHead) -> Vec<(String, String)> {
    head.headers()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

fn map_codec_error(error: http::HttpError) -> HttpError {
    match error {
        http::HttpError::ResponseTooLarge
        | http::HttpError::HeadTooLarge
        | http::HttpError::TooManyHeaders
        | http::HttpError::LineTooLong => HttpError::TooLarge(error.to_string()),
        http::HttpError::Io(message) => HttpError::Transient(message),
        other => HttpError::Protocol(other.to_string()),
    }
}

/// Map a non-2xx HTTP status to the contract error class, preserving
/// `Retry-After` and a bounded body snippet in the error text.
pub(crate) fn error_for_status(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Option<HttpError> {
    if (200..300).contains(&status) {
        return None;
    }
    let mut message = format!("HTTP {status}");
    if let Some(retry_after) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.trim())
    {
        message.push_str(&format!(" (Retry-After: {retry_after})"));
    }
    let snippet = &body[..body.len().min(256)];
    let text = String::from_utf8_lossy(snippet);
    let text = text.trim();
    if !text.is_empty() {
        message.push_str(": ");
        message.push_str(text);
    }
    Some(match status {
        401 | 403 => HttpError::Auth(message),
        429 | 500..=599 => HttpError::Transient(message),
        _ => HttpError::Protocol(message),
    })
}

pub(crate) fn parse_json_body(body: &[u8]) -> Result<serde_json::Value, HttpError> {
    serde_json::from_slice(body)
        .map_err(|e| HttpError::Protocol(format!("malformed JSON response: {e}")))
}
