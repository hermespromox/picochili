//! Redaction helpers for error and debug output.
//!
//! Secret values must never be printed. This module redacts explicitly
//! registered secret strings, common `key=value` secret assignments, Bearer
//! tokens, authorization headers and URL userinfo. All CLI error paths pass
//! through [`Redactor::redact`].

pub const REDACTED: &str = "[REDACTED]";

#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a concrete secret value to scrub wherever it appears.
    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        let secret = secret.into();
        if !secret.is_empty() {
            self.secrets.push(secret);
        }
        self
    }

    pub fn add_secret(&mut self, secret: impl Into<String>) {
        let secret = secret.into();
        if !secret.is_empty() {
            self.secrets.push(secret);
        }
    }

    pub fn redact(&self, input: &str) -> String {
        let mut output = input.to_string();
        let mut secrets = self.secrets.clone();
        // Longest first so a secret that contains another is fully removed.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        for secret in &secrets {
            if !secret.is_empty() {
                output = output.replace(secret, REDACTED);
            }
        }
        redact_patterns(&output)
    }
}

const SENSITIVE_KEYS: &[&str] = &[
    "proxy-authorization",
    "authorization",
    "api_key",
    "apikey",
    "access_token",
    "refresh_token",
    "token",
    "password",
    "passwd",
    "secret",
    "key",
];

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn redact_patterns(input: &str) -> String {
    let had_trailing_newline = input.ends_with('\n');
    let mut lines: Vec<String> = input
        .split('\n')
        .map(|line| {
            let line = redact_url_userinfo(line);
            let line = redact_bearer(&line);
            redact_assignments(&line)
        })
        .collect();
    if had_trailing_newline {
        lines.pop();
    }
    let mut out = lines.join("\n");
    if had_trailing_newline {
        out.push('\n');
    }
    out
}

fn redact_assignments(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0usize;
    loop {
        // Choose the earliest valid sensitive assignment anywhere in the rest
        // of the line, regardless of the order of the key list.
        let mut best: Option<(usize, usize, usize)> = None; // (key_start, key_end, delimiter)
        for key in SENSITIVE_KEYS {
            let mut from = cursor;
            while let Some(rel) = lower[from..].find(key) {
                let start = from + rel;
                let end = start + key.len();
                from = end;
                // Word boundaries: avoid matching `token_file` as `token`.
                if start > 0 && is_ident_byte(bytes[start - 1]) {
                    continue;
                }
                if end < bytes.len() && is_ident_byte(bytes[end]) {
                    continue;
                }
                // Require an assignment delimiter after optional spaces.
                let mut delimiter = end;
                while delimiter < bytes.len() && bytes[delimiter] == b' ' {
                    delimiter += 1;
                }
                if delimiter >= bytes.len()
                    || (bytes[delimiter] != b'=' && bytes[delimiter] != b':')
                {
                    continue;
                }
                if best.map_or(true, |(best_start, _, _)| start < best_start) {
                    best = Some((start, end, delimiter));
                }
                break;
            }
        }
        let Some((start, _key_end, delimiter)) = best else {
            out.push_str(&line[cursor..]);
            break;
        };
        let mut value_start = delimiter + 1;
        while value_start < bytes.len() && bytes[value_start] == b' ' {
            value_start += 1;
        }
        if value_start >= bytes.len() {
            out.push_str(&line[cursor..]);
            break;
        }
        // Copy up to and including leading whitespace before the value.
        out.push_str(&line[cursor..value_start]);
        let quote = bytes[value_start];
        let value_end = if quote == b'"' || quote == b'\'' {
            let mut i = value_start + 1;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            if i < bytes.len() {
                i + 1
            } else {
                i
            }
        } else {
            let mut i = value_start;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b','
                && bytes[i] != b';'
                && bytes[i] != b')'
            {
                i += 1;
            }
            i
        };
        if quote == b'"' || quote == b'\'' {
            out.push(quote as char);
            out.push_str(REDACTED);
            if value_end > value_start && bytes.get(value_end - 1) == Some(&quote) {
                out.push(quote as char);
            }
        } else {
            out.push_str(REDACTED);
        }
        cursor = value_end;
        let _ = start;
    }
    out
}

fn redact_bearer(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("bearer ") {
        let start = cursor + rel;
        // Skip a literal "Bearer" followed by whitespace at a word boundary.
        if start > 0 && is_ident_byte(line.as_bytes()[start - 1]) {
            out.push_str(&line[cursor..start + 7]);
            cursor = start + 7;
            continue;
        }
        let token_start = start + "bearer ".len();
        let mut token_end = token_start;
        let bytes = line.as_bytes();
        while token_end < bytes.len()
            && !bytes[token_end].is_ascii_whitespace()
            && bytes[token_end] != b','
            && bytes[token_end] != b';'
            && bytes[token_end] != b'"'
            && bytes[token_end] != b'\''
        {
            token_end += 1;
        }
        out.push_str(&line[cursor..token_start]);
        out.push_str(REDACTED);
        cursor = token_end;
    }
    out.push_str(&line[cursor..]);
    out
}

fn redact_url_userinfo(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0usize;
    while let Some(rel) = line[cursor..].find("://") {
        let scheme_end = cursor + rel + 3;
        let rest = &line[scheme_end..];
        let authority_len = rest
            .find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
            .unwrap_or(rest.len());
        let authority = &rest[..authority_len];
        if let Some(at) = authority.rfind('@') {
            out.push_str(&line[cursor..scheme_end]);
            out.push_str(REDACTED);
            out.push_str(&authority[at..]);
            cursor = scheme_end + authority_len;
        } else {
            out.push_str(&line[cursor..scheme_end + authority_len]);
            cursor = scheme_end + authority_len;
        }
    }
    out.push_str(&line[cursor..]);
    out
}

/// Convenience redaction using the built-in patterns only.
pub fn redact_secrets(text: &str) -> String {
    Redactor::new().redact(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_registered_secret_values() {
        let redactor = Redactor::new().with_secret("sk-super-secret-123");
        let message = "upstream rejected sk-super-secret-123 and also sk-super-secret-123";
        let redacted = redactor.redact(message);
        assert!(!redacted.contains("sk-super-secret-123"));
        assert_eq!(redacted, "upstream rejected [REDACTED] and also [REDACTED]");
    }

    #[test]
    fn redacts_authorization_bearer_and_assignments() {
        let redacted = redact_secrets("Authorization: Bearer eyJhbGciOi.payload.sig\n");
        assert!(!redacted.contains("eyJhbGciOi"));
        assert!(redacted.contains(REDACTED));

        let redacted = redact_secrets("token=abc123 next=ok api_key=\"verysecret\"");
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("verysecret"));
        assert!(redacted.contains("next=ok"));

        // Standalone bearer token.
        let redacted = redact_secrets("calling with Bearer tok_value_456 done");
        assert!(!redacted.contains("tok_value_456"));

        // File paths like token_file are not treated as secret assignments.
        let redacted = redact_secrets("token_file=/etc/picohermes/secrets/telegram");
        assert_eq!(redacted, "token_file=/etc/picohermes/secrets/telegram");
    }

    #[test]
    fn redacts_url_userinfo_and_preserves_newlines() {
        let redacted = redact_secrets("GET https://user:pass@example.org/v1\nnext line\n");
        assert!(!redacted.contains("user:pass"));
        assert!(redacted.ends_with("next line\n"));
    }
}
