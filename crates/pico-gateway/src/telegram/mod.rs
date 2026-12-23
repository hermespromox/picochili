//! Telegram update processing: owner authentication, dedupe persistence,
//! terminal rejection without text retention, and command extraction.

pub mod activity;
pub mod api;
pub mod callbacks;
pub mod chunk;
pub mod command;
pub mod format;
pub mod progress;
pub mod queue;
pub mod service;

pub use api::{
    CallbackQuery, CallbackResponse, DedupeStore, MediaAttachment, MediaKind, TelegramApi,
    TelegramHandler,
};
pub use callbacks::{
    CallbackAction, CallbackBinding, CallbackError, PendingCallbacks, ResolvedCallback,
    CALLBACK_TTL_SECS, MAX_PENDING_CALLBACKS,
};
pub use chunk::{chunk_text, utf16_len, TELEGRAM_MAX_UTF16};
pub use command::{
    approve_callback_data, clarification_callback_data, deny_callback_data, find_spec, help_text,
    menu_entries, parse_approval_command, parse_callback_data, parse_command, AgentsCommand,
    ApprovalCommand, ApprovalParse, CallbackData, Command, CommandCapability, CommandFeatures,
    CommandHandler, CommandSpec, GoalAction, QueueCommand, TaskAction, CALLBACK_ID_LEN, COMMANDS,
    LEGACY_HELP_PREFIX, MAX_AGENTS_STEER_BYTES, MAX_AGENT_RUN_ID_BYTES, MAX_APPROVAL_NONCE_BYTES,
    MAX_CALLBACK_DATA_BYTES, MAX_COMMAND_ARGUMENT_BYTES,
};
pub use format::{bold_html, escape_html, escape_markdown_v2, safe_plain_chunks, truncate_utf16};
pub use progress::{
    progress_loop, ProgressEvent, ProgressHandle, ProgressOutcome, ProgressSettings,
    ProgressVerbosity, DEFAULT_EDIT_INTERVAL, DEFAULT_FINALIZE_TIMEOUT, MAX_PROGRESS_BODY_UTF16,
    MAX_TOOL_SUMMARY_LINES,
};
pub use queue::{
    PromptQueue, QueueError, QueuedPrompt, MAX_QUEUED_PROMPT_BYTES, MAX_QUEUE_CAPACITY,
};
pub use service::{DeliveryReport, PollReport, TelegramService};

