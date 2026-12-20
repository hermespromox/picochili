//! Unicode-safe plain-text chunking below Telegram limits.
//!
//! Telegram counts message length in UTF-16 code units and rejects messages
//! over 4096 units. Chunks are split only on Rust `char` boundaries so no
//! surrogate pair is ever broken.

pub const TELEGRAM_MAX_UTF16: usize = 4096;

pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Split `text` into chunks of at most `max_units` UTF-16 code units.
///
/// `max_units` is clamped to `1..=4096`. An empty input yields no chunks.
pub fn chunk_text(text: &str, max_units: usize) -> Vec<String> {
    let limit = max_units.clamp(1, TELEGRAM_MAX_UTF16);
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let w = ch.len_utf16();
        if units + w > limit && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(ch);
        units += w;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}
