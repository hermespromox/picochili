//! picohermes CLI library: strict configuration, exit codes and redaction.
//!
//! Exit codes: 0 ok, 2 usage/config, 3 policy, 4 upstream, 5 resource limit,
//! 6 storage/recovery fault.
#![forbid(unsafe_code)]

pub mod adapters;
pub mod agent_tools;
pub mod approvals;
pub mod attachments_cli;
pub mod auth;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod exit;
pub mod import_cli;
pub mod mcp;
pub mod memory_cli;
pub mod memory_tool;
pub mod paths;
pub mod probe_cli;
pub mod redact;
pub mod run;
pub mod sessions;
pub mod skill_tool;
pub mod skills_cli;
pub mod status;
pub mod subagent_tool;
pub mod tui_cmd;

pub use cli::{dispatch, format_machine_error, run_with_args, Cli, CliError, Command};
pub use config::{
    ChannelConfig, ChannelsConfig, Config, ConfigError, HostConfig, LimitsConfig, ModelTurnsStatus,
    ProviderConfig, TelegramConfig,
};
pub use exit::ExitCode;
pub use redact::{redact_secrets, Redactor, REDACTED};

/// Crate marker used by `picohermes doctor`.
pub const CRATE: &str = "picohermes";
