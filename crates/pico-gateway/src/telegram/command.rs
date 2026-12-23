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
    Update,
    /// `/verbose [off|summary|tools]` — query or set streaming verbosity.
    Verbose {
        mode: Option<String>,
    },
    /// `/streaming [on|off]` — query or toggle live progress edits.
    Streaming {
        mode: Option<String>,
    },
    Help,
    Compact,
    Memory {
        args: String,
    },
    Skills {
        args: String,
    },
    ToolsList,
    ToolsShow {
        name: String,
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
        "verbose" => Command::Verbose {
            mode: if rest.is_empty() {
                None
            } else {
                Some(rest.to_ascii_lowercase())
            },
        },
        "streaming" => Command::Streaming {
            mode: if rest.is_empty() {
                None
            } else {
                Some(rest.to_ascii_lowercase())
            },
        },
        "update" => Command::Update,
        "help" => Command::Help,
        "compact" => Command::Compact,
        "memory" => Command::Memory {
            args: rest.to_string(),
        },
        "skills" => Command::Skills {
            args: rest.to_string(),
        },
        "tools" => parse_tools_command(rest),
        _ => Command::Unknown(name),
    };
    Some(cmd)
}

/// Parse `/tools`, `/tools list` or `/tools show <name>`.
fn parse_tools_command(rest: &str) -> Command {
    let mut parts = rest.split_whitespace();
    match parts.next() {
        None => Command::ToolsList,
        Some("list") if parts.next().is_none() => Command::ToolsList,
        Some("show") => {
            let Some(name) = parts.next() else {
                return Command::Unknown("tools".to_string());
            };
            if parts.next().is_some()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Command::Unknown("tools".to_string());
            }
            Command::ToolsShow {
                name: name.to_string(),
            }
        }
        Some(_) => Command::Unknown("tools".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_commands_parse_list_and_show() {
        assert_eq!(parse_command("/tools"), Some(Command::ToolsList));
        assert_eq!(parse_command("/tools list"), Some(Command::ToolsList));
        assert_eq!(
            parse_command("/tools@bot show read_file"),
            Some(Command::ToolsShow {
                name: "read_file".to_string()
            })
        );
        assert_eq!(
            parse_command("/tools show ../bad"),
            Some(Command::Unknown("tools".to_string()))
        );
        assert_eq!(
            parse_command("/tools show a b"),
            Some(Command::Unknown("tools".to_string()))
        );
        assert_eq!(
            parse_command("/tools bogus"),
            Some(Command::Unknown("tools".to_string()))
        );
    }
}
