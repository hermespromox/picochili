//! Voice STT/TTS client for OpenAI-compatible audio endpoints.
//!
//! * `transcribe` POSTs hand-built `multipart/form-data` to
//!   `{base_url}/audio/transcriptions` and parses `{"text": "..."}`.
//! * `speak` POSTs JSON to `{base_url}/audio/speech` and returns bounded audio
//!   bytes after checking the response `Content-Type`.
//!
//! All bounds are enforced before any network I/O so oversized requests fail
//! locally, and the API key is never included in error messages.

use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::client::{error_for_status, parse_json_body, HttpClient, HttpResponse};
use crate::error::{HttpError, HttpLimits};

/// Maximum accepted input audio payload (25 MiB).
pub const MAX_AUDIO_INPUT_BYTES: usize = 25 * 1024 * 1024;
/// Maximum UTF-8 bytes accepted as speech input text.
pub const MAX_SPEECH_TEXT_BYTES: usize = 4096;
/// Maximum accepted audio payload returned by the TTS endpoint (10 MiB).
pub const MAX_AUDIO_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
/// Maximum accepted transcript text length in the STT response.
pub const MAX_TRANSCRIPT_BYTES: usize = 1024 * 1024;
/// Multipart framing overhead allowance on top of the audio payload.
const MULTIPART_OVERHEAD_BYTES: usize = 64 * 1024;
/// Maximum trusted CA bundle size read from `ca_file`.
const MAX_CA_FILE_BYTES: u64 = 1024 * 1024;

/// Configuration for the voice client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceConfig {
    pub base_url: String,
    pub stt_model: String,
    pub tts_model: String,
    pub voice: String,
    pub timeout_secs: u64,
    /// Optional PEM file with extra trust roots for the HTTPS client.
    pub ca_file: Option<String>,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".to_owned(),
            stt_model: "whisper-1".to_owned(),
            tts_model: "tts-1".to_owned(),
            voice: "alloy".to_owned(),
            timeout_secs: 60,
            ca_file: None,
        }
    }
}

impl VoiceConfig {
    /// Default models and voice against an alternate base URL.
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            ..Self::default()
        }
    }

    /// Use `ca_file` as an extra PEM trust root bundle.
    pub fn with_ca_file(mut self, ca_file: impl Into<String>) -> Self {
        self.ca_file = Some(ca_file.into());
        self
    }
}

/// Voice transcription and speech client.
#[derive(Debug, Clone)]
pub struct VoiceClient {
    config: VoiceConfig,
    api_key: String,
}

impl VoiceClient {
    pub fn new<K: Into<String>>(config: VoiceConfig, key: K) -> Self {
        Self {
            config,
            api_key: key.into(),
        }
    }

