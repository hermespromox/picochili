//! Optional extensions: plugins, hooks, and remote integrations.
#![forbid(unsafe_code)]

pub mod a2a;
pub mod automation;
pub mod cdp;
mod hooks;
mod plugins;
pub mod skill_manifest;
pub mod webui;

pub use hooks::{
    Hook, HookDecision, HookEvent, HookOutcome, HookRegistry, HooksConfig,
    DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_TIMEOUT_SECS,
};
pub use plugins::{detect_plugins, detect_plugins_with_warnings, PluginInfo, MAX_PLUGINS};
pub use skill_manifest::{
    check_capabilities, check_compatibility, parse_index, parse_manifest, parse_skill_md,
    validate_manifest, ManifestError, SkillIndex, SkillManifest, MANIFEST_FORMAT_VERSION,
};
