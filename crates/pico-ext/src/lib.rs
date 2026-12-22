//! Optional extensions: plugins, hooks, and remote integrations.
#![forbid(unsafe_code)]

pub mod a2a;
pub mod automation;
pub mod cdp;
mod hooks;
mod plugins;
pub mod webui;

pub use hooks::{
    Hook, HookDecision, HookEvent, HookOutcome, HookRegistry, HooksConfig,
    DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_TIMEOUT_SECS,
};
pub use plugins::{detect_plugins, detect_plugins_with_warnings, PluginInfo, MAX_PLUGINS};
