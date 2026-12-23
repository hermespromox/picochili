//! Safe Telegram text formatting helpers.
//!
//! Model output and dynamic approval/question text is treated as untrusted:
//! escaping helpers guarantee markup characters cannot break delivery, and
//! plain-text chunking is UTF-16 safe (Telegram counts UTF-16 code units).

use super::chunk::{chunk_text, utf16_len};

/// Escape text for Telegram `parse_mode = "HTML"`.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape text for Telegram `parse_mode = "MarkdownV2"`.
pub fn escape_markdown_v2(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        if matches!(
            ch,
            '_' | '*'
                | '['
                | ']'
                | '('
                | ')'
                | '~'
                | '`'
                | '>'
                | '#'
                | '+'
                | '-'
                | '='
                | '|'
                | '{'
                | '}'
                | '.'
                | '!'
                | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Render dynamic text as escaped HTML inside a simple bold label. Always
/// valid for Telegram HTML mode regardless of the input characters.
pub fn bold_html(label: &str, body: &str) -> String {
    format!("<b>{}</b>: {}", escape_html(label), escape_html(body))
}

/// Split untrusted model text into plain chunks. No `parse_mode` is used by the
/// outbox, so malformed Markdown/HTML in model output cannot break delivery.
pub fn safe_plain_chunks(text: &str) -> Vec<String> {
    chunk_text(text, super::TELEGRAM_MAX_UTF16)
}

/// Truncate text to at most `max_utf16` UTF-16 units without breaking scalar
/// values. Used for bounded callback acknowledgement text.
pub fn truncate_utf16(text: &str, max_utf16: usize) -> String {
    if utf16_len(text) <= max_utf16 {
        return text.to_string();
    }
    let mut out = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let w = ch.len_utf16();
        if units + w > max_utf16 {
            break;
        }
        out.push(ch);
        units += w;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escaping_neutralizes_markup() {
        assert_eq!(escape_html("<b>&\"'</b>"), "&lt;b&gt;&amp;\"'&lt;/b&gt;");
        assert_eq!(
            bold_html("approval", "<script>&"),
            "<b>approval</b>: &lt;script&gt;&amp;"
        );
    }

    #[test]
    fn markdown_v2_escaping_neutralizes_reserved_chars() {
        let escaped = escape_markdown_v2("**bold** _it_ [x](y) a-b.c!");
        assert!(!escaped.contains("**bold**"));
        assert!(escaped.contains("\\*\\*bold\\*\\*"));
        assert!(escaped.contains("a\\-b\\.c\\!"));
    }

    #[test]
    fn malformed_model_markup_is_chunked_as_plain_text() {
        let text = "<b>*_unclosed `code [link](http://x) ".repeat(200);
        let chunks = safe_plain_chunks(&text);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(utf16_len(chunk) <= super::super::TELEGRAM_MAX_UTF16);
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn unicode_surrogate_pairs_respect_utf16_limit() {
        // '😀' is 2 UTF-16 units; max 5 units fits two emoji (4 units).
        let text = "😀".repeat(10);
        let chunks = chunk_text(&text, 5);
        assert_eq!(chunks.len(), 5);
        for chunk in &chunks {
            assert!(utf16_len(chunk) <= 5);
            assert_eq!(chunk.chars().count(), 2);
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn truncate_utf16_keeps_scalar_boundaries() {
        assert_eq!(truncate_utf16("😀😀", 3), "😀");
        assert_eq!(truncate_utf16("abc", 10), "abc");
    }
}