use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_UPDATE_BYTES: usize = 16 * 1024;
/// Maximum inbound Telegram voice/audio download accepted by the service.
pub const MAX_VOICE_DOWNLOAD_BYTES: usize = 10 * 1024 * 1024;
/// Maximum inbound Telegram photo/document download accepted by the service.
pub const MAX_MEDIA_DOWNLOAD_BYTES: usize = 5 * 1024 * 1024;
/// Maximum bytes of reply-to context carried into a media prompt.
pub const MAX_REPLY_CONTEXT_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatKind {
    Private,
    Group,
    Supergroup,
    Channel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chat {
    pub id: i64,
    pub kind: ChatKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub message_id: i64,
    pub chat: Chat,
    pub from: Option<User>,
    pub date: u64,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawUpdate {
    pub update_id: i64,
    pub message: Option<Message>,
    pub edited_message: Option<Message>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionKind {
    Unauthorized,
    Oversized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    EditedMessage,
    GroupChat,
    NoMessage,
    NoText,
}

/// Persistence callbacks. Accepted and dedupe records must be durable before
/// the getUpdates offset advances. Rejections carry no message text.
pub trait UpdateStore {
    fn has_dedupe_key(&self, key: &str) -> bool;
    fn persist_accepted(&mut self, update_id: i64, text: &str) -> Result<(), StoreError>;
    fn persist_dedupe_key(&mut self, key: &str) -> Result<(), StoreError>;
    fn advance_offset(&mut self, next_offset: i64) -> Result<(), StoreError>;
    fn record_rejection(&mut self, update_id: i64, kind: RejectionKind) -> Result<(), StoreError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    Unavailable,
}

/// Called once per accepted owner message, after durable persistence.
pub trait UpdateHandler {
    fn handle_message(&mut self, update_id: i64, command: Option<Command>, text: &str);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    Executed {
        update_id: i64,
        command: Option<Command>,
    },
    Duplicate {
        update_id: i64,
    },
    Rejected {
        update_id: i64,
        kind: RejectionKind,
    },
    Ignored {
        update_id: i64,
        reason: IgnoreReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchOutcome {
    pub statuses: Vec<UpdateStatus>,
    pub next_offset: Option<i64>,
}

pub struct TelegramProcessor {
    owner_user_id: i64,
    owner_chat_id: i64,
    max_text_utf16: usize,
    max_update_bytes: usize,
}

impl TelegramProcessor {
    pub fn new(owner_user_id: i64, owner_chat_id: i64) -> Self {
        Self {
            owner_user_id,
            owner_chat_id,
            max_text_utf16: TELEGRAM_MAX_UTF16,
            max_update_bytes: DEFAULT_MAX_UPDATE_BYTES,
        }
    }

    pub fn with_max_update_bytes(mut self, bytes: usize) -> Self {
        self.max_update_bytes = bytes;
        self
    }

    fn dedupe_key(update_id: i64) -> String {
        format!("tg-update:{update_id}")
    }

    /// Process a bounded batch in update order. Persists accept/dedupe/reject
    /// records before advancing the offset for each update.
    pub fn process_batch(
        &mut self,
        updates: Vec<RawUpdate>,
        store: &mut dyn UpdateStore,
        handler: &mut dyn UpdateHandler,
    ) -> Result<BatchOutcome, StoreError> {
        let mut statuses = Vec::with_capacity(updates.len());
        let mut next_offset = None;
        for update in updates {
            let id = update.update_id;
            let key = Self::dedupe_key(id);
            if store.has_dedupe_key(&key) {
                store.advance_offset(id + 1)?;
                next_offset = Some(id + 1);
                statuses.push(UpdateStatus::Duplicate { update_id: id });
                continue;
            }

            let classified = self.classify(&update)?;
            match classified {
                Classification::Rejected(kind) => {
                    store.record_rejection(id, kind)?;
                    store.persist_dedupe_key(&key)?;
                    store.advance_offset(id + 1)?;
                    next_offset = Some(id + 1);
                    statuses.push(UpdateStatus::Rejected {
                        update_id: id,
                        kind,
                    });
                }
                Classification::Ignored(reason) => {
                    store.persist_dedupe_key(&key)?;
                    store.advance_offset(id + 1)?;
                    next_offset = Some(id + 1);
                    statuses.push(UpdateStatus::Ignored {
                        update_id: id,
                        reason,
                    });
                }
                Classification::Accepted { text, command } => {
                    store.persist_accepted(id, &text)?;
                    store.persist_dedupe_key(&key)?;
                    store.advance_offset(id + 1)?;
                    next_offset = Some(id + 1);
                    handler.handle_message(id, command.clone(), &text);
                    statuses.push(UpdateStatus::Executed {
                        update_id: id,
                        command,
                    });
                }
            }
        }
        Ok(BatchOutcome {
            statuses,
            next_offset,
        })
    }

    fn classify(&self, update: &RawUpdate) -> Result<Classification, StoreError> {
        if update.edited_message.is_some() {
            return Ok(Classification::Ignored(IgnoreReason::EditedMessage));
        }
        let msg = match &update.message {
            Some(m) => m,
            None => return Ok(Classification::Ignored(IgnoreReason::NoMessage)),
        };
        if msg.chat.kind != ChatKind::Private {
            return Ok(Classification::Ignored(IgnoreReason::GroupChat));
        }
        let sender_ok = msg.from.as_ref().map(|u| u.id) == Some(self.owner_user_id);
        let chat_ok = msg.chat.id == self.owner_chat_id;
        if !(sender_ok && chat_ok) {
            // Terminal rejection before reading state; text is never stored.
            return Ok(Classification::Rejected(RejectionKind::Unauthorized));
        }
        let text = match &msg.text {
            Some(t) => t,
            None => return Ok(Classification::Ignored(IgnoreReason::NoText)),
        };
        if utf16_len(text) > self.max_text_utf16 {
            return Ok(Classification::Rejected(RejectionKind::Oversized));
        }
        let encoded = serde_json::to_vec(update).map_err(|_| StoreError::Unavailable)?;
        if encoded.len() > self.max_update_bytes {
            return Ok(Classification::Rejected(RejectionKind::Oversized));
        }
        Ok(Classification::Accepted {
            text: text.clone(),
            command: parse_command(text),
        })
    }
}

enum Classification {
    Accepted {
        text: String,
        command: Option<Command>,
    },
    Rejected(RejectionKind),
    Ignored(IgnoreReason),
}
