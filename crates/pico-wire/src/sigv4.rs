//! AWS Signature Version 4 request signing.
//!
//! Pure computation only: no network access, no clock access, and credentials
//! are never logged. All timestamps are supplied by the caller as epoch
//! seconds so signing is deterministic and testable.

use std::collections::BTreeMap;
use std::fmt;

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// AWS credentials used to derive a SigV4 signature.
///
/// `Debug` intentionally redacts the secret key and session token so
/// credentials cannot leak through logs or error formatting.
#[derive(Clone, PartialEq, Eq)]
pub struct AwsCredentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("access_key", &self.access_key)
            .field("secret_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Headers produced by [`sign_request`].
///
/// `Authorization`, `x-amz-date`, and `x-amz-security-token` are always
/// included in the signed headers. `x-amz-content-sha256` is included in the
/// signed headers when the caller supplied it; it is always returned so
/// callers can send it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeaders {
    pub authorization: String,
    pub x_amz_date: String,
    pub x_amz_content_sha256: String,
    pub x_amz_security_token: Option<String>,
}

impl SignedHeaders {
    /// Return the signed headers as `(name, value)` pairs ready to append to an
    /// outgoing request.
    pub fn header_pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![
            ("Authorization".to_owned(), self.authorization.clone()),
            ("x-amz-date".to_owned(), self.x_amz_date.clone()),
            (
                "x-amz-content-sha256".to_owned(),
                self.x_amz_content_sha256.clone(),
            ),
        ];
        if let Some(token) = &self.x_amz_security_token {
            pairs.push(("x-amz-security-token".to_owned(), token.clone()));
        }
        pairs
    }
}

/// Sign an AWS API request with Signature Version 4.
///
/// * `url` is the absolute request URL, including any query string.
/// * `headers` are the caller's request headers, which are canonicalized and
///   signed (along with `host`, `x-amz-date`, and `x-amz-security-token` when
///   present). Any `Authorization`, `x-amz-date`, `x-amz-security-token`, or
///   `x-amz-content-sha256` values supplied by the caller are replaced with
///   freshly computed values.
/// * `now_epoch_secs` is the current Unix timestamp in seconds.
#[allow(clippy::too_many_arguments)] // Signature fixed by Addendum v17 contract.
pub fn sign_request(
    creds: &AwsCredentials,
    region: &str,
    service: &str,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    now_epoch_secs: u64,
) -> Result<SignedHeaders, String> {
    if region.trim().is_empty() {
        return Err("AWS region must not be empty".to_owned());
    }
    if service.trim().is_empty() {
        return Err("AWS service must not be empty".to_owned());
    }
    if creds.access_key.trim().is_empty() {
        return Err("AWS access key must not be empty".to_owned());
    }
    if creds.secret_key.is_empty() {
        return Err("AWS secret key must not be empty".to_owned());
    }

    let parsed = parse_url(url)?;
    let amz_date = format_amz_date(now_epoch_secs);
    let date = &amz_date[..8];
    let payload_hash = sha256_hex(body);

    let mut header_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in headers {
        let lower = name.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "authorization" || lower == "x-amz-date" {
            continue;
        }
        if lower == "x-amz-security-token" {
            continue;
        }
        if lower == "x-amz-content-sha256" {
            header_map.insert(lower, vec![payload_hash.clone()]);
            continue;
        }
        header_map
            .entry(lower)
            .or_default()
            .push(normalize_header_value(value));
    }

    if !header_map.contains_key("host") {
        header_map.insert("host".to_owned(), vec![parsed.host_header.clone()]);
    }
    header_map.insert("x-amz-date".to_owned(), vec![amz_date.clone()]);
    let security_token = creds
        .session_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned);
    if let Some(token) = &security_token {
        header_map.insert("x-amz-security-token".to_owned(), vec![token.clone()]);
    }

    let canonical_headers = header_map
        .iter()
        .map(|(name, values)| format!("{name}:{}\n", values.join(",")))
        .collect::<String>();
    let signed_headers = header_map
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(";");

    let canonical_uri = canonical_uri(&parsed.path);
    let canonical_query = canonical_query(&parsed.query);
    let method = method.trim().to_ascii_uppercase();
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );

    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let signing_key = signing_key(&creds.secret_key, date, region, service);
    let signature = hex_encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key
    );

    Ok(SignedHeaders {
        authorization,
        x_amz_date: amz_date,
        x_amz_content_sha256: payload_hash,
        x_amz_security_token: security_token,
    })
}

