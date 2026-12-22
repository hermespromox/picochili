//! Bounded HTTPS/1.1 client built on rustls 0.23.
//!
//! The crypto provider is always supplied explicitly through
//! `ClientConfig::builder_with_provider` (and `ServerConfig` in tests); no
//! implicit provider fallback is compiled in because rustls is built with the
//! `custom-provider` feature. Peer certificate and hostname verification are
//! always enabled; there is deliberately no API to install a custom or
//! permissive verifier.
//!
//! Trust anchors come from `webpki-roots`, optionally extended with PEM roots
//! loaded from a caller-supplied root bundle. Certificate validity is checked
//! against the system clock by rustls' default `TimeProvider`.

use std::fmt;
use std::io::{Cursor, Read};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::http::{HttpError, HttpReader, ResponseHead};

/// Default TCP connect + TLS handshake timeout (5 s).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default per-request I/O timeout (30 s, matching the stream idle limit).
pub const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum accepted HTTPS URL length.
pub const MAX_URL_BYTES: usize = 8 * 1024;
/// Maximum custom root PEM bundle size (256 KiB).
pub const MAX_ROOT_PEM_BYTES: usize = 256 * 1024;

/// Return the explicitly selected rustls CryptoProvider.
///
/// Exactly one provider feature must be enabled. Default is `ring`
/// (the audited, maintained rustls provider);
/// `--no-default-features --features rustcrypto` selects the experimental
/// pure-Rust `rustls-rustcrypto` provider (pre-release, unaudited).
#[cfg(feature = "rustcrypto")]
pub fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls_rustcrypto::provider()
}

/// Return the explicitly selected rustls CryptoProvider (`ring` provider).
#[cfg(all(not(feature = "rustcrypto"), feature = "ring"))]
#[allow(deprecated)] // ring 0.17 has no post-quantum key exchange yet.
pub fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(all(feature = "rustcrypto", feature = "ring"))]
compile_error!("enable exactly one of pico-wire's `ring` and `rustcrypto` features");

#[cfg(not(any(feature = "rustcrypto", feature = "ring")))]
compile_error!(
    "pico-wire requires a TLS provider feature: `ring` (default) or experimental `rustcrypto`"
);

/// Human-readable name of the compiled-in provider.
pub fn provider_name() -> &'static str {
    #[cfg(feature = "rustcrypto")]
    {
        "rustls-rustcrypto"
    }
    #[cfg(all(not(feature = "rustcrypto"), feature = "ring"))]
    {
        "ring"
    }
}

/// TLS/HTTPS client error.
#[derive(Debug)]
pub enum TlsError {
    /// URL is not a supported absolute `https://` URL.
    Url(&'static str),
    /// Root store or PEM bundle could not be loaded.
    Roots(String),
    /// Client configuration failed.
    Config(String),
    /// Connect, handshake, I/O or total deadline expired.
    Timeout,
    /// Network I/O error.
    Io(std::io::Error),
    /// TLS handshake or certificate rejection. The string preserves the
    /// underlying rustls error text (for example `UnknownIssuer` or
    /// `NotValidForName`).
    Handshake(String),
    /// Bounded HTTP decoding error.
    Http(HttpError),
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TlsError::Url(s) => write!(f, "invalid HTTPS URL: {s}"),
            TlsError::Roots(s) => write!(f, "invalid TLS root store: {s}"),
            TlsError::Config(s) => write!(f, "invalid TLS configuration: {s}"),
            TlsError::Timeout => f.write_str("TLS operation timed out"),
            TlsError::Io(e) => write!(f, "network I/O error: {e}"),
            TlsError::Handshake(s) => write!(f, "TLS handshake failed: {s}"),
            TlsError::Http(e) => write!(f, "HTTP error: {e}"),
        }
    }
}

impl std::error::Error for TlsError {}

impl From<std::io::Error> for TlsError {
    fn from(value: std::io::Error) -> Self {
        TlsError::Io(value)
    }
}

impl From<HttpError> for TlsError {
    fn from(value: HttpError) -> Self {
        TlsError::Http(value)
    }
}

/// A bounded HTTPS response (head plus at most 512 KiB decoded body).
#[derive(Debug)]
pub struct HttpResponse {
    pub head: ResponseHead,
    pub body: Vec<u8>,
}

/// HTTPS client with webpki-roots plus optional custom PEM roots.
#[derive(Debug, Clone)]
pub struct TlsClient {
    config: Arc<ClientConfig>,
    root_count: usize,
}

