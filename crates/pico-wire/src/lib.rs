//! Bounded TLS/HTTP/1.1 and SSE codecs, provider adapters.
#![forbid(unsafe_code)]

pub mod http;
pub mod sse;
pub mod tls;

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-wire";
