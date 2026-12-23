//! Telegram voice notes: inbound STT via `pico-wire::voice` and optional
//! outbound `sendVoice` replies.
//!
//! All audio payloads are bounded (10 MiB inbound download cap in the gateway,
//! 1 MiB outbound `sendVoice` cap). The bot token and voice API key are never
//! included in error messages.

use std::path::PathBuf;

use pico_wire::voice::{
    build_multipart, VoiceClient, VoiceConfig as WireVoiceConfig, MAX_SPEECH_TEXT_BYTES,
};
use pico_wire::{HttpClient, HttpLimits};
use serde_json::{json, Value};

use crate::config::{Config, VoiceConfig};
use crate::paths::{now_unix, read_secret_file};

/// Maximum outbound voice payload sent through Telegram `sendVoice` (1 MiB).
pub const MAX_TELEGRAM_VOICE_SEND_BYTES: usize = 1024 * 1024;
/// Maximum outbound photo/document payload sent through Telegram (5 MiB).
pub const MAX_TELEGRAM_MEDIA_SEND_BYTES: usize = 5 * 1024 * 1024;

fn wire_voice_config(voice: &VoiceConfig) -> WireVoiceConfig {
    WireVoiceConfig {
        base_url: voice.base_url.trim().to_string(),
        stt_model: voice.stt_model.trim().to_string(),
        tts_model: voice.tts_model.trim().to_string(),
        voice: voice.voice.trim().to_string(),
        timeout_secs: voice.timeout_secs,
        ca_file: voice
            .ca_file
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
    }
}

fn build_voice_client(voice: &VoiceConfig) -> Result<VoiceClient, String> {
    let key_file: &PathBuf = voice
        .key_file
        .as_ref()
        .ok_or_else(|| "voice.key_file is not configured".to_string())?;
    let key = read_secret_file(key_file)
        .map_err(|_| "voice.key_file could not be read".to_string())?
        .ok_or_else(|| "voice.key_file is missing or empty".to_string())?;
    Ok(VoiceClient::new(wire_voice_config(voice), key))
}