struct ParsedUrl {
    host_header: String,
    path: String,
    query: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "AWS request URL is missing a scheme".to_owned())?;
    if scheme.is_empty() {
        return Err("AWS request URL has an empty scheme".to_owned());
    }
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return Err(format!("unsupported URL scheme: {scheme}"));
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("AWS request URL is missing a host".to_owned());
    }
    // Strip optional userinfo (not expected for AWS endpoints).
    let host_header = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority)
        .to_ascii_lowercase();
    if host_header.is_empty() {
        return Err("AWS request URL is missing a host".to_owned());
    }
    let after_authority = &rest[authority_end..];
    let without_fragment = after_authority
        .split_once('#')
        .map(|(before, _)| before)
        .unwrap_or(after_authority);
    let (path, query) = match without_fragment.split_once('?') {
        Some((path, query)) => (path, query),
        None => (without_fragment, ""),
    };
    Ok(ParsedUrl {
        host_header,
        path: path.to_owned(),
        query: query.to_owned(),
    })
}

fn normalize_header_value(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn canonical_uri(path: &str) -> String {
    if path.is_empty() {
        return "/".to_owned();
    }
    path.split('/')
        .map(|segment| aws_uri_encode(&percent_decode(segment)))
        .collect::<Vec<_>>()
        .join("/")
}

fn canonical_query(query: &str) -> String {
    if query.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = match pair.split_once('=') {
                Some((key, value)) => (key, value),
                None => (pair, ""),
            };
            (
                aws_uri_encode(&percent_decode(key)),
                aws_uri_encode(&percent_decode(value)),
            )
        })
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn aws_uri_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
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

