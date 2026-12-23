//! Command parser for the private owner chat.

/// Longest accepted nonce in `/approve <nonce>` / `/deny <nonce>`.
pub const MAX_APPROVAL_NONCE_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    Cancel,
    New,
    Resume {
        session: Option<String>,
    },
    Help,
    /// `/cron list|add|update|pause|resume|run|remove ...` (raw argument text).
    Cron {
        args: String,
    },
    /// `/tasks [board|show|run|block|unblock|approve|deny ...]` (raw text).
    Tasks {
        args: String,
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
        "cron" => Command::Cron {
            args: rest.to_string(),
        },
        "tasks" => Command::Tasks {
            args: rest.to_string(),
        },
        _ => Command::Unknown(name),
    };
    Some(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cron_and_tasks_commands_with_arguments() {
        assert_eq!(
            parse_command("/cron list"),
            Some(Command::Cron {
                args: "list".to_string()
            })
        );
        assert_eq!(
            parse_command("/cron@bot add --every 60 --prompt hello world"),
            Some(Command::Cron {
                args: "add --every 60 --prompt hello world".to_string()
            })
        );
        assert_eq!(
            parse_command("/tasks board 2"),
            Some(Command::Tasks {
                args: "board 2".to_string()
            })
        );
        assert_eq!(
            parse_command("/tasks"),
            Some(Command::Tasks {
                args: String::new()
            })
        );
    }
}
