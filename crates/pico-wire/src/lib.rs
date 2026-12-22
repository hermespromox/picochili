//! Bounded TLS/HTTP/1.1 and SSE codecs, provider adapters.
#![forbid(unsafe_code)]

pub mod anthropic;
pub mod attach;
pub mod bedrock;
mod body;
pub mod channel;
pub mod client;
pub mod discord;
pub mod email;
pub mod embeddings;
mod error;
pub mod gemini;
pub mod google_chat;
pub mod http;
pub mod irc;
pub mod line;
pub mod matrix;
pub mod mattermost;
pub mod ntfy;
pub mod oauth;
pub mod openai;
pub mod presets;
pub mod proxmox;
mod request;
pub mod sigv4;
pub mod slack;
pub mod sms;
pub mod sse;
pub mod stream;
pub mod teams;
pub mod telegram;
pub mod tls;
pub mod voice;
pub mod webhook;
pub mod whatsapp_cloud;

pub use client::{HttpClient, HttpResponse};
pub use error::{HttpError, HttpLimits};
pub use stream::HttpStream;

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-wire";