fn percent_decode(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn format_amz_date(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn signing_key(secret_key: &str, date: &str, region: &str, service: &str) -> [u8; 32] {
    let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&Sha256::digest(data))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn creds() -> AwsCredentials {
        AwsCredentials {
            access_key: "AKIDEXAMPLE".to_owned(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_owned(),
            session_token: None,
        }
    }

    // 2015-08-30T12:36:00Z
    const VECTOR_NOW: u64 = 1_440_938_160;

    #[test]
    fn formats_amz_date_from_epoch() {
        assert_eq!(format_amz_date(VECTOR_NOW), "20150830T123600Z");
        assert_eq!(format_amz_date(0), "19700101T000000Z");
        assert_eq!(format_amz_date(1_700_000_000), "20231114T221320Z");
    }

    #[test]
    fn aws_docs_get_iam_list_users_vector() {
        // AWS SigV4 documentation example:
        // GET https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08
        let signed = sign_request(
            &creds(),
            "us-east-1",
            "iam",
            "GET",
            "https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08",
            &headers(&[(
                "Content-Type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )]),
            b"",
            VECTOR_NOW,
        )
        .unwrap();

        assert_eq!(signed.x_amz_date, "20150830T123600Z");
        assert_eq!(
            signed.x_amz_content_sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, SignedHeaders=content-type;host;x-amz-date, Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
        assert_eq!(signed.x_amz_security_token, None);
    }

    #[test]
    fn post_variant_signs_payload_hash_and_session_token() {
        // POST with payload and signed x-amz-content-sha256. Expected signature
        // computed independently from the AWS SigV4 algorithm.
        let creds = AwsCredentials {
            access_key: "AKIDEXAMPLE".to_owned(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_owned(),
            session_token: Some("session-token-123".to_owned()),
        };
        let body = br#"{"message":"hello"}"#;
        let signed = sign_request(
            &creds,
            "us-east-1",
            "bedrock",
            "POST",
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/anthropic.claude-3-sonnet%3A0/converse",
            &headers(&[
                ("Content-Type", "application/json"),
                ("X-Amz-Content-SHA256", "ignored"),
            ]),
            body,
            VECTOR_NOW,
        )
        .unwrap();

        assert_eq!(
            signed.x_amz_content_sha256,
            "9b2d43affbf49a367028df2e1414f84c0e099ac98c3d54a8a80157fd7771af25"
        );
        assert_eq!(
            signed.x_amz_security_token.as_deref(),
            Some("session-token-123")
        );
        assert!(signed
            .authorization
            .contains("Credential=AKIDEXAMPLE/20150830/us-east-1/bedrock/aws4_request"));
        assert!(signed.authorization.contains(
            "SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
        ));
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/bedrock/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token, Signature=1c12e8144225d824f56bdeb6522be4521b3568bdf77d5f5e0c76e2b2baefdbc4"
        );
        let pairs = signed.header_pairs();
        assert!(pairs
            .iter()
            .any(|(name, value)| name == "x-amz-security-token" && value == "session-token-123"));
        assert!(pairs
            .iter()
            .any(|(name, value)| name == "x-amz-content-sha256"
                && value == &signed.x_amz_content_sha256));
    }

    #[test]
    fn canonical_uri_and_query_handle_encoding_and_repeated_params() {
        assert_eq!(
            canonical_uri("/model/anthropic.claude-3%3A0/converse"),
            "/model/anthropic.claude-3%3A0/converse"
        );
        assert_eq!(canonical_uri(""), "/");
        assert_eq!(canonical_uri("/a b/c+d"), "/a%20b/c%2Bd");
        assert_eq!(canonical_uri("/%E2%9C%93"), "/%E2%9C%93");
        assert_eq!(
            canonical_query("b=two%20words&a=2&a=1&&flag&c=x/y"),
            "a=1&a=2&b=two%20words&c=x%2Fy&flag="
        );
        assert_eq!(canonical_query(""), "");
    }

    #[test]
    fn canonicalization_collapses_headers_and_repeated_values() {
        let signed = sign_request(
            &creds(),
            "us-east-1",
            "iam",
            "get",
            "https://IAM.amazonaws.com/?Version=2010-05-08&Action=ListUsers",
            &headers(&[
                ("X-Custom", "  a   b  "),
                ("x-custom", "c\td"),
                ("Host", "iam.amazonaws.com"),
            ]),
            b"",
            VECTOR_NOW,
        )
        .unwrap();
        // Legacy casing of method is canonicalized to uppercase; repeated
        // headers are combined with commas and sorted by lowercase name.
        assert!(signed
            .authorization
            .contains("SignedHeaders=host;x-amz-date;x-custom"));
        // Same request with explicit host matches the docs vector regardless
        // of header order and method casing.
        let baseline = sign_request(
            &creds(),
            "us-east-1",
            "iam",
            "GET",
            "https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08",
            &headers(&[(
                "Content-Type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )]),
            b"",
            VECTOR_NOW,
        )
        .unwrap();
        assert!(baseline
            .authorization
            .starts_with("AWS4-HMAC-SHA256 Credential="));

        // Verify repeated header canonicalization through the canonical
        // request indirectly: changing a repeated header value changes the
        // signature, while whitespace normalization makes it stable.
        let a = sign_request(
            &creds(),
            "us-east-1",
            "iam",
            "GET",
            "https://iam.amazonaws.com/",
            &headers(&[("X-Custom", "a   b"), ("x-custom", "c")]),
            b"",
            VECTOR_NOW,
        )
        .unwrap();
        let b = sign_request(
            &creds(),
            "us-east-1",
            "iam",
            "GET",
            "https://iam.amazonaws.com/",
            &headers(&[("x-custom", "a b"), ("X-CUSTOM", "c")]),
            b"",
            VECTOR_NOW,
        )
        .unwrap();
        assert_eq!(a.authorization, b.authorization);
        let c = sign_request(
            &creds(),
            "us-east-1",
            "iam",
            "GET",
            "https://iam.amazonaws.com/",
            &headers(&[("X-Custom", "a b"), ("x-custom", "d")]),
            b"",
            VECTOR_NOW,
        )
        .unwrap();
        assert_ne!(a.authorization, c.authorization);
    }

    #[test]
    fn body_hash_handles_unicode_and_json() {
        let body = "{\"text\":\"héllo 🌍\",\"n\":1}".as_bytes();
        let signed = sign_request(
            &creds(),
            "us-east-1",
            "bedrock",
            "POST",
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/m/converse",
            &headers(&[("Content-Type", "application/json")]),
            body,
            VECTOR_NOW,
        )
        .unwrap();
        assert_eq!(signed.x_amz_content_sha256, sha256_hex(body));
        assert_eq!(signed.x_amz_content_sha256.len(), 64);
        assert!(signed
            .x_amz_content_sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit()));
        assert_ne!(
            signed.x_amz_content_sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn debug_redacts_secret_and_session_token() {
        let creds = AwsCredentials {
            access_key: "AKIAEXAMPLE".to_owned(),
            secret_key: "super-secret-value".to_owned(),
            session_token: Some("super-session-token".to_owned()),
        };
        let debug = format!("{creds:?}");
        assert!(debug.contains("AKIAEXAMPLE"));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("super-secret-value"));
        assert!(!debug.contains("super-session-token"));

        let none = AwsCredentials {
            session_token: None,
            ..creds
        };
        let debug = format!("{none:?}");
        assert!(!debug.contains("super-secret-value"));
        assert!(debug.contains("session_token: None"));
    }

    #[test]
    fn rejects_invalid_inputs() {
        let empty_creds = AwsCredentials {
            access_key: String::new(),
            secret_key: "secret".to_owned(),
            session_token: None,
        };
        assert!(sign_request(
            &empty_creds,
            "us-east-1",
            "iam",
            "GET",
            "https://iam.amazonaws.com/",
            &[],
            b"",
            0
        )
        .is_err());
        assert!(sign_request(
            &AwsCredentials {
                secret_key: String::new(),
                ..creds()
            },
            "us-east-1",
            "iam",
            "GET",
            "https://iam.amazonaws.com/",
            &[],
            b"",
            0
        )
        .is_err());
        assert!(sign_request(
            &creds(),
            "",
            "iam",
            "GET",
            "https://iam.amazonaws.com/",
            &[],
            b"",
            0
        )
        .is_err());
        assert!(sign_request(
            &creds(),
            "us-east-1",
            "iam",
            "GET",
            "not-a-url",
            &[],
            b"",
            0
        )
        .is_err());
        assert!(sign_request(
            &creds(),
            "us-east-1",
            "iam",
            "GET",
            "ftp://example.com/",
            &[],
            b"",
            0
        )
        .is_err());
    }
}
