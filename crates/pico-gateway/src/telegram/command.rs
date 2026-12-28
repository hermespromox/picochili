//! Typed Telegram command registry and parser for the private owner chat.
//!
//! The registry is the single source of truth for command names, aliases,
//! argument usage, compact help text and the bot menu published through
//! `setMyCommands`. Every entry is static metadata; handlers are bound in the
//! daemon/channel layers and help is generated lazily (never a plugin runtime).

/// Longest accepted nonce in `/approve <nonce>` / `/deny <nonce>`.
pub const MAX_APPROVAL_NONCE_BYTES: usize = 128;
/// Longest accepted child agent run id in `/agents` commands.
pub const MAX_AGENT_RUN_ID_BYTES: usize = 64;
/// Longest accepted steering message in `/agents steer <id> <message>`.
pub const MAX_AGENTS_STEER_BYTES: usize = 2048;
/// Longest accepted command name retained in [`Command::Unknown`].
pub const MAX_COMMAND_NAME_CHARS: usize = 32;
/// Longest help topic accepted in `/help <topic>`.
pub const MAX_HELP_TOPIC_CHARS: usize = 32;
/// Legacy help prefix preserved for existing clients and tests.
pub const LEGACY_HELP_PREFIX: &str = "PicoChili commands: /status /cancel /new /resume [id] /help";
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
    Start,
    Status,
    Cancel,
    New,
    Reset,
    Resume {
        session: Option<String>,
    },
    /// `/update [apply|check]` — check for a release, or apply it explicitly.
    Update {
        apply: bool,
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
    /// `/aidv list | show ID | tickets ID | verify ID SHA` (raw text, lecture seule).
    Aidv {
        args: String,
    },
    /// `/feature <demande>` — ouvre une mission AIDV en phase Ask.
    Feature {
        request: String,
    },
    /// `/mode [aidv|code]` — afficher ou changer le mode AIDV.
    Mode {
        args: String,
    },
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
    HelpTopic(String),
    Version,
    Model {
        arg: Option<String>,
    },
    Think {
        arg: Option<String>,
    },
    Usage {
        arg: Option<String>,
    },
    Queue(QueueCommand),
    Steer {
        message: Option<String>,
    },
    Sessions {
        arg: Option<String>,
    },
    Rename {
        name: Option<String>,
    },
    Retry,
    Undo,
    Compact,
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

/// Structured argument for `/queue <action>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueCommand {
    List,
    Add(String),
    Edit { id: u64, text: String },
    Remove(u64),
    Clear,
    Invalid,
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

/// Capability gate for a registered command. Commands whose capability is not
/// compiled and configured stay out of the published menu; dispatch answers
/// with a safe "disabled" explanation if the command is still sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCapability {
    Core,
    Session,
    Provider,
    Queue,
    History,
    Compaction,
}

/// Which optional command capabilities are available for this build/config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandFeatures {
    pub provider_controls: bool,
    pub queue: bool,
    pub history: bool,
    pub compaction: bool,
}

impl Default for CommandFeatures {
    fn default() -> Self {
        Self {
            provider_controls: true,
            queue: true,
            history: true,
            // PC-21 compaction is not merged yet: the entry point exists and
            // reports disabled functionality when invoked.
            compaction: false,
        }
    }
}

impl CommandFeatures {
    pub fn allows(&self, capability: CommandCapability) -> bool {
        match capability {
            CommandCapability::Core | CommandCapability::Session => true,
            CommandCapability::Provider => self.provider_controls,
            CommandCapability::Queue => self.queue,
            CommandCapability::History => self.history,
            CommandCapability::Compaction => self.compaction,
        }
    }
}