impl TlsClient {
    /// Build a client.
    ///
    /// `custom_roots_pem` is an optional PEM bundle of additional trust
    /// anchors (for a private CA or a pinned self-signed test cert). The
    /// compiled-in `webpki-roots` trust store is always loaded as well.
    pub fn new(custom_roots_pem: Option<&[u8]>) -> Result<Self, TlsError> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(pem) = custom_roots_pem {
            if pem.len() > MAX_ROOT_PEM_BYTES {
                return Err(TlsError::Roots(format!(
                    "custom root bundle exceeds {MAX_ROOT_PEM_BYTES} bytes"
                )));
            }
            let mut cursor = Cursor::new(pem);
            let mut added = 0usize;
            for cert in rustls_pemfile::certs(&mut cursor) {
                let cert = cert.map_err(|e| TlsError::Roots(format!("malformed PEM: {e}")))?;
                roots
                    .add(cert)
                    .map_err(|e| TlsError::Roots(format!("invalid root certificate: {e}")))?;
                added += 1;
            }
            if added == 0 {
                return Err(TlsError::Roots(
                    "custom root PEM contained no certificates".to_owned(),
                ));
            }
        }
        if roots.is_empty() {
            return Err(TlsError::Roots("no trust anchors configured".to_owned()));
        }
        let root_count = roots.len();
        let provider = crypto_provider();
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| TlsError::Config(format!("protocol versions: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            config: Arc::new(config),
            root_count,
        })
    }

    /// Build a client whose custom roots are read from a bounded PEM file.
    pub fn from_root_pem_file(path: &std::path::Path) -> Result<Self, TlsError> {
        let file = std::fs::File::open(path)?;
        let mut buf = Vec::new();
        file.take((MAX_ROOT_PEM_BYTES + 1) as u64)
            .read_to_end(&mut buf)?;
        if buf.len() > MAX_ROOT_PEM_BYTES {
            return Err(TlsError::Roots(format!(
                "custom root bundle exceeds {MAX_ROOT_PEM_BYTES} bytes"
            )));
        }
        Self::new(Some(&buf))
    }

    /// Number of trust anchors loaded (webpki roots + custom roots).
    pub fn root_count(&self) -> usize {
        self.root_count
    }

    /// Shared rustls client configuration (used by [`crate::client::HttpClient`]).
    pub(crate) fn tls_config(&self) -> Arc<ClientConfig> {
        self.config.clone()
    }

    /// Perform one bounded HTTPS GET.
    ///
    /// `total_timeout` bounds the whole operation. Connect + TLS handshake
    /// have an additional 5 s cap and request/response I/O a 30 s cap.
    pub async fn get(&self, url: &str, total_timeout: Duration) -> Result<HttpResponse, TlsError> {
        let parsed = parse_https_url(url)?;
        let operation = self.get_parsed(parsed);
        tokio::time::timeout(total_timeout, operation)
            .await
            .map_err(|_| TlsError::Timeout)?
    }

    async fn get_parsed(&self, parsed: ParsedUrl) -> Result<HttpResponse, TlsError> {
        let connector = TlsConnector::from(self.config.clone());
        let handshake = async {
            let tcp = connect_tcp(&parsed.host, parsed.port).await?;
            tcp.set_nodelay(true)?;
            let server_name = ServerName::try_from(parsed.host.clone())
                .map_err(|_| TlsError::Config("invalid server name".to_owned()))?;
            connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| TlsError::Handshake(e.to_string()))
        };
        let mut tls = tokio::time::timeout(CONNECT_TIMEOUT, handshake)
            .await
            .map_err(|_| TlsError::Timeout)??;

        let io = async {
            let request = format!(
                "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: pico-wire/0.1\r\nAccept: application/json, text/event-stream\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
                parsed.path, parsed.host_header
            );
            tls.write_all(request.as_bytes()).await?;
            tls.flush().await?;
            let mut reader = HttpReader::new(tls);
            let head = reader.read_head().await?;
            let body = reader.read_body(&head).await?;
            Ok::<HttpResponse, TlsError>(HttpResponse { head, body })
        };
        tokio::time::timeout(IO_TIMEOUT, io)
            .await
            .map_err(|_| TlsError::Timeout)?
    }
}

