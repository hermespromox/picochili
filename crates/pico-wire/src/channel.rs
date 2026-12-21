//! Shared chat-channel message shape and small URL helpers.

/// Provider-neutral incoming chat message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelMessage {
    pub id: String,
    pub sender_id: String,
    pub chat_id: String,
    pub text: String,
    pub edited: bool,
}

/// Percent-encode one path segment or query value (RFC 3986 unreserved set).
pub(crate) fn encode_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_component_escapes_reserved_characters() {
        assert_eq!(encode_component("C123"), "C123");
        assert_eq!(
            encode_component("!room:example.org"),
            "%21room%3Aexample.org"
        );
        assert_eq!(encode_component("a b+c"), "a%20b%2Bc");
    }
}
