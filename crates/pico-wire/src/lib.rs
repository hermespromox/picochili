//! Bounded TLS/HTTP/1.1 and SSE codecs, provider adapters.
#![forbid(unsafe_code)]

pub mod anthropic;
mod body;
pub mod channel;
pub mod client;
pub mod discord;
pub mod email;
mod error;
pub mod gemini;
pub mod http;
pub mod irc;
pub mod matrix;
pub mod mattermost;
pub mod openai;
pub mod presets;
pub mod proxmox;
mod request;
pub mod slack;
pub mod sse;
pub mod stream;
pub mod telegram;
pub mod tls;

pub use client::{HttpClient, HttpResponse};
pub use error::{HttpError, HttpLimits};
pub use stream::HttpStream;

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-wire";