/// Handler binding marker. Keeping one variant per registered command makes
/// "registered but unhandled" a compile-time/test-visible mistake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandHandler {
    Start,
    Status,
    Cancel,
    New,
    Reset,
    Resume,
    Help,
    Version,
    Model,
    Think,
    Usage,
    Queue,
    Steer,
    Sessions,
    Rename,
    Retry,
    Undo,
    Compact,
    Verbose,
    Streaming,
    Agents,
    Background,
    Btw,
    Task,
    Goal,
    Cron,
    Tasks,
    Aidv,
    Feature,
    Mode,
    Memory,
    Skills,
    Tools,
    Update,
    Voice,
    Send,
}

/// Static description of one Telegram command.
#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// Short argument schema shown in help, e.g. `[id]` or `[topic]`.
    pub usage: &'static str,
    pub help: &'static str,
    pub capability: CommandCapability,
    pub handler: CommandHandler,
}

/// The canonical command registry. Aliases are parsed but never published to
/// the Telegram slash menu.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "status",
        aliases: &[],
        usage: "",
        help: "Daemon status and active session",
        capability: CommandCapability::Core,
        handler: CommandHandler::Status,
    },
    CommandSpec {
        name: "new",
        aliases: &[],
        usage: "",
        help: "Start a new session",
        capability: CommandCapability::Session,
        handler: CommandHandler::New,
    },
    CommandSpec {
        name: "reset",
        aliases: &[],
        usage: "",
        help: "Reset the conversation (start a fresh session)",
        capability: CommandCapability::Session,
        handler: CommandHandler::Reset,
    },
    CommandSpec {
        name: "resume",
        aliases: &[],
        usage: "[id]",
        help: "Resume a session: /resume <id>",
        capability: CommandCapability::Session,
        handler: CommandHandler::Resume,
    },
    CommandSpec {
        name: "cancel",
        aliases: &["stop"],
        usage: "",
        help: "Cancel the active turn",
        capability: CommandCapability::Core,
        handler: CommandHandler::Cancel,
    },
    CommandSpec {
        name: "verbose",
        aliases: &[],
        usage: "[off|summary|tools]",
        help: "Set progress verbosity: /verbose off|summary|tools",
        capability: CommandCapability::Core,
        handler: CommandHandler::Verbose,
    },
    CommandSpec {
        name: "streaming",
        aliases: &[],
        usage: "[on|off]",
        help: "Toggle live progress edits: /streaming on|off",
        capability: CommandCapability::Core,
        handler: CommandHandler::Streaming,
    },
    CommandSpec {
        name: "agents",
        aliases: &[],
        usage: "[list|show|stop|steer|resume]",
        help: "Child agents: /agents list|show|stop|steer|resume",
        capability: CommandCapability::Core,
        handler: CommandHandler::Agents,
    },
    CommandSpec {
        name: "background",
        aliases: &[],
        usage: "<prompt>",
        help: "Run a task in the background: /background <prompt>",
        capability: CommandCapability::Core,
        handler: CommandHandler::Background,
    },
    CommandSpec {
        name: "btw",
        aliases: &[],
        usage: "<question>",
        help: "Ask a side question without interrupting active work",
        capability: CommandCapability::Core,
        handler: CommandHandler::Btw,
    },
    CommandSpec {
        name: "task",
        aliases: &[],
        usage: "status|stop|resume [id]",
        help: "Background task status/stop/resume: /task status|stop|resume [id]",
        capability: CommandCapability::Core,
        handler: CommandHandler::Task,
    },
    CommandSpec {
        name: "goal",
        aliases: &[],
        usage: "set <objective> | <criteria> | status|pause|resume|clear",
        help: "Standing goal: /goal set <objective> | <criteria> | status|pause|resume|clear",
        capability: CommandCapability::Core,
        handler: CommandHandler::Goal,
    },
    CommandSpec {
        name: "cron",
        aliases: &[],
        usage: "list|show|add|update|pause|resume|confirm|run|remove",
        help: "User-managed schedules: /cron list|show|add|update|pause|resume|confirm|run|remove",
        capability: CommandCapability::Core,
        handler: CommandHandler::Cron,
    },
    CommandSpec {
        name: "tasks",
        aliases: &[],
        usage: "[board] [page]|show|run|block|unblock|approve|deny|remove",
        help: "Workflow board: /tasks [board] [page]",
        capability: CommandCapability::Core,
        handler: CommandHandler::Tasks,
    },
    CommandSpec {
        name: "aidv",
        aliases: &[],
        usage: "list|show ID|tickets ID|verify ID SHA",
        help: "AIDV missions (lecture seule): /aidv list|show|tickets|verify",
        capability: CommandCapability::Core,
        handler: CommandHandler::Aidv,
    },
    CommandSpec {
        name: "feature",
        aliases: &[],
        usage: "<demande>",
        help: "ouvrir une mission AIDV en phase Ask",
        capability: CommandCapability::Core,
        handler: CommandHandler::Feature,
    },
    CommandSpec {
        name: "mode",
        aliases: &[],
        usage: "[aidv|code]",
        help: "afficher ou changer le mode AIDV",
        capability: CommandCapability::Core,
        handler: CommandHandler::Mode,
    },
    CommandSpec {
        name: "memory",
        aliases: &[],
        usage: "show|search|add|edit|forget|pending|confirm|reject",
        help: "Owner memory: /memory show|search|add|edit|forget|pending|confirm|reject",
        capability: CommandCapability::Core,
        handler: CommandHandler::Memory,
    },
    CommandSpec {
        name: "skills",
        aliases: &[],
        usage: "[list|show <name>]",
        help: "List or inspect skills: /skills",
        capability: CommandCapability::Core,
        handler: CommandHandler::Skills,
    },
    CommandSpec {
        name: "tools",
        aliases: &[],
        usage: "[list|show <name>]",
        help: "List or inspect available tools: /tools show <name>",
        capability: CommandCapability::Core,
        handler: CommandHandler::Tools,
    },
    CommandSpec {
        name: "update",
        aliases: &[],
        usage: "[check|apply]",
        help: "Update PicoChili if a newer release exists (`/update check` only checks; verified apply with rollback)",
        capability: CommandCapability::Core,
        handler: CommandHandler::Update,
    },
    CommandSpec {
        name: "voice",
        aliases: &[],
        usage: "[on|off|auto]",
        help: "Voice replies: /voice on|off|auto",
        capability: CommandCapability::Session,
        handler: CommandHandler::Voice,
    },
    CommandSpec {
        name: "send",
        aliases: &[],
        usage: "<path>",
        help: "Send a workspace file: /send <path>",
        capability: CommandCapability::Session,
        handler: CommandHandler::Send,
    },
    CommandSpec {
        name: "help",
        aliases: &[],
        usage: "[topic]",
        help: "Show available commands or help for one topic",
        capability: CommandCapability::Core,
        handler: CommandHandler::Help,
    },
    CommandSpec {
        name: "start",
        aliases: &[],
        usage: "",
        help: "Show the bot introduction and commands",
        capability: CommandCapability::Core,
        handler: CommandHandler::Start,
    },
    CommandSpec {
        name: "version",
        aliases: &[],
        usage: "",
        help: "Show the PicoChili version",
        capability: CommandCapability::Core,
        handler: CommandHandler::Version,
    },
    CommandSpec {
        name: "model",
        aliases: &[],
        usage: "[provider:model|reset|list]",
        help: "Show or switch the model for this session",
        capability: CommandCapability::Provider,
        handler: CommandHandler::Model,
    },
    CommandSpec {
        name: "think",
        aliases: &[],
        usage: "[off|low|medium|high|reset]",
        help: "Show or set the reasoning level for this session",
        capability: CommandCapability::Provider,
        handler: CommandHandler::Think,
    },
    CommandSpec {
        name: "usage",
        aliases: &[],
        usage: "[session|today]",
        help: "Show provider-reported token usage and estimated cost",
        capability: CommandCapability::Core,
        handler: CommandHandler::Usage,
    },
    CommandSpec {
        name: "queue",
        aliases: &[],
        usage: "list|add <text>|edit <id> <text>|rm <id>|clear",
        help: "Manage queued prompts (clear never cancels the active turn)",
        capability: CommandCapability::Queue,
        handler: CommandHandler::Queue,
    },
    CommandSpec {
        name: "steer",
        aliases: &[],
        usage: "<message>",
        help: "Inject guidance at the next safe tool/model boundary",
        capability: CommandCapability::Queue,
        handler: CommandHandler::Steer,
    },
    CommandSpec {
        name: "sessions",
        aliases: &[],
        usage: "[page|search <text> [cursor]]",
        help: "List or search sessions (metadata only, paged)",
        capability: CommandCapability::History,
        handler: CommandHandler::Sessions,
    },
    CommandSpec {
        name: "rename",
        aliases: &[],
        usage: "[name]",
        help: "Set or show the display name for the current session",
        capability: CommandCapability::History,
        handler: CommandHandler::Rename,
    },
    CommandSpec {
        name: "retry",
        aliases: &[],
        usage: "",
        help: "Retry the last prompt read-only (no duplicate side effects)",
        capability: CommandCapability::History,
        handler: CommandHandler::Retry,
    },
    CommandSpec {
        name: "undo",
        aliases: &[],
        usage: "",
        help: "Undo the last turn in context (external actions are not reverted)",
        capability: CommandCapability::History,
        handler: CommandHandler::Undo,
    },
    CommandSpec {
        name: "compact",
        aliases: &[],
        usage: "",
        help: "Compact session history (requires PC-21 compaction)",
        capability: CommandCapability::Compaction,
        handler: CommandHandler::Compact,
    },
];

