//! Command parser for the private owner chat.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    Cancel,
    New,
    Resume { session: Option<String> },
    Help,
    Unknown(String),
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
        .splitn(2, '@')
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
        _ => Command::Unknown(name),
    };
    Some(cmd)
}