/// Connect a raw TCP stream with a bounded connect timeout.
///
/// This is a minimal helper for line-oriented protocols (IRC, IMAP, SMTP)
/// that use the same verified TLS configuration as the HTTPS client.
pub async fn connect_raw_tcp(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream, TlsError> {
    tokio::time::timeout(timeout, async {
        let tcp = connect_tcp(host, port).await?;
        tcp.set_nodelay(true)?;
        Ok(tcp)
    })
    .await
    .map_err(|_| TlsError::Timeout)?
}

/// Perform a verified TLS handshake over an established TCP stream.
pub async fn handshake_raw_tls(
    host: &str,
    tcp: TcpStream,
    config: Arc<ClientConfig>,
    timeout: Duration,
) -> Result<TlsStream<TcpStream>, TlsError> {
    let connector = TlsConnector::from(config);
    let handshake = async {
        let server_name = ServerName::try_from(host.to_owned())
            .map_err(|_| TlsError::Config("invalid server name".to_owned()))?;
        connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| TlsError::Handshake(e.to_string()))
    };
    tokio::time::timeout(timeout, handshake)
        .await
        .map_err(|_| TlsError::Timeout)?
}

/// Connect TCP and perform a verified TLS handshake.
pub async fn connect_raw_tls(
    host: &str,
    port: u16,
    config: Arc<ClientConfig>,
    timeout: Duration,
) -> Result<TlsStream<TcpStream>, TlsError> {
    let tcp = connect_raw_tcp(host, port, timeout).await?;
    handshake_raw_tls(host, tcp, config, timeout).await
}

async fn connect_tcp(host: &str, port: u16) -> Result<TcpStream, TlsError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        TcpStream::connect(SocketAddr::new(ip, port))
            .await
            .map_err(TlsError::Io)
    } else {
        TcpStream::connect((host, port)).await.map_err(TlsError::Io)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedUrl {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) host_header: String,
    pub(crate) path: String,
}

pub(crate) fn parse_https_url(url: &str) -> Result<ParsedUrl, TlsError> {
    if url.len() > MAX_URL_BYTES {
        return Err(TlsError::Url("URL exceeds 8 KiB"));
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f || !b.is_ascii()) {
        return Err(TlsError::Url(
            "URL must be visible ASCII without controls or spaces",
        ));
    }
    let rest = url
        .strip_prefix("https://")
        .ok_or(TlsError::Url("scheme must be https://"))?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    if authority.is_empty() {
        return Err(TlsError::Url("missing host"));
    }
    if authority.contains('@') {
        return Err(TlsError::Url("userinfo is not allowed"));
    }
    let (host, port, bracketed) = parse_authority(authority)?;
    if tail.contains('#') {
        return Err(TlsError::Url("fragments are not allowed"));
    }
    let path = if tail.is_empty() {
        "/".to_owned()
    } else if tail.starts_with('?') {
        format!("/{tail}")
    } else {
        if !tail.starts_with('/') {
            return Err(TlsError::Url("invalid request target"));
        }
        tail.to_owned()
    };
    let host_display = if bracketed {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let host_header = if port == 443 {
        host_display
    } else {
        format!("{host_display}:{port}")
    };
    Ok(ParsedUrl {
        host,
        port,
        host_header,
        path,
    })
}

fn parse_authority(authority: &str) -> Result<(String, u16, bool), TlsError> {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let close = after_bracket
            .find(']')
            .ok_or(TlsError::Url("unterminated IPv6 literal"))?;
        let host = &after_bracket[..close];
        if host.is_empty() || host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(TlsError::Url("invalid IPv6 literal"));
        }
        let remainder = &after_bracket[close + 1..];
        let port = if remainder.is_empty() {
            443
        } else if let Some(port) = remainder.strip_prefix(':') {
            parse_port(port)?
        } else {
            return Err(TlsError::Url("invalid authority after IPv6 literal"));
        };
        Ok((host.to_owned(), port, true))
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err(TlsError::Url("invalid brackets in host"));
        }
        let (host, port) = if let Some((host, port)) = authority.rsplit_once(':') {
            if host.contains(':') {
                return Err(TlsError::Url("IPv6 literal must be bracketed"));
            }
            (host, parse_port(port)?)
        } else {
            (authority, 443)
        };
        if host.is_empty() {
            return Err(TlsError::Url("missing host"));
        }
        let host_ok = host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        if !host_ok {
            return Err(TlsError::Url("invalid character in host"));
        }
        Ok((host.to_owned(), port, false))
    }
}