/// Transcribe inbound Telegram audio bytes through the configured STT endpoint.
pub async fn transcribe(
    voice: &VoiceConfig,
    audio: &[u8],
    filename: &str,
    mime: &str,
) -> Result<String, String> {
    if !voice.configured() {
        return Err("voice is not configured".to_string());
    }
    let client = build_voice_client(voice)?;
    client
        .transcribe(audio, filename, mime)
        .await
        .map_err(|_| "voice transcription failed".to_string())
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Synthesize speech for `text` through the configured TTS endpoint, capped at
/// [`MAX_TELEGRAM_VOICE_SEND_BYTES`].
pub async fn synthesize(voice: &VoiceConfig, text: &str) -> Result<Vec<u8>, String> {
    if !voice.configured() {
        return Err("voice is not configured".to_string());
    }
    let trimmed = truncate_utf8(text.trim(), MAX_SPEECH_TEXT_BYTES);
    if trimmed.is_empty() {
        return Err("speech text is empty".to_string());
    }
    let client = build_voice_client(voice)?;
    let audio = client
        .speak(trimmed)
        .await
        .map_err(|_| "speech synthesis failed".to_string())?;
    if audio.len() > MAX_TELEGRAM_VOICE_SEND_BYTES {
        return Err("synthesized audio exceeds the Telegram voice cap".to_string());
    }
    Ok(audio)
}

/// Raw Telegram Bot API media transport (`getFile`, file download, `sendVoice`).
#[derive(Clone)]
pub struct TelegramMedia {
    http: HttpClient,
    extra_roots: Option<Vec<u8>>,
    base_url: String,
    token: String,
}

impl TelegramMedia {
    pub fn from_config(config: &Config) -> Result<Self, String> {
        let token = read_secret_file(&config.telegram.token_file)
            .map_err(|_| "telegram token file could not be read".to_string())?
            .ok_or_else(|| "telegram token file is missing or empty".to_string())?;
        let extra_roots = match &config.telegram.ca_file {
            Some(path) => Some(
                std::fs::read(path)
                    .map_err(|_| "telegram ca_file could not be read".to_string())?,
            ),
            None => None,
        };
        let http = crate::adapters::http_client_with_ca(config.telegram.ca_file.as_deref())?;
        let base_url = config
            .telegram
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.telegram.org".to_string())
            .trim_end_matches('/')
            .to_string();
        Ok(Self {
            http,
            extra_roots,
            base_url,
            token,
        })
    }

    fn method_url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base_url, self.token)
    }

    async fn post_json(&self, method: &str, body: Value) -> Result<Value, String> {
        let encoded = serde_json::to_vec(&body)
            .map_err(|_| format!("telegram {method}: cannot encode request"))?;
        let headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        let response = self
            .http
            .send("POST", &self.method_url(method), &headers, Some(encoded))
            .await
            .map_err(|_| format!("telegram {method}: request failed"))?;
        if !(200..300).contains(&response.status) {
            return Err(format!("telegram {method}: HTTP {}", response.status));
        }
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|_| format!("telegram {method}: malformed response"))?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!("telegram {method}: API error"));
        }
        value
            .get("result")
            .cloned()
            .ok_or_else(|| format!("telegram {method}: response missing result"))
    }

    pub async fn get_file(&self, file_id: &str) -> Result<Value, String> {
        self.post_json("getFile", json!({ "file_id": file_id }))
            .await
    }

    /// Download a file returned by `getFile`, enforcing `max_bytes` both at the
    /// HTTP response limit and after decoding.
    pub async fn download_file(
        &self,
        file_path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let path = file_path.trim().trim_start_matches('/');
        if path.is_empty()
            || path.contains('\\')
            || path.split('/').any(|part| part.is_empty() || part == "..")
            || path.split('/').any(|part| part == ".")
            || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err("telegram file path is invalid".to_string());
        }
        let url = format!("{}/file/bot{}/{path}", self.base_url, self.token);
        let limits = HttpLimits {
            response_max: max_bytes,
            ..HttpLimits::default()
        };
        let http = HttpClient::new(limits, self.extra_roots.clone())
            .map_err(|_| "telegram file download: client error".to_string())?;
        let response = http
            .send("GET", &url, &[], None)
            .await
            .map_err(|_| "telegram file download failed".to_string())?;
        if (300..400).contains(&response.status) {
            return Err("telegram file download: redirects are not followed".to_string());
        }
        if !(200..300).contains(&response.status) {
            return Err(format!("telegram file download: HTTP {}", response.status));
        }
        if response.body.len() > max_bytes {
            return Err("telegram file download exceeds the size cap".to_string());
        }
        Ok(response.body)
    }

    fn validate_download_path(file_path: &str) -> Result<&str, String> {
        let path = file_path.trim().trim_start_matches('/');
        if path.is_empty()
            || path.contains('\\')
            || path.split('/').any(|part| part.is_empty() || part == "..")
            || path.split('/').any(|part| part == ".")
            || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err("telegram file path is invalid".to_string());
        }
        Ok(path)
    }

    /// Stream a `getFile` download to a 0600 destination file in bounded
    /// 4 KiB chunks, enforcing `max_bytes` before writing past the cap.
    /// Redirects (3xx) are refused without following. On any failure the
    /// partial destination file is removed.
    pub async fn download_file_to(
        &self,
        file_path: &str,
        max_bytes: usize,
        dest: &std::path::Path,
    ) -> Result<usize, String> {
        let path = Self::validate_download_path(file_path)?;
        let url = format!("{}/file/bot{}/{path}", self.base_url, self.token);
        let limits = HttpLimits {
            response_max: max_bytes,
            ..HttpLimits::default()
        };
        let http = HttpClient::new(limits, self.extra_roots.clone())
            .map_err(|_| "telegram file download: client error".to_string())?;
        let mut stream = http
            .send_stream("GET", &url, &[], None)
            .await
            .map_err(|e| match e {
                pico_wire::HttpError::TooLarge(_) => {
                    "telegram file download exceeds the size cap".to_string()
                }
                _ => "telegram file download failed".to_string(),
            })?;
        let status = stream.status();
        if (300..400).contains(&status) {
            return Err("telegram file download: redirects are not followed".to_string());
        }
        if !(200..300).contains(&status) {
            return Err(format!("telegram file download: HTTP {status}"));
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(dest)
            .map_err(|_| "telegram file download: cannot create destination".to_string())?;
        let mut total = 0usize;
        let write_result: Result<(), String> = async {
            while let Some(chunk) = stream.next_chunk().await.map_err(|e| match e {
                pico_wire::HttpError::TooLarge(_) => {
                    "telegram file download exceeds the size cap".to_string()
                }
                _ => "telegram file download failed".to_string(),
            })? {
                total = total.saturating_add(chunk.len());
                if total > max_bytes {
                    return Err("telegram file download exceeds the size cap".to_string());
                }
                use std::io::Write;
                file.write_all(&chunk)
                    .map_err(|_| "telegram file download: write failed".to_string())?;
            }
            file.sync_all()
                .map_err(|_| "telegram file download: flush failed".to_string())?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(dest);
            return Err(err);
        }
        Ok(total)
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_media_multipart(
        &self,
        method: &str,
        field: &str,
        chat_id: i64,
        bytes: &[u8],
        filename: &str,
        mime: &str,
        caption: Option<&str>,
    ) -> Result<Value, String> {
        if bytes.is_empty() {
            return Err(format!("telegram {method}: file is empty"));
        }
        if bytes.len() > MAX_TELEGRAM_MEDIA_SEND_BYTES {
            return Err(format!(
                "telegram {method}: file exceeds the {} byte cap",
                MAX_TELEGRAM_MEDIA_SEND_BYTES
            ));
        }
        let boundary = format!("picochili-{:x}", now_unix());
        let mut fields = vec![("chat_id", chat_id.to_string())];
        if let Some(caption) = caption {
            if !caption.trim().is_empty() {
                fields.push(("caption", caption.trim().to_string()));
            }
        }
        let field_refs: Vec<(&str, &str)> = fields
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let body = build_multipart(&boundary, &field_refs, (field, filename, mime, bytes))
            .map_err(|_| format!("telegram {method}: cannot build multipart body"))?;
        let limits = HttpLimits {
            request_max: body.len() + 1024,
            response_max: 64 * 1024,
            ..HttpLimits::default()
        };
        let http = HttpClient::new(limits, self.extra_roots.clone())
            .map_err(|_| format!("telegram {method}: client error"))?;
        let headers = vec![(
            "Content-Type".to_string(),
            format!("multipart/form-data; boundary={boundary}"),
        )];
        let response = http
            .send("POST", &self.method_url(method), &headers, Some(body))
            .await
            .map_err(|_| format!("telegram {method}: request failed"))?;
        if !(200..300).contains(&response.status) {
            return Err(format!("telegram {method}: HTTP {}", response.status));
        }
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|_| format!("telegram {method}: malformed response"))?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!("telegram {method}: API error"));
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Send a photo through `sendPhoto` (multipart/form-data).
    pub async fn send_photo(
        &self,
        chat_id: i64,
        bytes: &[u8],
        filename: &str,
        caption: Option<&str>,
    ) -> Result<Value, String> {
        self.send_media_multipart(
            "sendPhoto",
            "photo",
            chat_id,
            bytes,
            filename,
            "image/jpeg",
            caption,
        )
        .await
    }

    /// Send a document through `sendDocument` (multipart/form-data).
    pub async fn send_document(
        &self,
        chat_id: i64,
        bytes: &[u8],
        filename: &str,
        mime: &str,
        caption: Option<&str>,
    ) -> Result<Value, String> {
        self.send_media_multipart(
            "sendDocument",
            "document",
            chat_id,
            bytes,
            filename,
            mime,
            caption,
        )
        .await
    }

    /// Send an audio note through `sendVoice` (multipart/form-data). Capped at
    /// [`MAX_TELEGRAM_VOICE_SEND_BYTES`].
    pub async fn send_voice(
        &self,
        chat_id: i64,
        audio: &[u8],
        filename: &str,
        mime: &str,
        duration: Option<u32>,
    ) -> Result<Value, String> {
        if audio.is_empty() {
            return Err("telegram sendVoice: audio is empty".to_string());
        }
        if audio.len() > MAX_TELEGRAM_VOICE_SEND_BYTES {
            return Err("telegram sendVoice: audio exceeds 1 MiB".to_string());
        }
        let boundary = format!("picochili-{:x}", now_unix());
        let mut fields = vec![("chat_id", chat_id.to_string())];
        if let Some(duration) = duration {
            fields.push(("duration", duration.to_string()));
        }
        let field_refs: Vec<(&str, &str)> = fields
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let body = build_multipart(&boundary, &field_refs, ("voice", filename, mime, audio))
            .map_err(|_| "telegram sendVoice: cannot build multipart body".to_string())?;
        let limits = HttpLimits {
            request_max: body.len() + 1024,
            response_max: 64 * 1024,
            ..HttpLimits::default()
        };
        let http = HttpClient::new(limits, self.extra_roots.clone())
            .map_err(|_| "telegram sendVoice: client error".to_string())?;
        let headers = vec![(
            "Content-Type".to_string(),
            format!("multipart/form-data; boundary={boundary}"),
        )];
        let response = http
            .send("POST", &self.method_url("sendVoice"), &headers, Some(body))
            .await
            .map_err(|_| "telegram sendVoice: request failed".to_string())?;
        if !(200..300).contains(&response.status) {
            return Err(format!("telegram sendVoice: HTTP {}", response.status));
        }
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|_| "telegram sendVoice: malformed response".to_string())?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err("telegram sendVoice: API error".to_string());
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// Read a workspace-confined file (rejecting traversal, secret paths, symlinks
/// and oversized files) and send it to Telegram as a photo or document.
pub async fn send_outbound_file(
    config: &Config,
    workspace: &pico_tools::workspace::Workspace,
    chat_id: i64,
    rel_path: &str,
) -> Result<String, String> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return Err("usage: /send <workspace-relative path>".to_string());
    }
    let filename = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(128)
        .collect::<String>();
    if filename.is_empty() || filename == "." || filename == ".." {
        return Err("send refused: invalid file name".to_string());
    }
    let bytes = workspace
        .read_bounded_bytes(trimmed, MAX_TELEGRAM_MEDIA_SEND_BYTES)
        .map_err(|e| format!("send refused: {e}"))?;
    if bytes.is_empty() {
        return Err("send refused: file is empty".to_string());
    }
    let media = TelegramMedia::from_config(config)?;
    match crate::attachments_cli::media_type_for_path(std::path::Path::new(&filename)) {
        Some(mime) if mime.starts_with("image/") => {
            media.send_photo(chat_id, &bytes, &filename, None).await?;
        }
        Some(mime) => {
            media
                .send_document(chat_id, &bytes, &filename, mime, None)
                .await?;
        }
        None => {
            media
                .send_document(chat_id, &bytes, &filename, "application/octet-stream", None)
                .await?;
        }
    }
    Ok(format!("sent file {filename} ({} bytes)", bytes.len()))
}

/// When `[channels.telegram] voice_replies = true` and `[voice]` is configured,
/// synthesize `text` and send it via `sendVoice`. Returns `Ok(true)` when the
/// voice note was sent, `Ok(false)` when voice replies are disabled, and `Err`
/// when synthesis/sending failed so the caller can fall back to text.
pub async fn send_voice_reply(config: &Config, chat_id: i64, text: &str) -> Result<bool, String> {
    if !config.channels.telegram.voice_replies || !config.voice.configured() {
        return Ok(false);
    }
    if text.trim().is_empty() {
        return Ok(false);
    }
    let audio = synthesize(&config.voice, text).await?;
    if audio.len() > MAX_TELEGRAM_VOICE_SEND_BYTES {
        return Ok(false);
    }
    let media = TelegramMedia::from_config(config)?;
    media
        .send_voice(chat_id, &audio, "reply.mp3", "audio/mpeg", None)
        .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_cap_constants_are_bounded() {
        assert_eq!(MAX_TELEGRAM_VOICE_SEND_BYTES, 1024 * 1024);
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        assert_eq!(truncate_utf8("éé", 3), "é");
        assert_eq!(truncate_utf8("abc", 10), "abc");
        assert_eq!(truncate_utf8("abc", 0), "");
    }
}
