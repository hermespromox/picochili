//! Command parser for the private owner chat.

/// Longest accepted nonce in `/approve <nonce>` / `/deny <nonce>`.
pub const MAX_APPROVAL_NONCE_BYTES: usize = 128;
/// Telegram Bot API limit for `callback_data` (bytes).
pub const MAX_CALLBACK_DATA_BYTES: usize = 64;
/// Length of opaque callback ids in `callback_data` payloads.
pub const CALLBACK_ID_LEN: usize = 16;

/// Parsed inline-keyboard callback payload.
///
/// Wire format (ASCII, <= 64 bytes):
/// * `ap:<id>` — approve the bound action
/// * `dn:<id>` — deny the bound action
/// * `cl:<id>:<n>` — choose clarification option `n`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackData {
    Approve { id: String },
    Deny { id: String },
    Clarification { id: String, choice: usize },
    Invalid,
}

fn valid_callback_id(id: &str) -> bool {
    id.len() == CALLBACK_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Build approve callback payload for an opaque binding id.
pub fn approve_callback_data(id: &str) -> String {
    format!("ap:{id}")
}

/// Build deny callback payload for an opaque binding id.
pub fn deny_callback_data(id: &str) -> String {
    format!("dn:{id}")
}

/// Build a clarification choice callback payload.
pub fn clarification_callback_data(id: &str, choice: usize) -> String {
    format!("cl:{id}:{choice}")
}

/// Parse `callback_data` from an inline keyboard. Anything malformed or longer
/// than [`MAX_CALLBACK_DATA_BYTES`] is [`CallbackData::Invalid`].
pub fn parse_callback_data(data: &str) -> CallbackData {
    if data.is_empty() || data.len() > MAX_CALLBACK_DATA_BYTES {
        return CallbackData::Invalid;
    }
    let mut parts = data.split(':');
    let kind = parts.next().unwrap_or_default();
    match kind {
        "ap" | "dn" => {
            let Some(id) = parts.next() else {
                return CallbackData::Invalid;
            };
            if parts.next().is_some() || !valid_callback_id(id) {
                return CallbackData::Invalid;
            }
            if kind == "ap" {
                CallbackData::Approve { id: id.to_string() }
            } else {
                CallbackData::Deny { id: id.to_string() }
            }
        }
        "cl" => {
            let Some(id) = parts.next() else {
                return CallbackData::Invalid;
            };
            let Some(choice_raw) = parts.next() else {
                return CallbackData::Invalid;
            };
            if parts.next().is_some()
                || !valid_callback_id(id)
                || choice_raw.is_empty()
                || choice_raw.len() > 3
                || !choice_raw.bytes().all(|b| b.is_ascii_digit())
            {
                return CallbackData::Invalid;
            }
            match choice_raw.parse::<usize>() {
                Ok(choice) if choice < 100 => CallbackData::Clarification {
                    id: id.to_string(),
                    choice,
                },
                _ => CallbackData::Invalid,
            }
        }
        _ => CallbackData::Invalid,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    Cancel,
    New,
    Resume {
        session: Option<String>,
    },
    Help,
    /// `/voice` query, or `/voice on|off|auto`.
    Voice {
        arg: Option<String>,
    },
    /// `/send <workspace-relative path>`.
    Send {
        path: Option<String>,
    },
    Unknown(String),
}

/// Approval command recognized in owner chat alongside regular commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalCommand {
    Approve { nonce: String },
    Deny { nonce: String },
}

/// Result of recognizing an approval command. Invalid commands retain only
/// the command name, never the oversized/malformed nonce text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalParse {
    NotApproval,
    Command(ApprovalCommand),
    Invalid { name: String },
}

/// Parse `/approve <nonce>` or `/deny <nonce>` (with optional `@botname`).
///
/// The nonce must be a single token of at most [`MAX_APPROVAL_NONCE_BYTES`]
/// ASCII alphanumeric/`-`/`_` characters. Missing, extra, or too-long nonces
/// yield [`ApprovalParse::Invalid`] without retaining the argument.
pub fn parse_approval_command(text: &str) -> ApprovalParse {
    let trimmed = text.trim_start();
    let Some(first) = trimmed.split_whitespace().next() else {
        return ApprovalParse::NotApproval;
    };
    if !first.starts_with('/') || first.len() < 2 {
        return ApprovalParse::NotApproval;
    }
    let name = first[1..]
        .split('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name != "approve" && name != "deny" {
        return ApprovalParse::NotApproval;
    }
    let rest = trimmed[first.len()..].trim();
    let valid = !rest.is_empty()
        && rest.len() <= MAX_APPROVAL_NONCE_BYTES
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return ApprovalParse::Invalid { name };
    }
    if name == "approve" {
        ApprovalParse::Command(ApprovalCommand::Approve {
            nonce: rest.to_string(),
        })
    } else {
        ApprovalParse::Command(ApprovalCommand::Deny {
            nonce: rest.to_string(),
        })
    }
}

/// Parse a message that starts with a Telegram command.
///
/// Supports `/cmd` and `/cmd@botname`; returns `None` for plain text.
pub fn parse_command(text: &str) -> Option<Command> {
    let trimmed = text.trim_start();
    let first = trimmed.split_whitespace().next()?;
    if !first.starts_with('/') || first.len() < 2 {
        return None;
    }
    let name = first[1..]
        .split('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let rest = trimmed[first.len()..].trim();
    let cmd = match name.as_str() {
        "status" => Command::Status,
        "cancel" => Command::Cancel,
        "new" => Command::New,
        "resume" => Command::Resume {
            session: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        "help" => Command::Help,
        "voice" => Command::Voice {
            arg: if rest.is_empty() {
                None
            } else if rest.len() <= 16 {
                Some(rest.to_ascii_lowercase())
            } else {
                Some("invalid".to_string())
            },
        },
        "send" => Command::Send {
            path: if rest.is_empty() || rest.len() > 512 {
                None
            } else {
                Some(rest.to_string())
            },
        },
        _ => Command::Unknown(name),
    };
    Some(cmd)
}