fn parse_port(text: &str) -> Result<u16, TlsError> {
    if text.is_empty() || text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TlsError::Url("invalid port"));
    }
    let port: u16 = text.parse().map_err(|_| TlsError::Url("invalid port"))?;
    if port == 0 {
        return Err(TlsError::Url("port 0 is not connectable"));
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::ServerConfig;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_rustls::TlsAcceptor;

    const BODY: &[u8] = br#"{"ok":true,"source":"local-mock-tls"}"#;

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    struct TestCert {
        pem: String,
        cert_der: CertificateDer<'static>,
        key_der: PrivateKeyDer<'static>,
    }

    fn generate_cert(names: &[&str]) -> TestCert {
        let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(
            names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
        .expect("generate self-signed cert");
        TestCert {
            pem: cert.pem(),
            cert_der: cert.der().clone(),
            key_der: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der())),
        }
    }

    fn server_config(cert: &TestCert) -> Arc<ServerConfig> {
        let config = ServerConfig::builder_with_provider(Arc::new(crypto_provider()))
            .with_safe_default_protocol_versions()
            .expect("server protocol versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert_der.clone()], cert.key_der.clone_key())
            .expect("server certificate");
        Arc::new(config)
    }

    fn response_content_length(status: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    async fn run_mock_server(
        listener: TcpListener,
        acceptor: TlsAcceptor,
        connections: usize,
        response: Vec<u8>,
        hits: Arc<AtomicUsize>,
    ) {
        let mut served = 0usize;
        while served < connections {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            // Handshake failures are expected in rejection tests; they do not
            // count as a served connection.
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                continue;
            };
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                match tls.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        request.extend_from_slice(&buf[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") || request.len() > 16 * 1024
                        {
                            break;
                        }
                    }
                }
            }
            let text = String::from_utf8_lossy(&request);
            let ok = text.starts_with("GET ") && text.contains("\r\nAccept-Encoding: identity\r\n");
            let reply = if ok {
                response.as_slice()
            } else {
                &b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n"[..]
            };
            hits.fetch_add(1, Ordering::SeqCst);
            let _ = tls.write_all(reply).await;
            let _ = tls.shutdown().await;
            served += 1;
        }
    }

    async fn start_server(
        cert: &TestCert,
        connections: usize,
        response: Vec<u8>,
    ) -> (u16, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        let acceptor = TlsAcceptor::from(server_config(cert));
        let hits = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(run_mock_server(
            listener,
            acceptor,
            connections,
            response,
            hits.clone(),
        ));
        (port, hits, task)
    }

    #[test]
    fn provider_is_compiled_in() {
        assert!(matches!(provider_name(), "ring" | "rustls-rustcrypto"));
        let _ = crypto_provider();
    }

    #[test]
    fn tls_success_handshake_and_bounded_get() {
        block_on(async {
            let cert = generate_cert(&["localhost"]);
            let (port, hits, task) =
                start_server(&cert, 1, response_content_length("200 OK", BODY)).await;
            let client = TlsClient::new(Some(cert.pem.as_bytes())).expect("client");
            assert!(client.root_count() > 0);
            let url = format!("https://localhost:{port}/v1/test?x=1");
            let response = client
                .get(&url, Duration::from_secs(5))
                .await
                .expect("local TLS GET should succeed");
            assert_eq!(response.head.status, 200);
            assert_eq!(response.head.reason, "OK");
            assert_eq!(
                response.head.header("content-type"),
                Some("application/json")
            );
            assert_eq!(response.body, BODY);
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            task.await.unwrap();
        });
    }

    #[test]
    fn tls_success_with_chunked_response() {
        block_on(async {
            let cert = generate_cert(&["localhost"]);
            let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".to_vec();
            let (port, _, task) = start_server(&cert, 1, raw).await;
            let client = TlsClient::new(Some(cert.pem.as_bytes())).expect("client");
            let url = format!("https://localhost:{port}/chunked");
            let response = client.get(&url, Duration::from_secs(5)).await.unwrap();
            assert!(response.head.is_chunked());
            assert_eq!(response.body, b"hello world");
            task.await.unwrap();
        });
    }

    #[test]
    fn rejects_untrusted_self_signed_certificate() {
        block_on(async {
            let cert = generate_cert(&["localhost"]);
            let (port, _, _task) =
                start_server(&cert, 1, response_content_length("200 OK", BODY)).await;
            // No custom root: self-signed mock cert is not in webpki-roots.
            let client = TlsClient::new(None).expect("client");
            let url = format!("https://localhost:{port}/v1/test");
            let err = client
                .get(&url, Duration::from_secs(5))
                .await
                .expect_err("self-signed cert must be rejected");
            match err {
                TlsError::Handshake(detail) => {
                    assert!(
                        detail.contains("UnknownIssuer")
                            || detail.contains("invalid peer certificate"),
                        "unexpected handshake detail: {detail}"
                    );
                }
                other => panic!("expected handshake rejection, got {other:?}"),
            }
        });
    }

    #[test]
    fn rejects_hostname_mismatch_even_with_trusted_root() {
        block_on(async {
            let cert = generate_cert(&["localhost"]);
            let (port, _, _task) =
                start_server(&cert, 1, response_content_length("200 OK", BODY)).await;
            let client = TlsClient::new(Some(cert.pem.as_bytes())).expect("client");
            // The certificate is trusted but only valid for "localhost"; the
            // URL (and thus ServerName) is the IP literal 127.0.0.1.
            let url = format!("https://127.0.0.1:{port}/v1/test");
            let err = client
                .get(&url, Duration::from_secs(5))
                .await
                .expect_err("hostname mismatch must be rejected");
            match err {
                TlsError::Handshake(detail) => {
                    assert!(
                        detail.contains("NotValidForName")
                            || detail.contains("invalid peer certificate"),
                        "unexpected handshake detail: {detail}"
                    );
                }
                other => panic!("expected hostname rejection, got {other:?}"),
            }
        });
    }

    #[test]
    fn rejects_invalid_or_empty_custom_roots() {
        assert!(matches!(
            TlsClient::new(Some(b"not a pem bundle")),
            Err(TlsError::Roots(_))
        ));
        assert!(matches!(
            TlsClient::new(Some(
                b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"
            )),
            Err(TlsError::Roots(_))
        ));
    }

    #[test]
    fn rejects_oversized_https_response() {
        block_on(async {
            let cert = generate_cert(&["localhost"]);
            let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 600000\r\n\r\n".to_vec();
            let (port, _, _task) = start_server(&cert, 1, raw).await;
            let client = TlsClient::new(Some(cert.pem.as_bytes())).expect("client");
            let url = format!("https://localhost:{port}/big");
            let err = client
                .get(&url, Duration::from_secs(5))
                .await
                .expect_err("oversized Content-Length must be rejected");
            assert!(
                matches!(err, TlsError::Http(HttpError::ResponseTooLarge)),
                "unexpected error: {err:?}"
            );
        });
    }

    #[test]
    fn rejects_bad_urls_without_network() {
        for url in [
            "http://example.invalid/",
            "https://",
            "https://user@example.invalid/",
            "https://example.invalid:0/",
            "https://example.invalid:99999/",
            "https://example.invalid/a b",
            "https://[::1/",
        ] {
            let result = block_on(async {
                let client = TlsClient::new(None).unwrap();
                client.get(url, Duration::from_millis(10)).await
            });
            assert!(
                matches!(result, Err(TlsError::Url(_))),
                "expected URL error for {url}: {result:?}"
            );
        }
    }

    #[test]
    fn hundred_sequential_local_tls_round_trips() {
        block_on(async {
            let cert = generate_cert(&["localhost"]);
            let (port, hits, task) =
                start_server(&cert, 100, response_content_length("200 OK", BODY)).await;
            let client = TlsClient::new(Some(cert.pem.as_bytes())).expect("client");
            let url = format!("https://localhost:{port}/v1/roundtrip");
            let start = std::time::Instant::now();
            for i in 0..100 {
                let response = client
                    .get(&url, Duration::from_secs(5))
                    .await
                    .unwrap_or_else(|e| panic!("round trip {i} failed: {e}"));
                assert_eq!(response.head.status, 200);
                assert_eq!(response.body, BODY);
            }
            let elapsed = start.elapsed();
            assert_eq!(hits.load(Ordering::SeqCst), 100);
            task.await.unwrap();
            let rss = peak_rss_kib();
            println!(
                "pico-wire mock TLS: 100 sequential round trips in {:.2} ms ({:.3} ms/trip), provider={}, peak_rss_kib={:?}",
                elapsed.as_secs_f64() * 1000.0,
                elapsed.as_secs_f64() * 1000.0 / 100.0,
                provider_name(),
                rss
            );
        });
    }

    fn peak_rss_kib() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(value) = line.strip_prefix("VmHWM:") {
                return value.split_whitespace().next()?.parse().ok();
            }
        }
        None
    }
}