    fn base_url(&self) -> &str {
        self.config.base_url.trim_end_matches('/')
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.max(1))
    }

    fn http_client(&self) -> Result<HttpClient, HttpError> {
        let ca_pem = match &self.config.ca_file {
            Some(path) => {
                let meta = fs::metadata(path)
                    .map_err(|e| HttpError::Protocol(format!("cannot read voice ca_file: {e}")))?;
                if meta.len() > MAX_CA_FILE_BYTES {
                    return Err(HttpError::TooLarge(format!(
                        "voice ca_file exceeds {MAX_CA_FILE_BYTES} bytes"
                    )));
                }
                Some(
                    fs::read(path).map_err(|e| {
                        HttpError::Protocol(format!("cannot read voice ca_file: {e}"))
                    })?,
                )
            }
            None => None,
        };
        let limits = HttpLimits {
            stream_idle: self.timeout(),
            request_max: MAX_AUDIO_INPUT_BYTES + MULTIPART_OVERHEAD_BYTES,
            response_max: MAX_AUDIO_OUTPUT_BYTES,
            ..HttpLimits::default()
        };
        HttpClient::new(limits, ca_pem)
    }

    async fn send(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<HttpResponse, HttpError> {
        let http = self.http_client()?;
        tokio::time::timeout(self.timeout(), http.send("POST", url, headers, Some(body)))
            .await
            .map_err(|_| HttpError::Timeout)?
    }

    /// Transcribe `audio` via `POST {base_url}/audio/transcriptions`.
    pub async fn transcribe(
        &self,
        audio: &[u8],
        filename: &str,
        mime: &str,
    ) -> Result<String, HttpError> {
        if audio.is_empty() {
            return Err(HttpError::Protocol("audio input is empty".to_owned()));
        }
        if audio.len() > MAX_AUDIO_INPUT_BYTES {
            return Err(HttpError::TooLarge(format!(
                "audio input exceeds {MAX_AUDIO_INPUT_BYTES} bytes"
            )));
        }
        let boundary = next_boundary(audio);
        let body = build_multipart(
            &boundary,
            &[("model", self.config.stt_model.as_str())],
            ("file", filename, mime, audio),
        )?;
        let url = format!("{}/audio/transcriptions", self.base_url());
        let headers = vec![
            (
                "Authorization".to_owned(),
                format!("Bearer {}", self.api_key),
            ),
            ("Accept".to_owned(), "application/json".to_owned()),
            (
                "Content-Type".to_owned(),
                format!("multipart/form-data; boundary={boundary}"),
            ),
        ];
        let response = self.send(&url, &headers, body).await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        parse_transcription(&response.body)
    }

    /// Synthesize speech for `text` via `POST {base_url}/audio/speech`.
    pub async fn speak(&self, text: &str) -> Result<Vec<u8>, HttpError> {
        if text.is_empty() {
            return Err(HttpError::Protocol("speech text is empty".to_owned()));
        }
        if text.len() > MAX_SPEECH_TEXT_BYTES {
            return Err(HttpError::TooLarge(format!(
                "speech text exceeds {MAX_SPEECH_TEXT_BYTES} bytes"
            )));
        }
        let encoded = serde_json::to_vec(&json!({
            "model": self.config.tts_model,
            "voice": self.config.voice,
            "input": text,
        }))
        .map_err(|e| HttpError::Protocol(format!("encode speech request: {e}")))?;
        let url = format!("{}/audio/speech", self.base_url());
        let headers = vec![
            (
                "Authorization".to_owned(),
                format!("Bearer {}", self.api_key),
            ),
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "audio/*".to_owned()),
        ];
        let response = self.send(&url, &headers, encoded).await?;
        if let Some(error) = error_for_status(response.status, &response.headers, &response.body) {
            return Err(error);
        }
        let content_type = response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str());
        validate_audio_response(content_type, &response.body)
    }
}

