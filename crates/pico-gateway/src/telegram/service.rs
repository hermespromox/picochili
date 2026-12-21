//! Async long-poll Telegram service built on the pure parsing/chunking logic.

use super::api::{DedupeStore, TelegramApi, TelegramHandler};
use super::{
    chunk_text, parse_approval_command, parse_command, utf16_len, ApprovalCommand, ApprovalParse,
    Command, IgnoreReason, RejectionKind, UpdateStatus,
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
        let Some(text) = msg.get("text").and_then(Value::as_str) else {
            return Verdict::Ignore(IgnoreReason::NoText);
        };
        let encoded_len = serde_json::to_vec(update)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if utf16_len(text) > super::TELEGRAM_MAX_UTF16 || encoded_len > self.max_update_bytes {
            return Verdict::Reject(RejectionKind::Oversized);
        }
        Verdict::Accept {
            text: text.to_string(),
            command: parse_command(text),
            approval: parse_approval_command(text),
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
                    // Dedupe key is durable before the offset moves forward.
                    dedupe.record_seen(update_id).await?;
                    dedupe.set_offset(update_id + 1).await?;
                    next_offset = Some(update_id + 1);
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
                    statuses.push(UpdateStatus::Executed { update_id, command });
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
