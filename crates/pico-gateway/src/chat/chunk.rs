//! UTF-8-safe byte chunking for generic chat providers.
//!
//! Chat providers enforce different message limits; 3900 bytes stays below
//! common limits (e.g. Discord's 2000 chars/bytes headroom, Slack blocks,
//! Mattermost 4000 chars) while splitting only on Rust `char` boundaries.

/// Default reply chunk size in bytes for generic chat channels.
pub const CHAT_MAX_BYTES: usize = 3900;

/// Split `text` into chunks of at most `max_bytes` UTF-8 bytes.
///
/// Only Rust `char` boundaries are used, so no multibyte sequence is ever
/// broken. `max_bytes` is floored at 4 (the largest UTF-8 scalar length) so a
/// single character always fits. Empty input yields no chunks.
pub fn chunk_text_bytes(text: &str, max_bytes: usize) -> Vec<String> {
    let limit = max_bytes.max(4);
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if !current.is_empty() && current.len() + ch.len_utf8() > limit {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Split using the default [`CHAT_MAX_BYTES`] limit.
pub fn chunk_text(text: &str) -> Vec<String> {
    chunk_text_bytes(text, CHAT_MAX_BYTES)
}
