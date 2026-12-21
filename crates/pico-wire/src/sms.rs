//! Twilio SMS webhook parser and Messages REST client.

use crate::channel::{encode_component, ChannelMessage};
use crate::client::{error_for_status, HttpClient};
use crate::error::HttpError;

const DEFAULT_BASE_URL: &str = "https://api.twilio.com/2010-04-01/Accounts";

/// Parse a Twilio webhook form body (`From`, `To`, `Body`, `MessageSid`).
///
/// `whatsapp:` prefixes on `From`/`To` are stripped so WhatsApp-over-Twilio
/// messages share the SMS shape. Malformed/empty bodies yield no messages.
pub fn parse_twilio(body: &[u8]) -> Vec<ChannelMessage> {
    let Ok(raw) = std::str::from_utf8(body) else {
        return Vec::new();
    };
    let mut fields: Vec<(String, String)> = Vec::new();
    for pair in raw.trim().split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        fields.push((form_decode(key), form_decode(value)));
    }
    let get = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let (Some(sid), Some(from), Some(to), Some(text)) =
        (get("MessageSid"), get("From"), get("To"), get("Body"))
    else {
        return Vec::new();
    };
    let sid = sid.trim();
    let from = from.trim();
    let to = to.trim();
    if sid.is_empty() || from.is_empty() || to.is_empty() {
        return Vec::new();
    }
    let from = strip_whatsapp_prefix(from);
    vec![ChannelMessage {
        id: sid.to_owned(),
        sender_id: from.to_owned(),
        chat_id: from.to_owned(),
        text: text.to_owned(),
        edited: false,
    }]
}

fn strip_whatsapp_prefix(value: &str) -> &str {
    value.strip_prefix("whatsapp:").unwrap_or(value)
}

fn form_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        out.push((high << 4) | low);
                        index += 3;
                    }
                    _ => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(char::from(TABLE[usize::from(b0 >> 2)]));
        out.push(char::from(
            TABLE[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        if chunk.len() > 1 {
            out.push(char::from(
                TABLE[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))],
            ));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[usize::from(b2 & 0x3f)]));
        } else {
            out.push('=');
        }
    }
    out
}

pub(crate) fn basic_auth_header(account_sid: &str, auth_token: &str) -> String {
    format!(
        "Basic {}",
        base64_encode(format!("{account_sid}:{auth_token}").as_bytes())
    )
}

pub(crate) fn form_body(from: &str, to: &str, text: &str) -> String {
    format!(
        "From={}&To={}&Body={}",
        encode_component(from),
        encode_component(to),
        encode_component(text)
    )
}

/// Twilio Messages REST client bound to one account.
#[derive(Debug, Clone)]
pub struct TwilioClient {
    http: HttpClient,
    base_url: String,
    account_sid: String,
    auth_token: String,
}

impl TwilioClient {
    pub fn new(http: HttpClient, account_sid: String, auth_token: String) -> Self {
        Self::with_base_url(http, DEFAULT_BASE_URL.to_owned(), account_sid, auth_token)
    }

    /// Build a client against an alternate API base URL (proxy or tests).
    pub fn with_base_url(
        http: HttpClient,
        base_url: String,
        account_sid: String,
        auth_token: String,
    ) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            account_sid,
            auth_token,
        }
    }

    fn headers(&self) -> Vec<(String, String)> {
        vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            (
                "Authorization".to_owned(),
                basic_auth_header(&self.account_sid, &self.auth_token),
            ),
            (
                "Content-Type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            ),
        ]
    }

    /// Send a text message from `from` to `to`.
    pub async fn send(&self, from: &str, to: &str, text: &str) -> Result<(), HttpError> {
        let url = format!("{}/{}/Messages.json", self.base_url, self.account_sid);
        let body = form_body(from, to, text).into_bytes();
        let response = self
            .http
            .send("POST", &url, &self.headers(), Some(body))
            .await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urlencoded_twilio_webhook_and_strips_whatsapp_prefix() {
        let body = b"MessageSid=SM123&From=whatsapp%3A%2B15551230001&To=whatsapp%3A%2B15550000000&Body=hello+world%21&AccountSid=AC1";
        let messages = parse_twilio(body);
        assert_eq!(
            messages,
            vec![ChannelMessage {
                id: "SM123".to_owned(),
                sender_id: "+15551230001".to_owned(),
                chat_id: "+15551230001".to_owned(),
                text: "hello world!".to_owned(),
                edited: false,
            }]
        );
    }

    #[test]
    fn parses_plain_sms_and_encoded_body() {
        let body = b"From=%2B15551230001&To=%2B15550000000&Body=a%26b%3Dc&MessageSid=SM9";
        let messages = parse_twilio(body);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].sender_id, "+15551230001");
        assert_eq!(messages[0].text, "a&b=c");
    }

    #[test]
    fn rejects_empty_malformed_and_incomplete_forms() {
        for body in [
            &b""[..],
            &b"not a form"[..],
            &b"From=%2B1&To=%2B2&Body=hi"[..],
            &b"MessageSid=SM1&To=%2B2&Body=hi"[..],
            &b"MessageSid=SM1&From=%2B1&Body=hi"[..],
            &b"MessageSid=SM1&From=&To=%2B2&Body=hi"[..],
        ] {
            assert!(
                parse_twilio(body).is_empty(),
                "body {:?}",
                String::from_utf8_lossy(body)
            );
        }
        assert!(parse_twilio(&[0xff, 0xfe]).is_empty());
    }

    #[test]
    fn encodes_basic_auth_and_form_body() {
        assert_eq!(
            basic_auth_header("AC123", "secret"),
            "Basic QUMxMjM6c2VjcmV0"
        );
        assert_eq!(basic_auth_header("", ""), "Basic Og==");
        let body = form_body("+1555", "+1666", "hi & bye");
        assert_eq!(body, "From=%2B1555&To=%2B1666&Body=hi%20%26%20bye");
    }

    #[test]
    fn maps_send_rejection_statuses() {
        assert!(matches!(
            error_for_status(401, &[], b"authenticate"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(403, &[], b"forbidden"),
            Some(HttpError::Auth(_))
        ));
        assert!(matches!(
            error_for_status(429, &[], b"limit"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(502, &[], b"gateway"),
            Some(HttpError::Transient(_))
        ));
        assert!(matches!(
            error_for_status(400, &[], b"invalid"),
            Some(HttpError::Protocol(_))
        ));
    }
}
