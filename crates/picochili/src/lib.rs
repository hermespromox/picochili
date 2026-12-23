//! picochili CLI library: strict configuration, exit codes and redaction.
//!
//! Exit codes: 0 ok, 2 usage/config, 3 policy, 4 upstream, 5 resource limit,
//! 6 storage/recovery fault.
#![forbid(unsafe_code)]

pub mod a2a_web;
pub mod adapters;
pub mod agent_profiles;
pub mod agent_runs;
pub mod agent_tools;
pub mod approvals;
pub mod attachments_cli;
pub mod auth;
pub mod browser_tool;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod env_compat;
pub mod exit;
pub mod import_cli;
pub mod import_openclaw;
pub mod mcp;
pub mod memory_cli;
pub mod memory_tool;
pub mod migrate;
pub mod orchestra_tool;
pub mod paths;
pub mod probe_cli;
pub mod redact;
pub mod run;
pub mod semantic_cli;
pub mod semantic_refresh;
pub mod session_controls;
pub mod sessions;
pub mod setup;
pub mod skill_tool;
pub mod skills_cli;
pub mod status;
pub mod subagent_tool;
pub mod tasks_cli;
pub mod telegram_media;
pub mod telegram_voice;
pub mod tui_cmd;
pub mod turn_runner;
pub mod voice_cli;
pub mod voice_prefs;
pub mod webui_web;

pub use cli::{dispatch, format_machine_error, run_with_args, Cli, CliError, Command};
pub use config::{
    A2aConfig, A2aSkillConfig, BrowserToolsConfig, ChannelConfig, ChannelsConfig, Config,
    ConfigError, DocumentsToolsConfig, HostConfig, LimitsConfig, MemoryConfig, ModelTurnsStatus,
    OrchestraToolsConfig, ProviderConfig, SemanticConfig, TasksConfig, TelegramChannelConfig,
    TelegramConfig, VoiceConfig, WebUiConfig as WebUiSectionConfig,
};
pub use exit::ExitCode;
pub use redact::{redact_secrets, Redactor, REDACTED};

/// Crate marker used by `picochili doctor`.
pub const CRATE: &str = "picochili";
