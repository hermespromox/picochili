//! picohermes CLI library: strict configuration, exit codes and redaction.
//!
//! Exit codes: 0 ok, 2 usage/config, 3 policy, 4 upstream, 5 resource limit,
//! 6 storage/recovery fault.
#![forbid(unsafe_code)]

pub mod cli;
pub mod config;
pub mod exit;
pub mod redact;

pub use cli::{dispatch, format_machine_error, run_with_args, Cli, CliError, Command};
pub use config::{
    Config, ConfigError, HostConfig, LimitsConfig, ModelTurnsStatus, ProviderConfig, TelegramConfig,
};
pub use exit::ExitCode;
pub use redact::{redact_secrets, Redactor, REDACTED};

/// Crate marker used by `picohermes doctor`.
pub const CRATE: &str = "picohermes";
