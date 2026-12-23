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
    /// `/verbose [off|summary|tools]` — query or set streaming verbosity.
    Verbose {
        mode: Option<String>,
    },
    /// `/streaming [on|off]` — query or toggle live progress edits.
    Streaming {
        mode: Option<String>,
    },
    Help,
    Background {
        prompt: String,
    },
    Btw {
        question: String,
    },
    Task {
        action: TaskAction,
    },
    Goal {
        action: GoalAction,
    },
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

/// Actions for `/goal ...` standing goal lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalAction {
    Set {
        objective: String,
        criteria: Vec<String>,
    },
    Status,
    Pause,
    Resume,
    Clear,
}

/// Actions for `/task ...` background task management.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskAction {
    Status { id: Option<String> },
    Stop { id: String },
    Resume { id: String },
}

/// Maximum byte length retained for `/background` and `/btw` arguments.
pub const MAX_COMMAND_ARGUMENT_BYTES: usize = 1024;

fn bound_argument(rest: &str) -> String {
    if rest.len() <= MAX_COMMAND_ARGUMENT_BYTES {
        return rest.to_string();
    }
    let mut end = MAX_COMMAND_ARGUMENT_BYTES;
    while end > 0 && !rest.is_char_boundary(end) {
        end -= 1;
    }
    rest[..end].to_string()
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
                Some(bound_argument(rest))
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
        "background" => Command::Background {
            prompt: bound_argument(rest),
        },
        "btw" => Command::Btw {
            question: bound_argument(rest),
        },
        "task" => {
            let mut parts = rest.split_whitespace();
            let action = match parts.next().map(str::to_ascii_lowercase).as_deref() {
                None | Some("status") => {
                    let id = parts.next().filter(|s| !s.is_empty()).map(str::to_string);
                    if parts.next().is_some() {
                        Command::Unknown("task".to_string())
                    } else {
                        return Some(Command::Task {
                            action: TaskAction::Status { id },
                        });
                    }
                }
                Some("stop") => match (parts.next(), parts.next()) {
                    (Some(id), None) if !id.is_empty() => {
                        return Some(Command::Task {
                            action: TaskAction::Stop { id: id.to_string() },
                        });
                    }
                    _ => Command::Unknown("task".to_string()),
                },
                Some("resume") => match (parts.next(), parts.next()) {
                    (Some(id), None) if !id.is_empty() => {
                        return Some(Command::Task {
                            action: TaskAction::Resume { id: id.to_string() },
                        });
                    }
                    _ => Command::Unknown("task".to_string()),
                },
                Some(_) => Command::Unknown("task".to_string()),
            };
            action
        }
        "goal" => {
            let rest = bound_argument(rest);
            let mut parts = rest.splitn(2, char::is_whitespace);
            let sub = parts.next().unwrap_or("").to_ascii_lowercase();
            let args = parts.next().unwrap_or("").trim();
            match sub.as_str() {
                "" | "status" if args.is_empty() => {
                    return Some(Command::Goal {
                        action: GoalAction::Status,
                    });
                }
                "pause" if args.is_empty() => {
                    return Some(Command::Goal {
                        action: GoalAction::Pause,
                    });
                }
                "resume" if args.is_empty() => {
                    return Some(Command::Goal {
                        action: GoalAction::Resume,
                    });
                }
                "clear" if args.is_empty() => {
                    return Some(Command::Goal {
                        action: GoalAction::Clear,
                    });
                }
                "set" => {
                    let mut chunks = args.split('|');
                    let objective = chunks.next().unwrap_or("").trim();
                    let criteria: Vec<String> = chunks
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                        .collect();
                    if objective.is_empty() || criteria.is_empty() {
                        Command::Unknown("goal".to_string())
                    } else {
                        return Some(Command::Goal {
                            action: GoalAction::Set {
                                objective: objective.to_string(),
                                criteria,
                            },
                        });
                    }
                }
                _ => Command::Unknown("goal".to_string()),
            }
        }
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
