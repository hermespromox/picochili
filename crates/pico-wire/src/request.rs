//! Serialized HTTP/1.1 request construction with validation.

use crate::error::{HttpError, HttpLimits};
use crate::tls::ParsedUrl;

const RESERVED: [&str; 6] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "accept-encoding",
    "user-agent",
];

pub(crate) fn build_request(
    limits: &HttpLimits,
    method: &str,
    parsed: &ParsedUrl,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<Vec<u8>, HttpError> {
    if method.is_empty() || !method.bytes().all(is_token_byte) {
        return Err(HttpError::Protocol("invalid HTTP method".to_owned()));
    }
    if let Some(body) = body {
        if body.len() > limits.request_max {
            return Err(HttpError::TooLarge(format!(
                "request body exceeds {} bytes",
                limits.request_max
            )));
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: pico-wire/0.1\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
            parsed.path, parsed.host_header
        )
        .as_bytes(),
    );
    for (name, value) in headers {
        if !valid_header_name(name) || !valid_header_value(value) {
            return Err(HttpError::Protocol(format!(
                "invalid request header: {name}"
            )));
        }
        if RESERVED
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            continue;
        }
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if let Some(body) = body {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(body);
    } else {
        out.extend_from_slice(b"\r\n");
    }
    if out.len() > limits.request_max {
        return Err(HttpError::TooLarge(format!(
            "serialized request exceeds {} bytes",
            limits.request_max
        )));
    }
    Ok(out)
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_token_byte)
}

fn valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..0x7f).contains(&b))
}
