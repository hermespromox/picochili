//! Bounded TLS/HTTP/1.1 and SSE codecs, provider adapters.
#![forbid(unsafe_code)]

mod body;
pub mod client;
mod error;
pub mod http;
pub mod openai;
pub mod proxmox;
mod request;
pub mod sse;
pub mod stream;
pub mod telegram;
pub mod tls;

pub use client::{HttpClient, HttpResponse};
pub use error::{HttpError, HttpLimits};
pub use stream::HttpStream;

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-wire";
