//! Command parser for the private owner chat.

/// Longest accepted nonce in `/approve <nonce>` / `/deny <nonce>`.
pub const MAX_APPROVAL_NONCE_BYTES: usize = 128;
/// Longest accepted child agent run id in `/agents` commands.
pub const MAX_AGENT_RUN_ID_BYTES: usize = 64;
/// Longest accepted steering message in `/agents steer <id> <message>`.
pub const MAX_AGENTS_STEER_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    Cancel,
    New,
    Resume {
        session: Option<String>,
    },
    /// `/verbose [off|summary|tools]` — query or set streaming verbosity.
    Verbose {
        mode: Option<String>,
    },
    /// `/streaming [on|off]` — query or toggle live progress edits.
    Streaming {
        mode: Option<String>,
    },
    Help,
    Agents(AgentsCommand),
    Unknown(String),
}

/// `/agents` subcommands for live child agent supervision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentsCommand {
    List {
        offset: usize,
    },
    Show {
        id: String,
    },
    Stop {
        id: String,
    },
    Steer {
        id: String,
        message: String,
    },
    Resume {
        id: String,
    },
    Help,
    /// Invalid usage keeps only a static reason, never raw oversized text.
    Invalid {
        reason: String,
    },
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

fn valid_agent_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_AGENT_RUN_ID_BYTES
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_agents_command(rest: &str) -> AgentsCommand {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return AgentsCommand::List { offset: 0 };
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let action = parts.next().unwrap_or_default().to_ascii_lowercase();
    let remainder = parts.next().unwrap_or("").trim();
    match action.as_str() {
        "list" => {
            if remainder.is_empty() {
                AgentsCommand::List { offset: 0 }
            } else if remainder.split_whitespace().count() == 1 {
                match remainder.parse::<usize>() {
                    Ok(offset) if offset <= 10_000 => AgentsCommand::List { offset },
                    _ => AgentsCommand::Invalid {
                        reason: "usage: /agents list [offset]".to_string(),
                    },
                }
            } else {
                AgentsCommand::Invalid {
                    reason: "usage: /agents list [offset]".to_string(),
                }
            }
        }
        "show" | "stop" | "resume" => {
            let mut tokens = remainder.split_whitespace();
            let Some(id) = tokens.next() else {
                return AgentsCommand::Invalid {
                    reason: format!("usage: /agents {action} <run-id>"),
                };
            };
            if tokens.next().is_some() || !valid_agent_run_id(id) {
                return AgentsCommand::Invalid {
                    reason: format!("usage: /agents {action} <run-id>"),
                };
            }
            match action.as_str() {
                "show" => AgentsCommand::Show { id: id.to_string() },
                "stop" => AgentsCommand::Stop { id: id.to_string() },
                _ => AgentsCommand::Resume { id: id.to_string() },
            }
        }
        "steer" => {
            let mut tokens = remainder.splitn(2, char::is_whitespace);
            let id = tokens.next().unwrap_or("");
            let message = tokens.next().unwrap_or("").trim();
            if !valid_agent_run_id(id) || message.is_empty() {
                return AgentsCommand::Invalid {
                    reason: "usage: /agents steer <run-id> <message>".to_string(),
                };
            }
            if message.len() > MAX_AGENTS_STEER_BYTES {
                return AgentsCommand::Invalid {
                    reason: format!("steer message exceeds {MAX_AGENTS_STEER_BYTES} bytes"),
                };
            }
            AgentsCommand::Steer {
                id: id.to_string(),
                message: message.to_string(),
            }
        }
        "help" => AgentsCommand::Help,
        _ => AgentsCommand::Invalid {
            reason: "usage: /agents [list|show ID|stop ID|steer ID ...|resume ID]".to_string(),
        },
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
        "agents" => Command::Agents(parse_agents_command(rest)),
        "help" => Command::Help,
        _ => Command::Unknown(name),
    };
    Some(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_agents_list_show_stop_steer_resume_and_help() {
        assert_eq!(
            parse_command("/agents"),
            Some(Command::Agents(AgentsCommand::List { offset: 0 }))
        );
        assert_eq!(
            parse_command("/agents@mybot list"),
            Some(Command::Agents(AgentsCommand::List { offset: 0 }))
        );
        assert_eq!(
            parse_command("/agents list 20"),
            Some(Command::Agents(AgentsCommand::List { offset: 20 }))
        );
        assert_eq!(
            parse_command("/agents show run-1-abc"),
            Some(Command::Agents(AgentsCommand::Show {
                id: "run-1-abc".to_string()
            }))
        );
        assert_eq!(
            parse_command("/agents stop run-1-abc"),
            Some(Command::Agents(AgentsCommand::Stop {
                id: "run-1-abc".to_string()
            }))
        );
        assert_eq!(
            parse_command("/agents resume run-1-abc"),
            Some(Command::Agents(AgentsCommand::Resume {
                id: "run-1-abc".to_string()
            }))
        );
        assert_eq!(
            parse_command("/agents steer run-1-abc focus on the docs"),
            Some(Command::Agents(AgentsCommand::Steer {
                id: "run-1-abc".to_string(),
                message: "focus on the docs".to_string()
            }))
        );
        assert_eq!(
            parse_command("/agents help"),
            Some(Command::Agents(AgentsCommand::Help))
        );
    }

    #[test]
    fn parse_agents_rejects_bad_usage_without_echoing_raw_text() {
        for bad in [
            "/agents show",
            "/agents show ../escape",
            "/agents show a b",
            "/agents stop bad/id",
            "/agents steer run-1",
            "/agents steer run-1    ",
            "/agents list nope",
            "/agents bogus secret-token-value",
        ] {
            match parse_command(bad).unwrap() {
                Command::Agents(AgentsCommand::Invalid { reason }) => {
                    assert!(!reason.contains("secret-token-value"), "{reason}");
                    assert!(!reason.contains("../escape"), "{reason}");
                }
                other => panic!("{bad:?} parsed as {other:?}"),
            }
        }
        let long = format!(
            "/agents steer run-1 {}",
            "x".repeat(MAX_AGENTS_STEER_BYTES + 1)
        );
        match parse_command(&long).unwrap() {
            Command::Agents(AgentsCommand::Invalid { reason }) => {
                assert!(reason.contains("exceeds"), "{reason}");
                assert!(reason.len() < 128, "{}", reason.len());
            }
            other => panic!("long steer parsed as {other:?}"),
        }
    }
}