/// Resolve a canonical name or alias to its registry entry.
pub fn find_spec(name: &str) -> Option<&'static CommandSpec> {
    let name = name.to_ascii_lowercase();
    COMMANDS
        .iter()
        .find(|spec| spec.name == name || spec.aliases.contains(&name.as_str()))
}

/// Registered commands enabled for `features`, as `(name, description)` pairs
/// suitable for Telegram `setMyCommands`.
pub fn menu_entries(features: &CommandFeatures) -> Vec<(String, String)> {
    COMMANDS
        .iter()
        .filter(|spec| features.allows(spec.capability))
        .map(|spec| (spec.name.to_string(), spec.help.to_string()))
        .collect()
}

/// Compact help text. The legacy summary line stays first so existing
/// integrations and tests keep matching it.
pub fn help_text(features: &CommandFeatures, topic: Option<&str>) -> String {
    if let Some(topic) = topic {
        let Some(spec) = find_spec(topic) else {
            return format!("unknown help topic `{topic}`; try /help");
        };
        let usage = if spec.usage.is_empty() {
            String::new()
        } else {
            format!(" {}", spec.usage)
        };
        return format!("/{}{} — {}", spec.name, usage, spec.help);
    }
    let mut out = String::from(LEGACY_HELP_PREFIX);
    let mut line = String::from("\nMore:");
    for spec in COMMANDS.iter().filter(|spec| {
        !matches!(
            spec.handler,
            CommandHandler::Status
                | CommandHandler::Cancel
                | CommandHandler::New
                | CommandHandler::Resume
                | CommandHandler::Help
        ) && features.allows(spec.capability)
    }) {
        line.push_str(" /");
        line.push_str(spec.name);
        if !spec.usage.is_empty() {
            line.push(' ');
            line.push_str(spec.usage);
        }
    }
    out.push_str(&line);
    out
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

fn sanitize_name(raw: &str) -> String {
    let bounded: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(MAX_COMMAND_NAME_CHARS)
        .collect::<String>()
        .to_ascii_lowercase();
    if bounded.is_empty() {
        "unknown".to_string()
    } else {
        bounded
    }
}

/// Parse a message that starts with a Telegram command.
///
/// Supports `/cmd` and `/cmd@botname`; returns `None` for plain text. Command
/// names are matched case-insensitively against the registry; unknown names
/// are bounded and sanitized before retention.
pub fn parse_command(text: &str) -> Option<Command> {
    let trimmed = text.trim_start();
    let first = trimmed.split_whitespace().next()?;
    if !first.starts_with('/') || first.len() < 2 {
        return None;
    }
    let raw_name = first[1..].split('@').next().unwrap_or_default();
    let name = raw_name.to_ascii_lowercase();
    let rest = trimmed[first.len()..].trim();
    let Some(spec) = find_spec(&name) else {
        return Some(Command::Unknown(sanitize_name(raw_name)));
    };
    let cmd = match spec.handler {
        CommandHandler::Status => Command::Status,
        CommandHandler::Cancel => Command::Cancel,
        CommandHandler::New => Command::New,
        CommandHandler::Reset => Command::Reset,
        CommandHandler::Resume => Command::Resume {
            session: if rest.is_empty() {
                None
            } else {
                Some(bound_argument(rest))
            },
        },
        CommandHandler::Verbose => Command::Verbose {
            mode: if rest.is_empty() {
                None
            } else {
                Some(rest.to_ascii_lowercase())
            },
        },
        CommandHandler::Streaming => Command::Streaming {
            mode: if rest.is_empty() {
                None
            } else {
                Some(rest.to_ascii_lowercase())
            },
        },
        CommandHandler::Agents => Command::Agents(parse_agents_command(rest)),
        CommandHandler::Background => Command::Background {
            prompt: bound_argument(rest),
        },
        CommandHandler::Btw => Command::Btw {
            question: bound_argument(rest),
        },
        CommandHandler::Task => {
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
        CommandHandler::Goal => {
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
        CommandHandler::Cron => Command::Cron {
            args: rest.to_string(),
        },
        CommandHandler::Tasks => Command::Tasks {
            args: rest.to_string(),
        },
        CommandHandler::Aidv => Command::Aidv {
            args: rest.to_string(),
        },
        CommandHandler::Feature => Command::Feature {
            request: rest.to_string(),
        },
        CommandHandler::Mode => Command::Mode {
            args: rest.trim().to_string(),
        },
        CommandHandler::Memory => Command::Memory {
            args: rest.to_string(),
        },
        CommandHandler::Skills => Command::Skills {
            args: rest.to_string(),
        },
        CommandHandler::Tools => parse_tools_command(rest),
        CommandHandler::Update => {
            let mut parts = rest.split_whitespace();
            let sub = parts.next().unwrap_or("").to_ascii_lowercase();
            let extra = parts.next();
            match (sub.as_str(), extra) {
                ("", None) | ("apply", None) | ("--apply", None) => Command::Update { apply: true },
                ("check", None) | ("--check", None) => Command::Update { apply: false },
                _ => Command::Unknown("update".to_string()),
            }
        }
        CommandHandler::Help => {
            if rest.is_empty() {
                Command::Help
            } else {
                let topic: String = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(MAX_HELP_TOPIC_CHARS)
                    .collect::<String>()
                    .to_ascii_lowercase();
                Command::HelpTopic(topic)
            }
        }
        CommandHandler::Start => Command::Start,
        CommandHandler::Version => Command::Version,
        CommandHandler::Model => Command::Model {
            arg: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        CommandHandler::Think => Command::Think {
            arg: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        CommandHandler::Usage => Command::Usage {
            arg: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        CommandHandler::Queue => Command::Queue(parse_queue_arg(rest)),
        CommandHandler::Steer => Command::Steer {
            message: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        CommandHandler::Sessions => Command::Sessions {
            arg: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        CommandHandler::Rename => Command::Rename {
            name: if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            },
        },
        CommandHandler::Retry => Command::Retry,
        CommandHandler::Undo => Command::Undo,
        CommandHandler::Compact => Command::Compact,
        CommandHandler::Voice => Command::Voice {
            arg: if rest.is_empty() {
                None
            } else if rest.len() <= 16 {
                Some(rest.to_ascii_lowercase())
            } else {
                Some("invalid".to_string())
            },
        },
        CommandHandler::Send => Command::Send {
            path: if rest.is_empty() || rest.len() > 512 {
                None
            } else {
                Some(rest.to_string())
            },
        },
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

fn parse_queue_arg(rest: &str) -> QueueCommand {
    let rest = rest.trim();
    if rest.is_empty() {
        return QueueCommand::List;
    }
    let (action, tail) = match rest.split_once(char::is_whitespace) {
        Some((action, tail)) => (action.to_ascii_lowercase(), tail.trim()),
        None => (rest.to_ascii_lowercase(), ""),
    };
    match action.as_str() {
        "list" => QueueCommand::List,
        "add" => {
            if tail.is_empty() {
                QueueCommand::Invalid
            } else {
                QueueCommand::Add(tail.to_string())
            }
        }
        "edit" => {
            let Some((id_text, text)) = tail.split_once(char::is_whitespace) else {
                return QueueCommand::Invalid;
            };
            let text = text.trim();
            if text.is_empty() {
                return QueueCommand::Invalid;
            }
            match id_text.parse::<u64>() {
                Ok(id) if id > 0 => QueueCommand::Edit {
                    id,
                    text: text.to_string(),
                },
                _ => QueueCommand::Invalid,
            }
        }
        "rm" | "remove" => match tail.parse::<u64>() {
            Ok(id) if id > 0 => QueueCommand::Remove(id),
            _ => QueueCommand::Invalid,
        },
        "clear" => QueueCommand::Clear,
        _ => QueueCommand::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn parse_update_check_and_apply() {
        assert_eq!(
            parse_command("/update"),
            Some(Command::Update { apply: true })
        );
        assert_eq!(
            parse_command("/update@mybot --check"),
            Some(Command::Update { apply: false })
        );
        assert_eq!(
            parse_command("/update check"),
            Some(Command::Update { apply: false })
        );
        assert_eq!(
            parse_command("/update apply"),
            Some(Command::Update { apply: true })
        );
        assert_eq!(
            parse_command("/update --apply"),
            Some(Command::Update { apply: true })
        );
        assert_eq!(
            parse_command("/update now"),
            Some(Command::Unknown("update".to_string()))
        );
        assert_eq!(
            parse_command("/update apply extra"),
            Some(Command::Unknown("update".to_string()))
        );
    }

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
    fn registry_rejects_duplicate_names_and_aliases() {
        let mut seen: BTreeMap<String, &'static str> = BTreeMap::new();
        for spec in COMMANDS {
            assert!(!spec.name.is_empty(), "command name must not be empty");
            assert!(
                spec.name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "invalid canonical name {}",
                spec.name
            );
            for (label, name) in std::iter::once(("name", spec.name))
                .chain(spec.aliases.iter().map(|alias| ("alias", *alias)))
            {
                if let Some(previous) = seen.insert(name.to_string(), spec.name) {
                    panic!(
                        "duplicate {label} `{name}` for {previous} and {}",
                        spec.name
                    );
                }
            }
        }
    }

    #[test]
    fn registry_rejects_undocumented_commands_and_unhandled_entries() {
        for spec in COMMANDS {
            assert!(
                !spec.help.trim().is_empty(),
                "/{} needs a help description",
                spec.name
            );
            assert!(
                specs_usage_ok(spec.usage),
                "/{} usage must be short metadata",
                spec.name
            );
            // Every canonical name and alias parses to a concrete, non-Unknown
            // command.
            for name in std::iter::once(spec.name).chain(spec.aliases.iter().copied()) {
                let parsed = parse_command(&format!("/{name}"))
                    .unwrap_or_else(|| panic!("/{name} must parse as a command"));
                assert!(
                    !matches!(parsed, Command::Unknown(_)),
                    "/{name} is documented but parsed as unknown"
                );
            }
        }
    }

    fn specs_usage_ok(usage: &str) -> bool {
        usage.len() <= 64
    }

    #[test]
    fn menu_entries_are_unique_and_synced_with_parse() {
        let features = CommandFeatures::default();
        let menu = menu_entries(&features);
        let mut names = BTreeMap::new();
        for (name, description) in &menu {
            assert!(!description.is_empty(), "{name} needs a description");
            assert!(names.insert(name.clone(), ()).is_none(), "duplicate {name}");
            let parsed = parse_command(&format!("/{name}")).expect("menu entry parses");
            assert!(!matches!(parsed, Command::Unknown(_)));
        }
        for required in [
            "status", "new", "reset", "resume", "cancel", "agents", "help", "start", "version",
            "model", "think", "usage", "queue", "steer", "sessions", "rename", "retry", "undo",
            "aidv", "feature",
        ] {
            assert!(names.contains_key(required), "menu missing /{required}");
        }
        // Aliases are parsed but never published as separate menu entries.
        for spec in COMMANDS {
            for alias in spec.aliases {
                assert!(
                    !names.contains_key(*alias),
                    "alias /{alias} must not appear in menu"
                );
            }
        }
    }

    #[test]
    fn help_preserves_legacy_line_and_supports_topics() {
        let features = CommandFeatures::default();
        let help = help_text(&features, None);
        assert!(help.contains(LEGACY_HELP_PREFIX));
        assert!(help.contains("/start") && help.contains("/version"));
        assert!(help.contains("/aidv"), "{}", help);
        let topic = help_text(&features, Some("resume"));
        assert!(topic.contains("/resume [id]"));
        assert!(help_text(&features, Some("nope")).contains("unknown help topic"));
    }

    #[test]
    fn disabled_capability_is_hidden_from_menu_and_help() {
        let features = CommandFeatures::default();
        let menu = menu_entries(&features);
        assert!(menu.iter().any(|(name, _)| name == "status"));
        assert!(
            !menu.iter().any(|(name, _)| name == "compact"),
            "compact is gated until PC-21 is compiled/configured"
        );
        let enabled = CommandFeatures {
            compaction: true,
            ..CommandFeatures::default()
        };
        assert!(menu_entries(&enabled)
            .iter()
            .any(|(name, _)| name == "compact"));
        // Hidden commands still parse and dispatch to a disabled explanation.
        assert_eq!(parse_command("/compact"), Some(Command::Compact));
    }

    #[test]
    fn stop_alias_and_queue_commands_parse_safely() {
        assert_eq!(parse_command("/stop"), Some(Command::Cancel));
        assert_eq!(
            parse_command("/queue"),
            Some(Command::Queue(QueueCommand::List))
        );
        assert_eq!(
            parse_command("/queue add  follow up "),
            Some(Command::Queue(QueueCommand::Add("follow up".to_string())))
        );
        assert_eq!(
            parse_command("/queue edit 3 new text"),
            Some(Command::Queue(QueueCommand::Edit {
                id: 3,
                text: "new text".to_string()
            }))
        );
        assert_eq!(
            parse_command("/queue rm 3"),
            Some(Command::Queue(QueueCommand::Remove(3)))
        );
        assert_eq!(
            parse_command("/queue clear"),
            Some(Command::Queue(QueueCommand::Clear))
        );
        for malformed in [
            "/queue add",
            "/queue edit x text",
            "/queue rm 0",
            "/queue nope",
        ] {
            assert_eq!(
                parse_command(malformed),
                Some(Command::Queue(QueueCommand::Invalid)),
                "{malformed}"
            );
        }
        assert_eq!(
            parse_command("/steer focus on logs"),
            Some(Command::Steer {
                message: Some("focus on logs".to_string())
            })
        );
        assert_eq!(
            parse_command("/steer"),
            Some(Command::Steer { message: None })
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

    #[test]
    fn parses_aidv_command_and_rejects_unknown_commands() {
        assert_eq!(
            parse_command("/aidv"),
            Some(Command::Aidv {
                args: String::new()
            })
        );
        assert_eq!(
            parse_command("/aidv list"),
            Some(Command::Aidv {
                args: "list".to_string()
            })
        );
        assert_eq!(
            parse_command("/aidv@mybot show M17"),
            Some(Command::Aidv {
                args: "show M17".to_string()
            })
        );
        assert_eq!(
            parse_command("/aidv verify M17 abc123"),
            Some(Command::Aidv {
                args: "verify M17 abc123".to_string()
            })
        );
        assert_eq!(
            parse_command("  /aidv   tickets M1  "),
            Some(Command::Aidv {
                args: "tickets M1".to_string()
            })
        );
        // Une commande inconnue ne doit jamais devenir une commande aidv.
        assert_eq!(
            parse_command("/aidvx list"),
            Some(Command::Unknown("aidvx".to_string()))
        );
        assert_eq!(
            parse_command("/nope list"),
            Some(Command::Unknown("nope".to_string()))
        );
        // Une entrée de topic d'aide expose l'aide courte de /aidv.
        let topic = help_text(&CommandFeatures::default(), Some("aidv"));
        assert!(topic.contains("/aidv list|show ID|tickets ID|verify ID SHA"), "{topic}");
    }

    #[test]
    fn parses_feature_command_with_trimmed_request_and_empty_request() {
        assert_eq!(
            parse_command("/feature"),
            Some(Command::Feature {
                request: String::new()
            })
        );
        assert_eq!(
            parse_command("/feature   "),
            Some(Command::Feature {
                request: String::new()
            })
        );
        assert_eq!(
            parse_command("  /feature   ajouter un export CSV  "),
            Some(Command::Feature {
                request: "ajouter un export CSV".to_string()
            })
        );
        assert_eq!(
            parse_command("/feature@mybot ajouter des filtres\nmulti-lignes"),
            Some(Command::Feature {
                request: "ajouter des filtres\nmulti-lignes".to_string()
            })
        );
        assert_eq!(
            parse_command("/featurex ajouter"),
            Some(Command::Unknown("featurex".to_string()))
        );
        let topic = help_text(&CommandFeatures::default(), Some("feature"));
        assert!(
            topic.contains("/feature <demande> — ouvrir une mission AIDV en phase Ask"),
            "{topic}"
        );
    }

    #[test]
    fn parses_mode_command_with_trimmed_args() {
        assert_eq!(
            parse_command("/mode"),
            Some(Command::Mode {
                args: String::new()
            })
        );
        assert_eq!(
            parse_command("/mode   "),
            Some(Command::Mode {
                args: String::new()
            })
        );
        assert_eq!(
            parse_command("/mode aidv"),
            Some(Command::Mode {
                args: "aidv".to_string()
            })
        );
        assert_eq!(
            parse_command("  /mode   code  "),
            Some(Command::Mode {
                args: "code".to_string()
            })
        );
        assert_eq!(
            parse_command("/mode@mybot aidv"),
            Some(Command::Mode {
                args: "aidv".to_string()
            })
        );
        assert_eq!(
            parse_command("/modex aidv"),
            Some(Command::Unknown("modex".to_string()))
        );
        let topic = help_text(&CommandFeatures::default(), Some("mode"));
        assert!(
            topic.contains("/mode [aidv|code] — afficher ou changer le mode AIDV"),
            "{topic}"
        );
    }

    #[test]
    fn malformed_and_overlong_commands_are_bounded() {
        let long = format!("/{}", "a".repeat(500));
        match parse_command(&long) {
            Some(Command::Unknown(name)) => assert_eq!(name.len(), MAX_COMMAND_NAME_CHARS),
            other => panic!("expected bounded Unknown, got {other:?}"),
        }
        assert_eq!(
            parse_command("/../../etc/passwd"),
            Some(Command::Unknown("etcpasswd".to_string()))
        );
        assert_eq!(
            parse_command("/help@mybot status"),
            Some(Command::HelpTopic("status".to_string()))
        );
    }
}
