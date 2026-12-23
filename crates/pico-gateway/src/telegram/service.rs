//! Async long-poll Telegram service built on the pure parsing/chunking logic.

use super::api::{
    CallbackQuery, CallbackResponse, DedupeStore, MediaAttachment, MediaKind, TelegramApi,
    TelegramHandler,
};
use super::format::truncate_utf16;
use super::{
    chunk_text, parse_approval_command, parse_callback_data, parse_command, utf16_len,
    ApprovalCommand, ApprovalParse, CallbackData, Command, IgnoreReason, RejectionKind,
    UpdateStatus, MAX_CALLBACK_DATA_BYTES, MAX_MEDIA_DOWNLOAD_BYTES, MAX_REPLY_CONTEXT_BYTES,
};
use crate::clock::Clock;
use crate::outbox::durable::{DurableRecord, Outbox as DurableOutbox};
use crate::runtime::{parse_retry_after, StopToken};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::select;

pub const TELEGRAM_BATCH_LIMIT: usize = 100;
pub const DEFAULT_POLL_TIMEOUT_SECS: u64 = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollReport {
    pub statuses: Vec<UpdateStatus>,
    pub next_offset: Option<i64>,
    pub replies_enqueued: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryReport {
    pub attempted: usize,
    pub delivered: usize,
    pub failed: usize,
}

enum Verdict {
    Ignore(IgnoreReason),
    Reject(RejectionKind),
    Accept {
        text: String,
        command: Option<Command>,
        approval: ApprovalParse,
    },
    AcceptVoice {
        file_id: String,
        filename: String,
        mime: String,
    },
    AcceptCallback {
        query: CallbackQuery,
        parsed: CallbackData,
    },
    AcceptMedia {
        descriptor: MediaDescriptor,
    },
    MediaUnsupported {
        reason: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MediaDescriptor {
    kind: MediaKind,
    file_id: String,
    filename: String,
    mime: String,
    caption: Option<String>,
    reply_to_text: Option<String>,
}

fn sanitize_filename(name: &str, fallback: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let base: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(128)
        .collect();
    if base.is_empty() || base == "." || base == ".." {
        fallback.to_string()
    } else {
        base
    }
}

fn sanitize_mime(raw: &str, fallback: &str) -> String {
    let mime = raw.trim().to_ascii_lowercase();
    if !mime.is_empty()
        && mime.len() <= 64
        && mime.contains('/')
        && !mime.bytes().any(|b| b <= 0x20 || b >= 0x7f || b == b';')
    {
        mime
    } else {
        fallback.to_string()
    }
}

/// Refuse executable/script/archive payloads that the owner did not ask to run.
fn document_type_allowed(mime: &str, filename: &str) -> bool {
    let ext = filename
        .rsplit('.')
        .next()
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    const DENIED_EXT: &[&str] = &[
        "exe", "dll", "so", "dylib", "com", "bat", "cmd", "sh", "ps1", "msi", "bin", "apk", "deb",
        "rpm", "jar", "scr", "pif", "vbs", "js", "mjs", "cgi",
    ];
    if DENIED_EXT.contains(&ext.as_str()) {
        return false;
    }
    const DENIED_MIME: &[&str] = &[
        "application/x-executable",
        "application/x-sharedlib",
        "application/x-dosexec",
        "application/x-msdownload",
        "application/x-sh",
        "application/x-shellscript",
        "text/x-shellscript",
        "application/java-archive",
        "application/x-msi",
        "application/x-deb",
        "application/x-rpm",
    ];
    if DENIED_MIME.contains(&mime) {
        return false;
    }
    mime.starts_with("text/")
        || mime.starts_with("image/")
        || mime.starts_with("audio/")
        || mime.starts_with("video/")
        || mime == "application/pdf"
        || mime == "application/json"
        || mime == "application/xml"
        || mime == "application/csv"
        || mime == "application/zip"
        || mime == "application/octet-stream"
        || mime == "application/msword"
        || mime == "application/vnd.ms-excel"
        || mime.starts_with("application/vnd.openxmlformats-officedocument.")
        || mime.starts_with("application/vnd.oasis.opendocument.")
}

fn reply_context_text(msg: &Value) -> Option<String> {
    let reply = msg.get("reply_to_message")?.as_object()?;
    let raw = reply
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| reply.get("caption").and_then(Value::as_str))?;
    let cleaned: String = raw
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    let mut end = cleaned.len().min(MAX_REPLY_CONTEXT_BYTES);
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    let trimmed = cleaned[..end].trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Extract photo/document descriptors from a Telegram message. Returns
/// `(descriptor, error)` where `error` is an explicit refusal reason and
/// `descriptor` is present for supported, bounded media.
fn media_attachment(msg: &Value) -> Option<Result<MediaDescriptor, &'static str>> {
    let caption = match msg.get("caption").and_then(Value::as_str) {
        Some(caption) => {
            if utf16_len(caption) > super::TELEGRAM_MAX_UTF16 {
                return Some(Err("caption is too long"));
            }
            let trimmed = caption.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        None => None,
    };
    let reply_to_text = reply_context_text(msg);
    if let Some(photos) = msg.get("photo").and_then(Value::as_array) {
        let chosen = photos.iter().filter(|p| p.is_object()).max_by_key(|p| {
            (
                p.get("file_size").and_then(Value::as_u64).unwrap_or(0),
                p.get("width").and_then(Value::as_u64).unwrap_or(0)
                    * p.get("height").and_then(Value::as_u64).unwrap_or(0),
            )
        })?;
        let file_id = chosen.get("file_id").and_then(Value::as_str)?.trim();
        if file_id.is_empty() {
            return Some(Err("photo is missing a file id"));
        }
        if chosen
            .get("file_size")
            .and_then(Value::as_u64)
            .is_some_and(|size| size > MAX_MEDIA_DOWNLOAD_BYTES as u64)
        {
            return Some(Err("image exceeds the download cap"));
        }
        return Some(Ok(MediaDescriptor {
            kind: MediaKind::Photo,
            file_id: file_id.to_string(),
            filename: "photo.jpg".to_string(),
            mime: "image/jpeg".to_string(),
            caption,
            reply_to_text,
        }));
    }
    if let Some(doc) = msg.get("document").filter(|d| d.is_object()) {
        let file_id = doc.get("file_id").and_then(Value::as_str)?.trim();
        if file_id.is_empty() {
            return Some(Err("document is missing a file id"));
        }
        if doc
            .get("file_size")
            .and_then(Value::as_u64)
            .is_some_and(|size| size > MAX_MEDIA_DOWNLOAD_BYTES as u64)
        {
            return Some(Err("document exceeds the download cap"));
        }
        let filename = match doc.get("file_name").and_then(Value::as_str) {
            Some(name) => sanitize_filename(name, "document.bin"),
            None => "document.bin".to_string(),
        };
        let mime = sanitize_mime(
            doc.get("mime_type").and_then(Value::as_str).unwrap_or(""),
            "application/octet-stream",
        );
        if !document_type_allowed(&mime, &filename) {
            return Some(Err("document type is not supported"));
        }
        return Some(Ok(MediaDescriptor {
            kind: MediaKind::Document,
            file_id: file_id.to_string(),
            filename,
            mime,
            caption,
            reply_to_text,
        }));
    }
    None
}

/// Extract a bounded, safe voice/audio attachment descriptor from a Telegram
/// message object. `audio` entries require an `audio/*` mime type; `voice`
/// defaults to Ogg. Returns `None` for unsupported media.
fn voice_attachment(msg: &Value) -> Option<(String, String, String, Option<u64>)> {
    let (media, is_audio) = match msg.get("voice") {
        Some(voice) if voice.is_object() => (voice, false),
        _ => match msg.get("audio") {
            Some(audio) if audio.is_object() => (audio, true),
            _ => return None,
        },
    };
    let file_id = media.get("file_id").and_then(Value::as_str)?.trim();
    if file_id.is_empty() {
        return None;
    }
    let mime_raw = media
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or(if is_audio { "" } else { "audio/ogg" })
        .trim()
        .to_ascii_lowercase();
    if is_audio && !mime_raw.starts_with("audio/") {
        return None;
    }
    let mime = if mime_raw.starts_with("audio/")
        && mime_raw.len() <= 64
        && !mime_raw
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || b == b';')
    {
        mime_raw
    } else {
        "audio/ogg".to_string()
    };
    let sanitize = |name: &str, fallback: &str| -> String {
        let base = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
        let base: String = base
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .take(128)
            .collect();
        if base.is_empty() || base == "." || base == ".." {
            fallback.to_string()
        } else {
            base
        }
    };
    let filename = match media.get("file_name").and_then(Value::as_str) {
        Some(name) => sanitize(name, if is_audio { "audio.bin" } else { "voice.ogg" }),
        None => if is_audio { "audio.bin" } else { "voice.ogg" }.to_string(),
    };
    let file_size = media.get("file_size").and_then(Value::as_u64);
    Some((file_id.to_string(), filename, mime, file_size))
}

pub struct TelegramService {
    owner_user_id: i64,
    owner_chat_id: i64,
    poll_timeout_secs: u64,
    batch_limit: usize,
    max_update_bytes: usize,
    idle_delay_secs: u64,
    backoff_secs: u64,
    clock: Arc<dyn Clock + Send + Sync>,
}

impl TelegramService {
    pub fn new(
        owner_user_id: i64,
        owner_chat_id: i64,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Self {
        Self {
            owner_user_id,
            owner_chat_id,
            poll_timeout_secs: DEFAULT_POLL_TIMEOUT_SECS,
            batch_limit: TELEGRAM_BATCH_LIMIT,
            max_update_bytes: super::DEFAULT_MAX_UPDATE_BYTES,
            idle_delay_secs: 1,
            backoff_secs: 5,
            clock,
        }
    }

    pub fn with_poll_timeout(mut self, secs: u64) -> Self {
        self.poll_timeout_secs = secs;
        self
    }

    /// Clamped to `1..=100`.
    pub fn with_batch_limit(mut self, limit: usize) -> Self {
        self.batch_limit = limit.clamp(1, TELEGRAM_BATCH_LIMIT);
        self
    }

    pub fn with_max_update_bytes(mut self, bytes: usize) -> Self {
        self.max_update_bytes = bytes;
        self
    }

    pub fn with_backoff(mut self, idle_delay_secs: u64, backoff_secs: u64) -> Self {
        self.idle_delay_secs = idle_delay_secs;
        self.backoff_secs = backoff_secs;
        self
    }

    fn classify(&self, update: &Value) -> Verdict {
        if update.get("edited_message").is_some_and(|v| !v.is_null()) {
            return Verdict::Ignore(IgnoreReason::EditedMessage);
        }
        if let Some(cq) = update
            .get("callback_query")
            .filter(|v| v.is_object() && !v.is_null())
        {
            return self.classify_callback(update, cq);
        }
        let Some(msg) = update.get("message").filter(|v| !v.is_null()) else {
            return Verdict::Ignore(IgnoreReason::NoMessage);
        };
        let chat = msg.get("chat");
        let chat_type = chat
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if chat_type != "private" {
            return Verdict::Ignore(IgnoreReason::GroupChat);
        }
        let from_id = msg
            .get("from")
            .and_then(|f| f.get("id"))
            .and_then(Value::as_i64);
        let chat_id = chat.and_then(|c| c.get("id")).and_then(Value::as_i64);
        if from_id != Some(self.owner_user_id) || chat_id != Some(self.owner_chat_id) {
            return Verdict::Reject(RejectionKind::Unauthorized);
        }
        let encoded_len = serde_json::to_vec(update)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if encoded_len > self.max_update_bytes {
            return Verdict::Reject(RejectionKind::Oversized);
        }
        let Some(text) = msg.get("text").and_then(Value::as_str) else {
            if let Some((file_id, filename, mime, file_size)) = voice_attachment(msg) {
                if file_size.is_some_and(|size| size > super::MAX_VOICE_DOWNLOAD_BYTES as u64) {
                    return Verdict::Reject(RejectionKind::Oversized);
                }
                return Verdict::AcceptVoice {
                    file_id,
                    filename,
                    mime,
                };
            }
            if let Some(media) = media_attachment(msg) {
                return match media {
                    Ok(descriptor) => Verdict::AcceptMedia { descriptor },
                    Err(reason) if reason.contains("exceeds") => {
                        Verdict::Reject(RejectionKind::Oversized)
                    }
                    Err(reason) => Verdict::MediaUnsupported { reason },
                };
            }
            return Verdict::Ignore(IgnoreReason::NoText);
        };
        if utf16_len(text) > super::TELEGRAM_MAX_UTF16 {
            return Verdict::Reject(RejectionKind::Oversized);
        }
        Verdict::Accept {
            text: text.to_string(),
            command: parse_command(text),
            approval: parse_approval_command(text),
        }
    }

    fn classify_callback(&self, update: &Value, cq: &Value) -> Verdict {
        let Some(message) = cq.get("message").filter(|v| v.is_object()) else {
            return Verdict::Ignore(IgnoreReason::NoMessage);
        };
        let chat = message.get("chat");
        let chat_type = chat
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if chat_type != "private" {
            return Verdict::Ignore(IgnoreReason::GroupChat);
        }
        let user_id = cq
            .get("from")
            .and_then(|f| f.get("id"))
            .and_then(Value::as_i64);
        let chat_id = chat.and_then(|c| c.get("id")).and_then(Value::as_i64);
        if user_id != Some(self.owner_user_id) || chat_id != Some(self.owner_chat_id) {
            return Verdict::Reject(RejectionKind::Unauthorized);
        }
        let encoded_len = serde_json::to_vec(update)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if encoded_len > self.max_update_bytes {
            return Verdict::Reject(RejectionKind::Oversized);
        }
        let Some(id) = cq
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.len() <= 128)
        else {
            return Verdict::Ignore(IgnoreReason::NoMessage);
        };
        let Some(message_id) = message.get("message_id").and_then(Value::as_i64) else {
            return Verdict::Ignore(IgnoreReason::NoMessage);
        };
        let Some(data) = cq.get("data").and_then(Value::as_str) else {
            return Verdict::Reject(RejectionKind::Oversized);
        };
        if data.len() > MAX_CALLBACK_DATA_BYTES {
            return Verdict::Reject(RejectionKind::Oversized);
        }
        let parsed = parse_callback_data(data);
        Verdict::AcceptCallback {
            query: CallbackQuery {
                id: id.to_string(),
                data: data.to_string(),
                user_id: self.owner_user_id,
                chat_id: self.owner_chat_id,
                message_id,
            },
            parsed,
        }
    }

    /// Fetch one bounded batch, enforce owner/chat rules, persist dedupe
    /// before advancing the offset, dispatch the handler and enqueue replies.
    pub async fn poll_once<A, D, H>(
        &mut self,
        api: &A,
        dedupe: &mut D,
        handler: &mut H,
        outbox: &mut DurableOutbox,
    ) -> Result<PollReport, String>
    where
        A: TelegramApi,
        D: DedupeStore,
        H: TelegramHandler,
    {
        let offset = dedupe.offset().await?;
        let updates = api
            .get_updates(offset, self.poll_timeout_secs, self.batch_limit)
            .await?;
        let mut statuses = Vec::new();
        let mut next_offset = offset;
        let mut replies_enqueued = 0usize;
        let now = self.clock.now_secs();
        for update in updates.into_iter().take(self.batch_limit) {
            let Some(update_id) = update.get("update_id").and_then(Value::as_i64) else {
                continue;
            };
            if dedupe.has_seen(update_id).await? {
                dedupe.set_offset(update_id + 1).await?;
                next_offset = Some(update_id + 1);
                statuses.push(UpdateStatus::Duplicate { update_id });
                continue;
            }
            match self.classify(&update) {
                Verdict::Ignore(reason) => {
                    dedupe.record_seen(update_id).await?;
                    dedupe.set_offset(update_id + 1).await?;
                    next_offset = Some(update_id + 1);
                    statuses.push(UpdateStatus::Ignored { update_id, reason });
                }
                Verdict::Reject(kind) => {
                    dedupe.record_rejection(update_id, kind).await?;
                    dedupe.record_seen(update_id).await?;
                    dedupe.set_offset(update_id + 1).await?;
                    next_offset = Some(update_id + 1);
                    statuses.push(UpdateStatus::Rejected { update_id, kind });
                }
                Verdict::Accept {
                    text,
                    command,
                    approval,
                } => {
                    // Dispatch first: a handler error must leave the update unseen
                    // and the offset unchanged so the next poll retries it. The
                    // dedupe key is persisted only after successful dispatch and
                    // reply enqueue.
                    let replies: Vec<String> = match approval {
                        ApprovalParse::Command(ApprovalCommand::Approve { nonce }) => {
                            handler.on_approve(&nonce).await?.into_iter().collect()
                        }
                        ApprovalParse::Command(ApprovalCommand::Deny { nonce }) => {
                            handler.on_deny(&nonce).await?.into_iter().collect()
                        }
                        ApprovalParse::Invalid { name } => handler
                            .on_invalid_approval(&name)
                            .await?
                            .into_iter()
                            .collect(),
                        ApprovalParse::NotApproval => match &command {
                            Some(cmd) => {
                                handler.on_command(cmd.clone()).await?.into_iter().collect()
                            }
                            None => handler.on_text(&text).await?,
                        },
                    };
                    for reply in replies {
                        for chunk in chunk_text(&reply, super::TELEGRAM_MAX_UTF16) {
                            outbox
                                .enqueue(
                                    self.owner_chat_id,
                                    format!("tg-update:{update_id}"),
                                    chunk,
                                    now,
                                )
                                .map_err(|e| format!("outbox enqueue failed: {e:?}"))?;
                            replies_enqueued += 1;
                        }
                    }
                    dedupe.record_seen(update_id).await?;
                    dedupe.set_offset(update_id + 1).await?;
                    next_offset = Some(update_id + 1);
                    statuses.push(UpdateStatus::Executed { update_id, command });
                }
                Verdict::AcceptVoice {
                    file_id,
                    filename,
                    mime,
                } => {
                    let replies: Vec<String> = match api.get_file(&file_id).await {
                        Ok(result) => {
                            let file_path = result
                                .get("file_path")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if file_path.is_empty()
                                || file_path.contains("..")
                                || file_path.contains(['\n', '\r', ' ', '\t'])
                            {
                                handler
                                    .on_voice_error("invalid file path")
                                    .await?
                                    .into_iter()
                                    .collect()
                            } else {
                                match api
                                    .download_file(&file_path, super::MAX_VOICE_DOWNLOAD_BYTES)
                                    .await
                                {
                                    Ok(audio) if audio.len() <= super::MAX_VOICE_DOWNLOAD_BYTES => {
                                        match handler.on_voice(audio, &filename, &mime).await {
                                            Ok(replies) => replies,
                                            Err(_) => handler
                                                .on_voice_error("processing failed")
                                                .await?
                                                .into_iter()
                                                .collect(),
                                        }
                                    }
                                    Ok(_) => handler
                                        .on_voice_error("too large")
                                        .await?
                                        .into_iter()
                                        .collect(),
                                    Err(_) => handler
                                        .on_voice_error("download failed")
                                        .await?
                                        .into_iter()
                                        .collect(),
                                }
                            }
                        }
                        Err(_) => handler
                            .on_voice_error("getFile failed")
                            .await?
                            .into_iter()
                            .collect(),
                    };
                    for reply in replies {
                        for chunk in chunk_text(&reply, super::TELEGRAM_MAX_UTF16) {
                            outbox
                                .enqueue(
                                    self.owner_chat_id,
                                    format!("tg-update:{update_id}"),
                                    chunk,
                                    now,
                                )
                                .map_err(|e| format!("outbox enqueue failed: {e:?}"))?;
                            replies_enqueued += 1;
                        }
                    }
                    dedupe.record_seen(update_id).await?;
                    dedupe.set_offset(update_id + 1).await?;
                    next_offset = Some(update_id + 1);
                    statuses.push(UpdateStatus::Executed {
                        update_id,
                        command: None,
                    });
                }
                Verdict::AcceptCallback { query, parsed } => {
                    let response = match parsed {
                        CallbackData::Invalid => handler
                            .on_callback_error("invalid payload")
                            .await
                            .unwrap_or_else(|_| CallbackResponse::alert("invalid action")),
                        _ => match handler.on_callback(query.clone()).await {
                            Ok(response) => response,
                            Err(_) => CallbackResponse::alert("action failed"),
                        },
                    };
                    // Always acknowledge the callback so Telegram clients stop
                    // the spinner, even when the action failed closed.
                    let ack = response
                        .ack_text
                        .as_deref()
                        .map(|text| truncate_utf16(text, 200));
                    let _ = api
                        .answer_callback_query(&query.id, ack.as_deref(), response.show_alert)
                        .await;
                    if let Some(edited) = response.edit_message {
                        let _ = api
                            .edit_message_text(query.chat_id, query.message_id, &edited)
                            .await;
                    }
                    if let Some(reply) = response.reply {
                        for chunk in chunk_text(&reply, super::TELEGRAM_MAX_UTF16) {
                            outbox
                                .enqueue(
                                    self.owner_chat_id,
                                    format!("tg-update:{update_id}"),
                                    chunk,
                                    now,
                                )
                                .map_err(|e| format!("outbox enqueue failed: {e:?}"))?;
                            replies_enqueued += 1;
                        }
                    }
                    dedupe.record_seen(update_id).await?;
                    dedupe.set_offset(update_id + 1).await?;
                    next_offset = Some(update_id + 1);
                    statuses.push(UpdateStatus::Executed {
                        update_id,
                        command: None,
                    });
                }
                Verdict::MediaUnsupported { reason } => {
                    let replies: Vec<String> =
                        handler.on_media_error(reason).await?.into_iter().collect();
                    for reply in replies {
                        for chunk in chunk_text(&reply, super::TELEGRAM_MAX_UTF16) {
                            outbox
                                .enqueue(
                                    self.owner_chat_id,
                                    format!("tg-update:{update_id}"),
                                    chunk,
                                    now,
                                )
                                .map_err(|e| format!("outbox enqueue failed: {e:?}"))?;
                            replies_enqueued += 1;
                        }
                    }
                    dedupe.record_seen(update_id).await?;
                    dedupe.set_offset(update_id + 1).await?;
                    next_offset = Some(update_id + 1);
                    statuses.push(UpdateStatus::Executed {
                        update_id,
                        command: None,
                    });
                }
                Verdict::AcceptMedia { descriptor } => {
                    let replies: Vec<String> = match api.get_file(&descriptor.file_id).await {
                        Ok(result) => {
                            let file_path = result
                                .get("file_path")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if file_path.is_empty()
                                || file_path.contains("..")
                                || file_path.contains(['\n', '\r', ' ', '\t'])
                            {
                                handler
                                    .on_media_error("invalid file path")
                                    .await?
                                    .into_iter()
                                    .collect()
                            } else {
                                match api
                                    .download_file(&file_path, MAX_MEDIA_DOWNLOAD_BYTES)
                                    .await
                                {
                                    Ok(bytes)
                                        if !bytes.is_empty()
                                            && bytes.len() <= MAX_MEDIA_DOWNLOAD_BYTES =>
                                    {
                                        let attachment = MediaAttachment {
                                            kind: descriptor.kind,
                                            bytes,
                                            filename: descriptor.filename.clone(),
                                            mime: descriptor.mime.clone(),
                                            caption: descriptor.caption.clone(),
                                            reply_to_text: descriptor.reply_to_text.clone(),
                                        };
                                        match handler.on_media(attachment).await {
                                            Ok(replies) => replies,
                                            Err(_) => handler
                                                .on_media_error("processing failed")
                                                .await?
                                                .into_iter()
                                                .collect(),
                                        }
                                    }
                                    Ok(_) => handler
                                        .on_media_error("too large or empty")
                                        .await?
                                        .into_iter()
                                        .collect(),
                                    Err(_) => handler
                                        .on_media_error("download failed")
                                        .await?
                                        .into_iter()
                                        .collect(),
                                }
                            }
                        }
                        Err(_) => handler
                            .on_media_error("getFile failed")
                            .await?
                            .into_iter()
                            .collect(),
                    };
                    for reply in replies {
                        for chunk in chunk_text(&reply, super::TELEGRAM_MAX_UTF16) {
                            outbox
                                .enqueue(
                                    self.owner_chat_id,
                                    format!("tg-update:{update_id}"),
                                    chunk,
                                    now,
                                )
                                .map_err(|e| format!("outbox enqueue failed: {e:?}"))?;
                            replies_enqueued += 1;
                        }
                    }
                    dedupe.record_seen(update_id).await?;
                    dedupe.set_offset(update_id + 1).await?;
                    next_offset = Some(update_id + 1);
                    statuses.push(UpdateStatus::Executed {
                        update_id,
                        command: None,
                    });
                }
            }
        }
        Ok(PollReport {
            statuses,
            next_offset,
            replies_enqueued,
        })
    }

    /// Send due outbox messages once. Failures honor Retry-After (429).
    pub async fn deliver_due<A: TelegramApi>(
        &mut self,
        api: &A,
        outbox: &mut DurableOutbox,
    ) -> Result<DeliveryReport, String> {
        let now = self.clock.now_secs();
        let due: Vec<DurableRecord> = outbox.due(now).into_iter().cloned().collect();
        let mut report = DeliveryReport {
            attempted: 0,
            delivered: 0,
            failed: 0,
        };
        for rec in due {
            if rec.attempts >= outbox.max_attempts() {
                continue;
            }
            report.attempted += 1;
            match api.send_message(rec.chat_id, &rec.text).await {
                Ok(_) => {
                    outbox
                        .mark_delivered(&rec.message_id)
                        .map_err(|e| format!("outbox mark failed: {e:?}"))?;
                    report.delivered += 1;
                }
                Err(err) => {
                    let retry_after = parse_retry_after(&err);
                    outbox
                        .mark_retry(&rec.message_id, rec.attempts + 1, now, retry_after)
                        .map_err(|e| format!("outbox retry failed: {e:?}"))?;
                    report.failed += 1;
                }
            }
        }
        Ok(report)
    }

    async fn sleep_or_stop(secs: u64, stop: &mut StopToken) {
        select! {
            _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
            _ = stop.stopped() => {}
        }
    }

    /// Long-poll until `stop` is signalled. Empty polls sleep briefly; 429
    /// failures sleep for Retry-After when present.
    pub async fn run<A, D, H>(
        &mut self,
        api: &A,
        dedupe: &mut D,
        handler: &mut H,
        outbox: &mut DurableOutbox,
        mut stop: StopToken,
    ) -> Result<(), String>
    where
        A: TelegramApi + Sync,
        D: DedupeStore + Send,
        H: TelegramHandler + Send,
    {
        while !stop.is_stopped() {
            match self.poll_once(api, dedupe, handler, outbox).await {
                Ok(report) => {
                    let _ = self.deliver_due(api, outbox).await;
                    if report.statuses.is_empty() && !stop.is_stopped() {
                        Self::sleep_or_stop(self.idle_delay_secs, &mut stop).await;
                    }
                }
                Err(err) => {
                    if stop.is_stopped() {
                        break;
                    }
                    let delay = parse_retry_after(&err).unwrap_or(self.backoff_secs);
                    Self::sleep_or_stop(delay, &mut stop).await;
                }
            }
        }
        Ok(())
    }
}