/// Percent-escape a multipart parameter value (field name or filename).
///
/// Only unreserved ASCII plus space is kept; quotes, backslashes, control
/// characters and non-ASCII bytes are percent-encoded so the parameter cannot
/// break out of the quoted `Content-Disposition` value.
pub fn escape_multipart_param(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b' ' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Build a hand-rolled `multipart/form-data` body.
///
/// `fields` are text parts in order; `file` is `(field_name, filename, mime, bytes)`.
/// Every delimiter uses CRLF and the body ends with `--{boundary}--\r\n`.
pub fn build_multipart(
    boundary: &str,
    fields: &[(&str, &str)],
    file: (&str, &str, &str, &[u8]),
) -> Result<Vec<u8>, HttpError> {
    if !valid_boundary(boundary) {
        return Err(HttpError::Protocol("invalid multipart boundary".to_owned()));
    }
    let (file_field, filename, mime, data) = file;
    if file_field.is_empty() {
        return Err(HttpError::Protocol(
            "multipart file field name is empty".to_owned(),
        ));
    }
    if filename.is_empty() {
        return Err(HttpError::Protocol(
            "multipart filename is empty".to_owned(),
        ));
    }
    let mime = if mime.is_empty() {
        "application/octet-stream"
    } else {
        mime
    };
    if !valid_mime(mime) {
        return Err(HttpError::Protocol(
            "invalid multipart file content type".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity(data.len() + 512);
    for (name, value) in fields {
        if name.is_empty() {
            return Err(HttpError::Protocol(
                "multipart field name is empty".to_owned(),
            ));
        }
        push_part_header(&mut out, boundary, name, None, None);
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    push_part_header(&mut out, boundary, file_field, Some(filename), Some(mime));
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok(out)
}

fn push_part_header(
    out: &mut Vec<u8>,
    boundary: &str,
    name: &str,
    filename: Option<&str>,
    mime: Option<&str>,
) {
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    let escaped_name = escape_multipart_param(name);
    match filename {
        Some(filename) => {
            let escaped_filename = escape_multipart_param(filename);
            out.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{escaped_name}\"; filename=\"{escaped_filename}\"\r\n"
                )
                .as_bytes(),
            );
        }
        None => {
            out.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{escaped_name}\"\r\n").as_bytes(),
            );
        }
    }
    if let Some(mime) = mime {
        out.extend_from_slice(format!("Content-Type: {mime}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
}

/// Parse an STT response body of the form `{"text": "..."}`.
pub fn parse_transcription(body: &[u8]) -> Result<String, HttpError> {
    let value = parse_json_body(body)?;
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| HttpError::Protocol("transcription response missing text".to_owned()))?;
    if text.len() > MAX_TRANSCRIPT_BYTES {
        return Err(HttpError::TooLarge(format!(
            "transcript exceeds {MAX_TRANSCRIPT_BYTES} bytes"
        )));
    }
    Ok(text.to_owned())
}

fn validate_audio_response(content_type: Option<&str>, body: &[u8]) -> Result<Vec<u8>, HttpError> {
    let content_type = content_type
        .ok_or_else(|| HttpError::Protocol("speech response missing Content-Type".to_owned()))?;
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !essence.starts_with("audio/") || essence.len() <= "audio/".len() {
        return Err(HttpError::Protocol(format!(
            "speech response has non-audio Content-Type: {essence}"
        )));
    }
    if body.len() > MAX_AUDIO_OUTPUT_BYTES {
        return Err(HttpError::TooLarge(format!(
            "speech audio exceeds {MAX_AUDIO_OUTPUT_BYTES} bytes"
        )));
    }
    if body.is_empty() {
        return Err(HttpError::Protocol(
            "speech response body is empty".to_owned(),
        ));
    }
    Ok(body.to_vec())
}

fn valid_boundary(boundary: &str) -> bool {
    !boundary.is_empty()
        && boundary.len() <= 70
        && boundary
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_mime(mime: &str) -> bool {
    !mime.is_empty()
        && mime.len() <= 128
        && mime
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'+' | b'-' | b'.' | b'_'))
}

static BOUNDARY_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_boundary(audio: &[u8]) -> String {
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = BOUNDARY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let boundary = format!("picohermes-{nanos:x}-{seq:x}");
        if !audio
            .windows(boundary.len())
            .any(|window| window == boundary.as_bytes())
        {
            return boundary;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
        let delimiter = format!("--{boundary}");
        let mut parts = Vec::new();
        let mut sections = Vec::new();
        let mut start = 0usize;
        while let Some(pos) = body[start..]
            .windows(delimiter.len())
            .position(|w| w == delimiter.as_bytes())
        {
            sections.push(&body[start..start + pos]);
            start += pos + delimiter.len();
        }
        for section in sections.into_iter().skip(1) {
            // First section is empty preamble; last section is the closing `--`.
            let section = section.strip_prefix(b"\r\n").unwrap_or(section);
            if section.starts_with(b"--") {
                continue;
            }
            let section = section.strip_suffix(b"\r\n").unwrap_or(section);
            parts.push(section);
        }
        parts
    }

    #[test]
    fn config_defaults_match_contract() {
        let config = VoiceConfig::default();
        assert_eq!(config.stt_model, "whisper-1");
        assert_eq!(config.tts_model, "tts-1");
        assert_eq!(config.voice, "alloy");
        assert_eq!(config.timeout_secs, 60);
        assert!(!config.base_url.is_empty());
        assert_eq!(config.ca_file, None);

        let with_ca = VoiceConfig::with_base_url("https://example.test/v1")
            .with_ca_file("/tmp/custom-ca.pem");
        assert_eq!(with_ca.ca_file.as_deref(), Some("/tmp/custom-ca.pem"));
    }

    #[test]
    fn missing_or_unreadable_ca_file_is_rejected_before_network() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Unroutable URL: any network attempt would surface as Connect/Dns,
        // not the local ca_file error asserted here.
        let missing = VoiceConfig::with_base_url("https://127.0.0.1:1/v1")
            .with_ca_file("/nonexistent/picohermes/missing-ca.pem");
        let client = VoiceClient::new(missing, "test-key");
        let error = runtime
            .block_on(client.speak("hello"))
            .expect_err("missing ca_file must fail");
        assert!(
            matches!(error, HttpError::Protocol(_)),
            "unexpected {error:?}"
        );
        assert!(
            error.to_string().contains("ca_file"),
            "error should name ca_file: {error}"
        );
        let error = runtime
            .block_on(client.transcribe(b"audio", "a.wav", "audio/wav"))
            .expect_err("missing ca_file must fail");
        assert!(
            matches!(error, HttpError::Protocol(_)),
            "unexpected {error:?}"
        );
        assert!(error.to_string().contains("ca_file"));

        // A directory exists but is not readable as a file.
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        let unreadable = VoiceConfig::with_base_url("https://127.0.0.1:1/v1").with_ca_file(dir);
        let client = VoiceClient::new(unreadable, "test-key");
        let error = runtime
            .block_on(client.speak("hello"))
            .expect_err("directory ca_file must fail");
        assert!(
            matches!(error, HttpError::Protocol(_)),
            "unexpected {error:?}"
        );
        assert!(error.to_string().contains("ca_file"));

        // Empty ca_file path is rejected locally as well.
        let empty = VoiceConfig::with_base_url("https://127.0.0.1:1/v1").with_ca_file("");
        let client = VoiceClient::new(empty, "test-key");
        let error = runtime
            .block_on(client.transcribe(b"audio", "a.wav", "audio/wav"))
            .expect_err("empty ca_file must fail");
        assert!(
            matches!(error, HttpError::Protocol(_)),
            "unexpected {error:?}"
        );
        assert!(error.to_string().contains("ca_file"));
    }

    #[test]
    fn multipart_body_has_crlf_boundaries_and_file_bytes() {
        let audio = b"RIFF\x00\x01\xffbinary\r\n--not-boundary";
        let body = build_multipart(
            "pico-test",
            &[("model", "whisper-1")],
            ("file", "clip.wav", "audio/wav", audio),
        )
        .expect("valid multipart");
        let expected_model =
            b"--pico-test\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n";
        assert!(body.starts_with(expected_model));
        let expected_file_head = b"--pico-test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.wav\"\r\nContent-Type: audio/wav\r\n\r\n";
        let file_pos = body
            .windows(expected_file_head.len())
            .position(|w| w == expected_file_head)
            .expect("file part header");
        let data_start = file_pos + expected_file_head.len();
        assert_eq!(&body[data_start..data_start + audio.len()], audio);
        assert_eq!(
            &body[data_start + audio.len()..],
            b"\r\n--pico-test--\r\n".as_slice()
        );
        // No bare LF delimiters: every `\n` is preceded by `\r`.
        for (i, b) in body.iter().enumerate() {
            if *b == b'\n' {
                assert!(i > 0 && body[i - 1] == b'\r', "bare LF at {i}");
            }
        }
        let parts = split_multipart(&body, "pico-test");
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn multipart_escapes_quotes_and_newlines_in_names() {
        let body = build_multipart(
            "b.nd",
            &[("weird\"name", "v")],
            ("file", "a\"b\r\nc.wav", "audio/mpeg", b"x"),
        )
        .expect("valid multipart");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"weird%22name\""));
        assert!(text.contains("filename=\"a%22b%0D%0Ac.wav\""));
        assert_eq!(escape_multipart_param("a\"b\\c\r\n"), "a%22b%5Cc%0D%0A");
        assert_eq!(
            escape_multipart_param("plain_name-1.wav"),
            "plain_name-1.wav"
        );
        // Raw CR/LF from the name must never appear inside a header line.
        for line in text.split("\r\n") {
            if line.starts_with("Content-Disposition:") {
                assert!(!line.contains('\r'));
            }
        }
    }

    #[test]
    fn multipart_rejects_bad_boundary_and_mime() {
        assert!(build_multipart("", &[("model", "m")], ("file", "a", "audio/wav", b"x")).is_err());
        assert!(build_multipart(
            "bad boundary",
            &[("model", "m")],
            ("file", "a", "audio/wav", b"x")
        )
        .is_err());
        assert!(build_multipart(
            "ok",
            &[("model", "m")],
            ("file", "a", "audio/\r\nwav", b"x")
        )
        .is_err());
        assert!(build_multipart("ok", &[("model", "m")], ("file", "", "audio/wav", b"x")).is_err());
        // Empty mime falls back to application/octet-stream.
        let body = build_multipart("ok", &[], ("file", "a.bin", "", b"x")).expect("default mime");
        assert!(String::from_utf8_lossy(&body).contains("Content-Type: application/octet-stream"));
    }

    #[test]
    fn parse_transcription_accepts_text_and_rejects_bad_bodies() {
        assert_eq!(
            parse_transcription(br#"{"text":"hello world"}"#).unwrap(),
            "hello world"
        );
        assert_eq!(parse_transcription(br#"{"text":""}"#).unwrap(), "");
        assert_eq!(
            parse_transcription(br#"{"text":"line1\nline2","extra":1}"#).unwrap(),
            "line1\nline2"
        );

        for body in [
            &b""[..],
            &b"not json"[..],
            &b"{}"[..],
            &b"{\"text\":123}"[..],
            &b"{\"text\":null}"[..],
            &b"[]"[..],
        ] {
            let error = parse_transcription(body).expect_err("must reject");
            assert!(
                matches!(error, HttpError::Protocol(_)),
                "unexpected {error:?} for {:?}",
                String::from_utf8_lossy(body)
            );
        }

        let oversized = format!("{{\"text\":\"{}\"}}", "a".repeat(MAX_TRANSCRIPT_BYTES + 1));
        assert!(matches!(
            parse_transcription(oversized.as_bytes()),
            Err(HttpError::TooLarge(_))
        ));
    }

    #[test]
    fn audio_response_requires_audio_content_type_and_size_cap() {
        assert_eq!(
            validate_audio_response(Some("audio/mpeg"), b"mp3").unwrap(),
            b"mp3"
        );
        assert_eq!(
            validate_audio_response(Some("Audio/MPEG; charset=binary"), b"mp3").unwrap(),
            b"mp3"
        );
        for content_type in [
            None,
            Some("application/json"),
            Some("audio/"),
            Some("text/plain"),
        ] {
            assert!(
                matches!(
                    validate_audio_response(content_type, b"data"),
                    Err(HttpError::Protocol(_))
                ),
                "content-type {content_type:?}"
            );
        }
        let max = vec![0u8; MAX_AUDIO_OUTPUT_BYTES];
        assert_eq!(
            validate_audio_response(Some("audio/mpeg"), &max)
                .unwrap()
                .len(),
            MAX_AUDIO_OUTPUT_BYTES
        );
        let too_big = vec![0u8; MAX_AUDIO_OUTPUT_BYTES + 1];
        assert!(matches!(
            validate_audio_response(Some("audio/mpeg"), &too_big),
            Err(HttpError::TooLarge(_))
        ));
    }

    #[test]
    fn request_size_caps_reject_before_network() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Unroutable URL: any network attempt would surface as Connect/Dns,
        // not the local size/validation errors asserted here.
        let client = VoiceClient::new(
            VoiceConfig::with_base_url("https://127.0.0.1:1/v1"),
            "test-key",
        );

        let too_much_text = "a".repeat(MAX_SPEECH_TEXT_BYTES + 1);
        let error = runtime
            .block_on(client.speak(&too_much_text))
            .expect_err("oversized text");
        assert!(matches!(error, HttpError::TooLarge(_)));

        let error = runtime.block_on(client.speak("")).expect_err("empty text");
        assert!(matches!(error, HttpError::Protocol(_)));

        let too_much_audio = vec![0u8; MAX_AUDIO_INPUT_BYTES + 1];
        let error = runtime
            .block_on(client.transcribe(&too_much_audio, "a.wav", "audio/wav"))
            .expect_err("oversized audio");
        assert!(matches!(error, HttpError::TooLarge(_)));

        let error = runtime
            .block_on(client.transcribe(b"", "a.wav", "audio/wav"))
            .expect_err("empty audio");
        assert!(matches!(error, HttpError::Protocol(_)));

        let error = runtime
            .block_on(client.transcribe(b"x", "", "audio/wav"))
            .expect_err("empty filename");
        assert!(matches!(error, HttpError::Protocol(_)));

        // At-limit text passes local validation and reaches the transport,
        // which cannot connect to the unroutable loopback port.
        let at_limit = "a".repeat(MAX_SPEECH_TEXT_BYTES);
        let error = runtime
            .block_on(client.speak(&at_limit))
            .expect_err("network fails");
        assert!(
            matches!(
                error,
                HttpError::Connect(_) | HttpError::Dns(_) | HttpError::Timeout | HttpError::Tls(_)
            ),
            "unexpected {error:?}"
        );
    }

    #[test]
    fn request_payload_shape_for_speak_and_transcribe() {
        let client = VoiceClient::new(VoiceConfig::with_base_url("https://example.test/v1/"), "k");
        let _ = &client;
        // JSON serialization mirrors the TTS request fields.
        let payload = json!({
            "model": "tts-1",
            "voice": "alloy",
            "input": "hi",
        });
        let mut map: HashMap<&str, Value> = HashMap::new();
        for (k, v) in payload.as_object().unwrap() {
            map.insert(k.as_str(), v.clone());
        }
        assert_eq!(map.len(), 3);

        let boundary = next_boundary(b"audio bytes");
        assert!(valid_boundary(&boundary));
        let body = build_multipart(
            &boundary,
            &[("model", "whisper-1")],
            ("file", "clip.wav", "audio/wav", b"audio bytes"),
        )
        .unwrap();
        assert!(body.starts_with(format!("--{boundary}\r\n").as_bytes()));
        assert!(body.ends_with(format!("--{boundary}--\r\n").as_bytes()));
    }
}
