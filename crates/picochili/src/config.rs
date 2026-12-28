//! Strict TOML configuration matching the deployment example in the spec.
//!
//! All structs use `deny_unknown_fields`, so unknown keys are rejected at any
//! nesting level. Missing identity configuration (`[telegram]` owner/chat)
//! fails closed. A missing provider key file is not a load failure: it only
//! disables model turns, while monitoring configuration continues to load.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use pico_wire::bedrock::{DEFAULT_BEDROCK_MODEL, DEFAULT_BEDROCK_REGION};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    pub data_dir: PathBuf,
    pub workspace: PathBuf,
    #[serde(default)]
    pub provider: ProviderConfig,
    /// Optional named provider tables (`[providers.bedrock]`). Equivalent to
    /// `[provider] kind = "bedrock"` but accepts Bedrock-specific keys.
    #[serde(default)]
    pub providers: ProvidersConfig,
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub hosts: Vec<HostConfig>,
    /// Optional owner-enabled UTC-daily model job prompt. When absent the
    /// scheduler keeps the daily model job disabled; probes still run.
    #[serde(default)]
    pub daily_model_prompt: Option<String>,
    /// Optional additional chat channels (Discord, Slack, Mattermost, Matrix).
    #[serde(default)]
    pub channels: ChannelsConfig,
    /// Optional web/terminal tools. Defaults keep both disabled.
    #[serde(default)]
    pub tools: ToolsConfig,
    /// Optional skill registry mirror/offline settings (`[skills]`).
    #[serde(default)]
    pub skills: SkillsConfig,
    /// Optional MCP server connections (`[[mcp.server]]`).
    #[serde(default)]
    pub mcp: McpConfig,
    /// Optional lifecycle hooks (`[hooks] hooks = [...]`).
    #[serde(default)]
    pub hooks: HooksSection,
    /// Optional semantic memory index/embedding settings.
    #[serde(default)]
    pub memory: MemoryConfig,
    /// Optional OpenAI-compatible voice STT/TTS settings.
    #[serde(default)]
    pub voice: VoiceConfig,
    /// Optional A2A HTTP endpoint settings.
    #[serde(default)]
    pub a2a: A2aConfig,
    /// Optional local web chat UI settings.
    #[serde(default)]
    pub webui: WebUiConfig,
    /// Persistent task runner settings (`[tasks]`).
    #[serde(default)]
    pub tasks: TasksConfig,
    /// Bounded post-task feedback and optional rate-limited reflection (`[learning]`).
    #[serde(default)]
    pub learning: LearningConfig,
    /// Optional runtime capability preset (`[profile] preset = ...`).
    #[serde(default)]
    pub profile: ProfileConfig,
    /// Mode AIDV persistant : racine des worktrees, garde-fous et modèles par
    /// phase (`[aidv]` / `[aidv.models]`).
    #[serde(default)]
    pub aidv: AidvConfig,
}

/// `[aidv]`: réglages du mode AIDV (worktrees, gates, modèles par phase).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AidvConfig {
    /// Racine des worktrees AIDV. `None` → `<data_dir>/aidv/worktrees`.
    #[serde(default)]
    pub worktree_root: Option<String>,
    /// Confirmation explicite avant chaque passage de phase (défaut `true`).
    #[serde(default = "default_true")]
    pub require_gates: bool,
    /// Modèles par phase (`[aidv.models]`).
    #[serde(default)]
    pub models: AidvModels,
}

impl Default for AidvConfig {
    fn default() -> Self {
        Self {
            worktree_root: None,
            require_gates: true,
            models: AidvModels::default(),
        }
    }
}

/// `[aidv.models]`: surcharges `provider/model` par phase (absent = défaut).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AidvModels {
    #[serde(default)]
    pub ask: Option<String>,
    #[serde(default)]
    pub itemize: Option<String>,
    #[serde(default, rename = "do")]
    pub r#do: Option<String>,
    #[serde(default)]
    pub verify: Option<String>,
}

/// Runtime preset names exposed by the documented profiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfilePreset {
    Minimal,
    #[default]
    Standard,
    Workstation,
}

impl ProfilePreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Standard => "standard",
            Self::Workstation => "workstation",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "minimal" => Some(Self::Minimal),
            "standard" => Some(Self::Standard),
            "workstation" => Some(Self::Workstation),
            _ => None,
        }
    }
}

/// `[profile]`: runtime preset. Defaults to `standard` for compatibility.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    #[serde(default)]
    pub preset: ProfilePreset,
}

fn default_tasks_max_attempts() -> u32 {
    2
}

fn default_background_timeout_secs() -> u64 {
    3600
}

/// `[skills]`: explicit local registry mirror or offline mode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsConfig {
    /// Local directory or `file://` URL containing `index.json` and packages.
    /// No implicit network registry is used.
    #[serde(default)]
    pub registry: Option<String>,
    /// When true, registry commands fail fast and local skills keep working.
    #[serde(default)]
    pub offline: bool,
}

impl SkillsConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if let Some(registry) = &self.registry {
            let trimmed = registry.trim();
            if trimmed.is_empty() {
                return Err(validation("skills.registry must not be empty when set"));
            }
            if trimmed.contains('\0') {
                return Err(validation("skills.registry must not contain NUL"));
            }
        }
        Ok(())
    }
}

/// `[tasks]`: automatic resume of interrupted/paused tasks on daemon startup
/// and background task timeouts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TasksConfig {
    #[serde(default)]
    pub auto_resume: bool,
    #[serde(default = "default_tasks_max_attempts")]
    pub max_attempts: u32,
    /// Per-task deadline applied to `/background` submissions.
    #[serde(default = "default_background_timeout_secs")]
    pub background_timeout_secs: u64,
}

impl Default for TasksConfig {
    fn default() -> Self {
        Self {
            auto_resume: false,
            max_attempts: default_tasks_max_attempts(),
            background_timeout_secs: default_background_timeout_secs(),
        }
    }
}

impl TasksConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.max_attempts == 0 {
            return Err(validation("tasks.max_attempts must be at least 1"));
        }
        if self.background_timeout_secs == 0 {
            return Err(validation(
                "tasks.background_timeout_secs must be at least 1",
            ));
        }
        Ok(())
    }
}

fn default_reflection_min_interval_secs() -> u64 {
    300
}

fn default_reflection_max_per_day() -> u32 {
    8
}

/// `[learning]`: compact post-task feedback is stored bounded; reflection
/// proposals are optional, rate-limited and disabled by default. Learning
/// never edits executable code, policy or permissions and never calls the
/// model on its own (no extra model call per routine message).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LearningConfig {
    #[serde(default)]
    pub reflection_enabled: bool,
    #[serde(default = "default_reflection_min_interval_secs")]
    pub reflection_min_interval_secs: u64,
    #[serde(default = "default_reflection_max_per_day")]
    pub reflection_max_per_day: u32,
    /// When true, learning never creates memory proposals (opt-out).
    #[serde(default)]
    pub memory_opt_out: bool,
}

impl Default for LearningConfig {
    fn default() -> Self {
        Self {
            reflection_enabled: false,
            reflection_min_interval_secs: default_reflection_min_interval_secs(),
            reflection_max_per_day: default_reflection_max_per_day(),
            memory_opt_out: false,
        }
    }
}

impl LearningConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.reflection_min_interval_secs == 0 {
            return Err(validation(
                "learning.reflection_min_interval_secs must be at least 1",
            ));
        }
        if self.reflection_max_per_day == 0 || self.reflection_max_per_day > 64 {
            return Err(validation(
                "learning.reflection_max_per_day must be between 1 and 64",
            ));
        }
        Ok(())
    }
}

/// `[memory]` section containing `[memory.semantic]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryConfig {
    #[serde(default)]
    pub semantic: SemanticConfig,
}

fn default_semantic_base_url() -> String {
    "https://api.openai.com/v1".to_string()
}

fn default_semantic_model() -> String {
    "text-embedding-3-small".to_string()
}

fn default_semantic_top_k() -> usize {
    5
}

/// `[memory.semantic]`: bounded embeddings index/search configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_semantic_base_url")]
    pub base_url: String,
    #[serde(default = "default_semantic_model")]
    pub model: String,
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    #[serde(default = "default_semantic_top_k")]
    pub top_k: usize,
    /// Debounced background re-index after a completed turn (only active when
    /// `enabled = true`).
    #[serde(default = "default_true")]
    pub auto_refresh: bool,
}

impl Default for SemanticConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: default_semantic_base_url(),
            model: default_semantic_model(),
            key_file: None,
            ca_file: None,
            top_k: default_semantic_top_k(),
            auto_refresh: true,
        }
    }
}

impl SemanticConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.top_k == 0 || self.top_k > pico_store::semantic::MAX_TOP_K {
            return Err(validation(format!(
                "memory.semantic.top_k must be between 1 and {}",
                pico_store::semantic::MAX_TOP_K
            )));
        }
        if let Some(path) = &self.ca_file {
            if path.as_os_str().is_empty() {
                return Err(validation(
                    "memory.semantic.ca_file must not be an empty path",
                ));
            }
        }
        if let Some(path) = &self.key_file {
            if path.as_os_str().is_empty() {
                return Err(validation(
                    "memory.semantic.key_file must not be an empty path",
                ));
            }
        }
        if self.model.trim().is_empty() {
            return Err(validation("memory.semantic.model must not be empty"));
        }
        if self.enabled {
            validate_provider_url(self.base_url.trim(), "memory.semantic.base_url")?;
            if self
                .key_file
                .as_ref()
                .is_none_or(|path| path.as_os_str().is_empty())
            {
                return Err(validation(
                    "memory.semantic.key_file is required when memory.semantic.enabled = true",
                ));
            }
        } else if !self.base_url.trim().is_empty() {
            validate_provider_url(self.base_url.trim(), "memory.semantic.base_url")?;
        }
        Ok(())
    }
}

fn default_voice_base_url() -> String {
    "https://api.openai.com/v1".to_string()
}

fn default_voice_stt_model() -> String {
    "whisper-1".to_string()
}

fn default_voice_tts_model() -> String {
    "tts-1".to_string()
}

fn default_voice_name() -> String {
    "alloy".to_string()
}

fn default_voice_timeout_secs() -> u64 {
    60
}

/// `[voice]`: OpenAI-compatible STT/TTS CLI configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceConfig {
    #[serde(default = "default_voice_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    #[serde(default = "default_voice_stt_model")]
    pub stt_model: String,
    #[serde(default = "default_voice_tts_model")]
    pub tts_model: String,
    #[serde(default = "default_voice_name")]
    pub voice: String,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    #[serde(default = "default_voice_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            base_url: default_voice_base_url(),
            key_file: None,
            stt_model: default_voice_stt_model(),
            tts_model: default_voice_tts_model(),
            voice: default_voice_name(),
            ca_file: None,
            timeout_secs: default_voice_timeout_secs(),
        }
    }
}

impl VoiceConfig {
    /// A non-empty, readable key file marks voice as configured.
    pub fn configured(&self) -> bool {
        let Some(path) = &self.key_file else {
            return false;
        };
        if path.as_os_str().is_empty() {
            return false;
        }
        std::fs::read_to_string(path)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.timeout_secs == 0 {
            return Err(validation("voice.timeout_secs must be at least 1"));
        }
        if let Some(path) = &self.key_file {
            if path.as_os_str().is_empty() {
                return Err(validation("voice.key_file must not be an empty path"));
            }
        }
        if let Some(path) = &self.ca_file {
            if path.as_os_str().is_empty() {
                return Err(validation("voice.ca_file must not be an empty path"));
            }
        }
        if self.stt_model.trim().is_empty() {
            return Err(validation("voice.stt_model must not be empty"));
        }
        if self.tts_model.trim().is_empty() {
            return Err(validation("voice.tts_model must not be empty"));
        }
        if self.voice.trim().is_empty() {
            return Err(validation("voice.voice must not be empty"));
        }
        if self.configured() && self.base_url.trim().is_empty() {
            return Err(validation("voice.base_url must not be empty"));
        }
        if !self.base_url.trim().is_empty() {
            validate_provider_url(self.base_url.trim(), "voice.base_url")?;
        }
        Ok(())
    }
}

fn default_a2a_bind() -> String {
    "127.0.0.1:8791".to_string()
}

fn default_a2a_path() -> String {
    "/a2a".to_string()
}

fn default_a2a_name() -> String {
    "PicoChili".to_string()
}

fn default_a2a_description() -> String {
    "PicoChili local agent".to_string()
}

fn default_a2a_url() -> String {
    "http://127.0.0.1:8791/a2a".to_string()
}

fn default_a2a_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// One advertised A2A skill (`[[a2a.skills]]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A2aSkillConfig {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// `[a2a]`: daemon-served Agent-to-Agent endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A2aConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_a2a_bind")]
    pub bind: String,
    #[serde(default = "default_a2a_path")]
    pub path: String,
    #[serde(default)]
    pub secret_file: Option<PathBuf>,
    #[serde(default = "default_a2a_name")]
    pub name: String,
    #[serde(default = "default_a2a_description")]
    pub description: String,
    #[serde(default = "default_a2a_url")]
    pub url: String,
    #[serde(default = "default_a2a_version")]
    pub version: String,
    #[serde(default, rename = "skills", alias = "skill")]
    pub skills: Vec<A2aSkillConfig>,
    #[serde(default)]
    pub run_turn: bool,
}

impl Default for A2aConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_a2a_bind(),
            path: default_a2a_path(),
            secret_file: None,
            name: default_a2a_name(),
            description: default_a2a_description(),
            url: default_a2a_url(),
            version: default_a2a_version(),
            skills: Vec::new(),
            run_turn: false,
        }
    }
}

impl A2aConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.path.trim().is_empty()
            || !self.path.starts_with('/')
            || self.path.contains(['?', '#'])
            || self.path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(validation(
                "a2a.path must start with '/' and contain no whitespace, '?' or '#'",
            ));
        }
        if self.enabled {
            if self.bind.trim().is_empty() || self.bind.bytes().any(|b| b <= 0x20) {
                return Err(validation("a2a.bind must be a non-empty host:port"));
            }
            if self
                .secret_file
                .as_ref()
                .is_none_or(|path| path.as_os_str().is_empty())
            {
                return Err(validation(
                    "a2a.secret_file is required when a2a.enabled = true",
                ));
            }
            if self.name.trim().is_empty() {
                return Err(validation("a2a.name must not be empty"));
            }
            if self.description.trim().is_empty() {
                return Err(validation("a2a.description must not be empty"));
            }
            if self.version.trim().is_empty() {
                return Err(validation("a2a.version must not be empty"));
            }
            validate_provider_url(self.url.trim(), "a2a.url")?;
        } else if let Some(path) = &self.secret_file {
            if path.as_os_str().is_empty() {
                return Err(validation("a2a.secret_file must not be an empty path"));
            }
        }
        let mut ids = std::collections::BTreeSet::new();
        for (index, skill) in self.skills.iter().enumerate() {
            if skill.id.trim().is_empty()
                || skill.name.trim().is_empty()
                || skill.description.trim().is_empty()
            {
                return Err(validation(format!(
                    "a2a.skills[{index}] id, name and description must not be empty"
                )));
            }
            if !ids.insert(skill.id.as_str()) {
                return Err(validation(format!(
                    "duplicate a2a.skills id `{}`",
                    skill.id
                )));
            }
        }
        Ok(())
    }
}

fn default_webui_bind() -> String {
    "127.0.0.1:8790".to_string()
}

fn default_webui_path() -> String {
    "/".to_string()
}

fn default_webui_title() -> String {
    "PicoChili".to_string()
}

/// `[webui]`: local web chat UI served by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebUiConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_webui_bind")]
    pub bind: String,
    #[serde(default = "default_webui_path")]
    pub path: String,
    #[serde(default)]
    pub secret_file: Option<PathBuf>,
    #[serde(default = "default_webui_title")]
    pub title: String,
}

impl Default for WebUiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_webui_bind(),
            path: default_webui_path(),
            secret_file: None,
            title: default_webui_title(),
        }
    }
}

impl WebUiConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.path.trim().is_empty()
            || !self.path.starts_with('/')
            || !self.path.ends_with('/')
            || self.path.contains(['?', '#'])
            || self.path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(validation(
                "webui.path must start and end with '/' and contain no whitespace, '?' or '#'",
            ));
        }
        if self.title.trim().is_empty() {
            return Err(validation("webui.title must not be empty"));
        }
        if self.enabled {
            if self.bind.trim().is_empty() || self.bind.bytes().any(|b| b <= 0x20) {
                return Err(validation("webui.bind must be a non-empty host:port"));
            }
            if self
                .secret_file
                .as_ref()
                .is_none_or(|path| path.as_os_str().is_empty())
            {
                return Err(validation(
                    "webui.secret_file is required when webui.enabled = true",
                ));
            }
        } else if let Some(path) = &self.secret_file {
            if path.as_os_str().is_empty() {
                return Err(validation("webui.secret_file must not be an empty path"));
            }
        }
        Ok(())
    }
}

/// `[mcp]` section: bounded list of stdio/HTTP MCP servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    #[serde(default, rename = "server", alias = "servers")]
    pub servers: Vec<McpServerConfig>,
}

impl McpConfig {
    pub fn enabled_servers(&self) -> Vec<&McpServerConfig> {
        self.servers.iter().filter(|s| s.enabled).collect()
    }
}

fn default_mcp_transport() -> String {
    "stdio".to_string()
}

fn default_mcp_timeout_secs() -> u64 {
    30
}

fn default_true() -> bool {
    true
}

/// One `[[mcp.server]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default = "default_mcp_transport")]
    pub transport: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    #[serde(default = "default_mcp_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl McpServerConfig {
    pub fn normalized_transport(&self) -> String {
        self.transport.trim().to_ascii_lowercase()
    }
}

/// `[hooks]` section with inline hook entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HooksSection {
    #[serde(default)]
    pub hooks: Vec<HookEntry>,
}

impl HooksSection {
    /// Parse and validate the inline hooks through `pico_ext::HooksConfig`.
    pub fn parse_hooks(&self) -> Result<Vec<pico_ext::Hook>, ConfigError> {
        #[derive(Serialize)]
        struct Manifest<'a> {
            hook: Vec<ManifestHook<'a>>,
        }
        #[derive(Serialize)]
        struct ManifestHook<'a> {
            name: &'a str,
            command: &'a [String],
            events: &'a [String],
            #[serde(skip_serializing_if = "Option::is_none")]
            timeout_secs: Option<u64>,
        }
        let manifest = Manifest {
            hook: self
                .hooks
                .iter()
                .map(|hook| ManifestHook {
                    name: &hook.name,
                    command: &hook.command,
                    events: &hook.events,
                    timeout_secs: hook.timeout_secs,
                })
                .collect(),
        };
        let toml_text = toml::to_string(&manifest)
            .map_err(|e| validation(format!("hooks: cannot encode hooks: {e}")))?;
        pico_ext::HooksConfig::parse(&toml_text).map_err(|e| validation(format!("hooks: {e}")))
    }
}

/// One `[hooks] hooks = [{...}]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookEntry {
    pub name: String,
    pub command: Vec<String>,
    pub events: Vec<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

fn default_context_tokens() -> usize {
    8192
}

fn default_reserve_output_tokens() -> usize {
    1024
}

fn default_bedrock_region() -> String {
    DEFAULT_BEDROCK_REGION.to_owned()
}

fn default_bedrock_model_id() -> String {
    DEFAULT_BEDROCK_MODEL.to_owned()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidersConfig {
    #[serde(default)]
    pub bedrock: Option<BedrockProviderConfig>,
}

/// `[providers.bedrock]` provider table.
///
/// Equivalent to `[provider] kind = "bedrock"`, with defaults for `region`
/// (`us-east-1`) and `model_id` (`amazon.nova-micro-v1:0`). Credentials come
/// from `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN`,
/// or from `key_file` (two lines: access key id, secret access key; mode 0600).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BedrockProviderConfig {
    #[serde(default = "default_bedrock_region")]
    pub region: String,
    #[serde(default = "default_bedrock_model_id")]
    pub model_id: String,
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

impl Default for BedrockProviderConfig {
    fn default() -> Self {
        Self {
            region: default_bedrock_region(),
            model_id: default_bedrock_model_id(),
            key_file: None,
            ca_file: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub key_file: PathBuf,
    #[serde(default = "default_context_tokens")]
    pub context_tokens: usize,
    #[serde(default = "default_reserve_output_tokens")]
    pub reserve_output_tokens: usize,
    /// Optional base-URL preset for openai-compatible providers (`deepseek`,
    /// `openrouter`, ...). Fills `base_url` when it is empty or `"preset"`.
    #[serde(default)]
    pub preset: Option<String>,
    /// Optional environment variable holding the provider API key (alternative
    /// to reading `key_file`).
    #[serde(default)]
    pub key_env: Option<String>,
    /// Optional extra PEM trust root for a private provider endpoint.
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    /// Optional failover providers tried in order on transient failures.
    /// Accepts both `[[provider.fallback]]` and `fallbacks = [...]`.
    #[serde(default, rename = "fallback", alias = "fallbacks")]
    pub fallbacks: Vec<ProviderConfig>,
    /// AWS region for `kind = "bedrock"` (default `us-east-1`).
    #[serde(default)]
    pub region: Option<String>,
    /// Bedrock model id for `kind = "bedrock"` (default
    /// `amazon.nova-micro-v1:0`). `model` is also accepted.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Opt-in: this OpenAI-compatible provider accepts a `reasoning_effort`
    /// request field (used by `/think`). Default false so unknown endpoints
    /// never receive unsupported fields.
    #[serde(default)]
    pub supports_reasoning_effort: bool,
    /// Session-level reasoning effort applied at turn time (not persisted in
    /// config; `/think` writes the per-session state file).
    #[serde(skip)]
    pub reasoning_effort: Option<String>,
    /// Optional estimated price in micro-USD per million input tokens.
    #[serde(default)]
    pub price_input_micros_per_million: Option<u64>,
    /// Optional estimated price in micro-USD per million output tokens.
    #[serde(default)]
    pub price_output_micros_per_million: Option<u64>,
    /// Explicit vision input support override for inbound Telegram images.
    /// When unset, a conservative model-name heuristic is used.
    #[serde(default)]
    pub supports_vision: Option<bool>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: String::new(),
            base_url: String::new(),
            model: String::new(),
            key_file: PathBuf::new(),
            context_tokens: default_context_tokens(),
            reserve_output_tokens: default_reserve_output_tokens(),
            preset: None,
            key_env: None,
            ca_file: None,
            fallbacks: Vec::new(),
            region: None,
            model_id: None,
            supports_reasoning_effort: false,
            reasoning_effort: None,
            price_input_micros_per_million: None,
            price_output_micros_per_million: None,
            supports_vision: None,
        }
    }
}

impl Config {
    /// Whether the configured provider model accepts image input. Explicit
    /// `supports_vision` wins; otherwise the model name is matched against a
    /// conservative list of known vision-capable families.
    pub fn provider_supports_vision(&self) -> bool {
        if let Some(explicit) = self.provider.supports_vision {
            return explicit;
        }
        let model = self.provider.model.to_ascii_lowercase();
        let kind = self.provider.kind.to_ascii_lowercase();
        if kind == "gemini" {
            return true;
        }
        [
            "gpt-4o",
            "gpt-4.1",
            "gpt-4-turbo",
            "gpt-5",
            "claude",
            "gemini",
            "vision",
            "pixtral",
            "llava",
            "qwen-vl",
            "qwen2-vl",
            "qwen2.5-vl",
            "nova",
        ]
        .iter()
        .any(|needle| model.contains(needle))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub discord: Option<ChannelConfig>,
    #[serde(default)]
    pub slack: Option<ChannelConfig>,
    #[serde(default)]
    pub mattermost: Option<ChannelConfig>,
    #[serde(default)]
    pub matrix: Option<ChannelConfig>,
    #[serde(default)]
    pub whatsapp_cloud: Option<WhatsAppCloudConfig>,
    #[serde(default)]
    pub sms: Option<SmsConfig>,
    #[serde(default)]
    pub google_chat: Option<GoogleChatConfig>,
    #[serde(default)]
    pub line: Option<LineConfig>,
    #[serde(default)]
    pub teams: Option<TeamsConfig>,
    #[serde(default)]
    pub ntfy: Option<NtfyConfig>,
    #[serde(default)]
    pub irc: Option<IrcChannelConfig>,
    #[serde(default)]
    pub email: Option<EmailChannelConfig>,
    /// `[channels.telegram]`: optional Telegram channel behavior overrides.
    /// Telegram itself is always configured through the top-level `[telegram]`
    /// section; this table only tunes optional features.
    #[serde(default)]
    pub telegram: TelegramChannelConfig,
}

/// `[channels.telegram]`: optional Telegram response behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramChannelConfig {
    /// Reply to voice notes with synthesized speech (`sendVoice`) when voice
    /// is configured. Defaults to text replies.
    #[serde(default)]
    pub voice_replies: bool,
    /// Stream incremental progress edits while a Telegram turn runs.
    #[serde(default = "default_true")]
    pub streaming: bool,
    /// Streaming verbosity: `off`, `summary` (default) or `tools`.
    #[serde(default)]
    pub progress: pico_gateway::telegram::ProgressVerbosity,
}

impl Default for TelegramChannelConfig {
    fn default() -> Self {
        Self {
            voice_replies: false,
            streaming: true,
            progress: pico_gateway::telegram::ProgressVerbosity::Summary,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelConfig {
    pub token_file: PathBuf,
    pub owner_id: String,
    pub chat_id: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WhatsAppCloudConfig {
    pub phone_number_id: String,
    pub token_file: PathBuf,
    pub owner_id: String,
    pub chat_id: String,
    pub bind: String,
    pub path: String,
    pub secret_file: PathBuf,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmsConfig {
    pub account_sid: String,
    pub auth_token_file: PathBuf,
    pub from: String,
    pub owner_id: String,
    pub chat_id: String,
    pub bind: String,
    pub path: String,
    pub secret_file: PathBuf,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoogleChatConfig {
    pub token_file: PathBuf,
    pub owner_id: String,
    pub chat_id: String,
    pub bind: String,
    pub path: String,
    pub secret_file: PathBuf,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineConfig {
    pub channel_access_token_file: PathBuf,
    /// LINE channel secret; validated/read for enablement. Webhook HMAC
    /// signature verification is out of scope and shared-secret auth uses
    /// `secret_file`.
    pub channel_secret_file: PathBuf,
    pub owner_id: String,
    pub chat_id: String,
    pub bind: String,
    pub path: String,
    pub secret_file: PathBuf,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamsConfig {
    pub tenant_id: String,
    pub client_id: String,
    pub client_secret_file: PathBuf,
    pub owner_id: String,
    pub chat_id: String,
    pub bind: String,
    pub path: String,
    pub secret_file: PathBuf,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

fn default_ntfy_base_url() -> String {
    "https://ntfy.sh".to_string()
}

fn default_ntfy_owner() -> String {
    "ntfy".to_string()
}

fn default_ntfy_interval_secs() -> u64 {
    10
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NtfyConfig {
    #[serde(default = "default_ntfy_base_url")]
    pub base_url: String,
    pub topic: String,
    #[serde(default = "default_ntfy_owner")]
    pub owner_id: String,
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    #[serde(default = "default_ntfy_interval_secs")]
    pub interval_secs: u64,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

impl NtfyConfig {
    /// Effective ntfy server base URL, falling back to the public default.
    pub fn effective_base_url(&self) -> String {
        let trimmed = self.base_url.trim();
        if trimmed.is_empty() {
            default_ntfy_base_url()
        } else {
            trimmed.to_string()
        }
    }
}

fn default_irc_port() -> u16 {
    6667
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IrcChannelConfig {
    pub host: String,
    #[serde(default = "default_irc_port")]
    pub port: u16,
    pub nick: String,
    pub channels: Vec<String>,
    /// Optional authorized channel; defaults to the first `channels` entry.
    #[serde(default)]
    pub chat_id: Option<String>,
    pub owner_id: String,
    #[serde(default)]
    pub password_file: Option<PathBuf>,
}

impl IrcChannelConfig {
    /// Authorized chat/room id: explicit `chat_id` or the first channel.
    pub fn effective_chat_id(&self) -> Option<&str> {
        self.chat_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                self.channels
                    .first()
                    .map(String::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
    }
}

fn default_email_imap_port() -> u16 {
    993
}

fn default_email_smtp_port() -> u16 {
    587
}

fn default_email_mailbox() -> String {
    "INBOX".to_string()
}

fn default_email_interval_secs() -> u64 {
    30
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmailChannelConfig {
    pub imap_host: String,
    #[serde(default = "default_email_imap_port")]
    pub imap_port: u16,
    pub smtp_host: String,
    #[serde(default = "default_email_smtp_port")]
    pub smtp_port: u16,
    pub username: String,
    pub password_file: PathBuf,
    /// Outbound From address declared in configuration.
    pub from_address: String,
    /// Allowed inbound sender address.
    pub owner_id: String,
    /// Authorized chat/destination; defaults to `username`.
    #[serde(default)]
    pub chat_id: String,
    #[serde(default = "default_email_mailbox")]
    pub mailbox: String,
    #[serde(default = "default_email_interval_secs")]
    pub interval_secs: u64,
}

impl EmailChannelConfig {
    /// Effective chat id, defaulting to `username`.
    pub fn effective_chat_id(&self) -> String {
        let chat_id = self.chat_id.trim();
        if chat_id.is_empty() {
            self.username.trim().to_string()
        } else {
            chat_id.to_string()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    pub token_file: PathBuf,
    pub owner_id: i64,
    pub chat_id: i64,
    /// Optional Bot API base URL override (private proxy or local tests).
    #[serde(default)]
    pub base_url: Option<String>,
    /// Optional extra PEM trust root for a private Bot API proxy.
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    pub active_turns: usize,
    pub queue_depth: usize,
    pub turn_timeout_secs: u64,
    pub max_calls: usize,
    pub storage_mib: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            active_turns: 1,
            queue_depth: 16,
            turn_timeout_secs: 180,
            max_calls: 16,
            storage_mib: 64,
        }
    }
}

/// Search backend selection for the web tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebSearchKind {
    #[default]
    None,
    Searxng,
    Brave,
}

impl WebSearchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Searxng => "searxng",
            Self::Brave => "brave",
        }
    }
}

fn default_web_timeout_secs() -> u64 {
    10
}

fn default_web_max_bytes() -> usize {
    262_144
}

fn default_web_max_text_bytes() -> usize {
    16_384
}

fn default_terminal_timeout_secs() -> u64 {
    30
}

fn default_terminal_max_output_bytes() -> usize {
    16_384
}

/// Top-level `[tools]` section.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolsConfig {
    #[serde(default)]
    pub web: WebToolsConfig,
    #[serde(default)]
    pub terminal: TerminalToolsConfig,
    #[serde(default)]
    pub ssh: SshToolsConfig,
    #[serde(default)]
    pub subagent: SubagentConfig,
    #[serde(default)]
    pub browser: BrowserToolsConfig,
    #[serde(default)]
    pub documents: DocumentsToolsConfig,
    #[serde(default)]
    pub orchestra: OrchestraToolsConfig,
    /// Owner-configured tool names disabled for every turn (workspace policy
    /// still applies on top; disabling can only narrow what the model sees).
    #[serde(default)]
    pub disabled: Vec<String>,
    /// Read-only git status/diff tools.
    #[serde(default)]
    pub git: GitToolsConfig,
    /// Configured build/test command presets.
    #[serde(default)]
    pub presets: PresetsToolsConfig,
    /// Optional external/off-device runner diagnostic entry.
    #[serde(default)]
    pub runner: ExternalRunnerConfig,
    /// Declarative bounded pipelines (`[[tools.pipeline]]`).
    #[serde(default, rename = "pipeline")]
    pub pipelines: Vec<pico_tools::pipeline::Pipeline>,
}

/// `[tools.runner]`: optional isolated off-device runner metadata. The minimal
/// binary never embeds an interpreter; when unavailable, core turns continue
/// and `/tools` explains why the runner is unavailable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalRunnerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub command: Option<String>,
}

fn default_git_timeout_secs() -> u64 {
    15
}

fn default_git_max_output_bytes() -> usize {
    16_384
}

/// `[tools.git]`: read-only git status/diff tools. Git is only invoked when
/// enabled; no git implementation is shipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitToolsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_git_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_git_max_output_bytes")]
    pub max_output_bytes: usize,
}

impl Default for GitToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout_secs: default_git_timeout_secs(),
            max_output_bytes: default_git_max_output_bytes(),
        }
    }
}

fn default_preset_timeout_secs() -> u64 {
    120
}

fn default_preset_max_output_bytes() -> usize {
    16_384
}

/// One configured build/test command preset. `argv` is executed directly
/// without a shell; model input selects only the preset by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandPresetConfig {
    pub name: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default = "default_preset_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_preset_max_output_bytes")]
    pub max_output_bytes: usize,
}

/// `[tools.presets]`: configured build/test command presets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetsToolsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub commands: Vec<CommandPresetConfig>,
}

fn default_documents_max_bytes() -> usize {
    65_536
}

/// `[tools.documents]`: workspace document text extraction tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentsToolsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_documents_max_bytes")]
    pub max_bytes: usize,
}

impl Default for DocumentsToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_bytes: default_documents_max_bytes(),
        }
    }
}

fn default_orchestra_max_agents() -> usize {
    4
}

fn default_orchestra_max_parallel() -> usize {
    1
}

fn default_orchestra_mode() -> String {
    "parallel".to_string()
}

fn default_orchestra_failure_policy() -> String {
    "continue".to_string()
}

/// `[tools.orchestra]`: multi-agent delegation tool configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrchestraToolsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_orchestra_max_agents")]
    pub max_agents: usize,
    /// Maximum concurrent child runs. `1` is the minimal profile default;
    /// standard deployments opt into measured `2` or `4`.
    #[serde(default = "default_orchestra_max_parallel")]
    pub max_parallel: usize,
    #[serde(default = "default_orchestra_mode")]
    pub mode: String,
    #[serde(default = "default_orchestra_failure_policy")]
    pub failure_policy: String,
}

impl Default for OrchestraToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_agents: default_orchestra_max_agents(),
            max_parallel: default_orchestra_max_parallel(),
            mode: default_orchestra_mode(),
            failure_policy: default_orchestra_failure_policy(),
        }
    }
}

fn default_browser_cdp_url() -> String {
    "http://127.0.0.1:9222".to_string()
}

fn default_browser_max_text_bytes() -> usize {
    16_384
}

/// `[tools.browser]`: loopback Chrome DevTools Protocol tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserToolsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_browser_cdp_url")]
    pub cdp_url: String,
    #[serde(default = "default_browser_max_text_bytes")]
    pub max_text_bytes: usize,
}

impl Default for BrowserToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cdp_url: default_browser_cdp_url(),
            max_text_bytes: default_browser_max_text_bytes(),
        }
    }
}

fn default_subagent_max_turns() -> u32 {
    4
}

fn default_subagent_max_tool_calls() -> u32 {
    16
}

fn default_subagent_allowed_toolsets() -> Vec<String> {
    vec!["research".to_string(), "reviewer".to_string()]
}

/// `[tools.subagent]` section controlling the optional `delegate` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_subagent_max_turns")]
    pub max_turns: u32,
    #[serde(default = "default_subagent_max_tool_calls")]
    pub max_total_tool_calls: u32,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Additional typed toolsets beyond the always-available `read_only`
    /// (for example `research`, `reviewer`, or owner-approved `engineering`).
    #[serde(default = "default_subagent_allowed_toolsets")]
    pub allowed_toolsets: Vec<String>,
    /// Model ids a child may select. Empty means only the configured parent
    /// model is allowed.
    #[serde(default)]
    pub allowed_models: Vec<String>,
    /// Provider identities (`kind` or `preset`) a child may select. Empty means
    /// only the configured parent provider is allowed.
    #[serde(default)]
    pub allowed_providers: Vec<String>,
    /// Whether engineering children may keep configured MCP servers.
    #[serde(default)]
    pub allow_mcp: bool,
    /// Parent workspace subdirectory under which per-child confined directories
    /// are created (relative, no `..`). Defaults to `.picochili/agents`.
    #[serde(default)]
    pub child_root_subdir: Option<String>,
}

impl Default for SubagentConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_turns: default_subagent_max_turns(),
            max_total_tool_calls: default_subagent_max_tool_calls(),
            allowed_tools: Vec::new(),
            allowed_toolsets: default_subagent_allowed_toolsets(),
            allowed_models: Vec::new(),
            allowed_providers: Vec::new(),
            allow_mcp: false,
            child_root_subdir: None,
        }
    }
}

/// `[tools.web]` section controlling `web_fetch` / `web_search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebToolsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub search: WebSearchKind,
    #[serde(default)]
    pub searxng_url: Option<String>,
    #[serde(default)]
    pub brave_api_key_file: Option<PathBuf>,
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    #[serde(default = "default_web_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_web_max_bytes")]
    pub max_bytes: usize,
    #[serde(default = "default_web_max_text_bytes")]
    pub max_text_bytes: usize,
    #[serde(default)]
    pub allow_private: bool,
}

impl Default for WebToolsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            search: WebSearchKind::None,
            searxng_url: None,
            brave_api_key_file: None,
            ca_file: None,
            timeout_secs: default_web_timeout_secs(),
            max_bytes: default_web_max_bytes(),
            max_text_bytes: default_web_max_text_bytes(),
            allow_private: false,
        }
    }
}

/// `[tools.terminal]` section controlling the approval-gated `terminal` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalToolsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub allow_commands: Vec<String>,
    #[serde(default = "default_terminal_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_terminal_max_output_bytes")]
    pub max_output_bytes: usize,
    #[serde(default)]
    pub cwd_subdir: Option<String>,
    /// Opt-in shell mode: run `command` through `/bin/sh -c` (pipes,
    /// redirection, expansion) instead of the argv allowlist. Still requires
    /// `enabled = true` and owner approval, workspace-confined cwd, cleared
    /// environment, timeout and bounded output.
    #[serde(default = "default_true")]
    pub shell: bool,
}

impl Default for TerminalToolsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_commands: Vec::new(),
            timeout_secs: default_terminal_timeout_secs(),
            max_output_bytes: default_terminal_max_output_bytes(),
            cwd_subdir: None,
            shell: true,
        }
    }
}

fn default_ssh_timeout_secs() -> u64 {
    15
}

fn default_ssh_max_output_bytes() -> usize {
    16_384
}

/// `[tools.ssh]` section controlling the approval-gated `ssh_exec` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshToolsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub known_hosts_file: Option<PathBuf>,
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    #[serde(default = "default_ssh_max_output_bytes")]
    pub max_output_bytes: usize,
    #[serde(default = "default_ssh_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for SshToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            known_hosts_file: None,
            key_file: None,
            max_output_bytes: default_ssh_max_output_bytes(),
            timeout_secs: default_ssh_timeout_secs(),
        }
    }
}

impl McpConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        let enabled = self.enabled_servers();
        if enabled.len() > 4 {
            return Err(validation(format!(
                "mcp supports at most 4 enabled servers (got {})",
                enabled.len()
            )));
        }
        let mut names = std::collections::BTreeSet::new();
        for (index, server) in self.servers.iter().enumerate() {
            let name = server.name.trim();
            if name.is_empty() {
                return Err(validation(format!(
                    "mcp.server[{index}].name must not be empty"
                )));
            }
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(validation(format!(
                    "mcp.server[{index}].name `{name}` must contain only ASCII letters, digits, `-` or `_`"
                )));
            }
            if !names.insert(name.to_string()) {
                return Err(validation(format!("duplicate mcp.server name `{name}`")));
            }
            if server.timeout_secs == 0 || server.timeout_secs > 300 {
                return Err(validation(format!(
                    "mcp.server[{index}].timeout_secs must be between 1 and 300"
                )));
            }
            match server.normalized_transport().as_str() {
                "stdio" => {
                    let command = server
                        .command
                        .as_deref()
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .ok_or_else(|| {
                            validation(format!(
                                "mcp.server[{index}] transport `stdio` requires `command`"
                            ))
                        })?;
                    if command.contains('\0') {
                        return Err(validation(format!(
                            "mcp.server[{index}].command must not contain NUL"
                        )));
                    }
                }
                "http" => {
                    let url = server
                        .url
                        .as_deref()
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .ok_or_else(|| {
                            validation(format!(
                                "mcp.server[{index}] transport `http` requires `url`"
                            ))
                        })?;
                    validate_provider_url(url, &format!("mcp.server[{index}].url"))?;
                    if server
                        .token_file
                        .as_ref()
                        .is_some_and(|path| path.as_os_str().is_empty())
                    {
                        return Err(validation(format!(
                            "mcp.server[{index}].token_file must not be empty"
                        )));
                    }
                }
                other => {
                    return Err(validation(format!(
                        "mcp.server[{index}].transport must be `stdio` or `http`, got `{other}`"
                    )))
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    pub alias: String,
    pub url: String,
    pub node: String,
    pub ca_file: PathBuf,
    pub token_file: PathBuf,
    pub interval_secs: u64,
    pub failures_to_open: u32,
    pub successes_to_close: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTurnsStatus {
    Enabled,
    DisabledMissingKeyFile,
}

impl ModelTurnsStatus {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::DisabledMissingKeyFile => "disabled (missing provider key file)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Io { path: PathBuf, reason: String },
    Parse { message: String },
    Validation { message: String },
    Placeholder { field: &'static str, detail: String },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, reason } => {
                write!(f, "cannot read config {}: {reason}", path.display())
            }
            Self::Parse { message } => write!(f, "invalid config: {message}"),
            Self::Validation { message } => write!(f, "invalid config: {message}"),
            Self::Placeholder { field, detail } => {
                write!(
                    f,
                    "placeholder endpoint rejected in production: {field} {detail}"
                )
            }
        }
    }
}

impl std::error::Error for ConfigError {}

fn validation(message: impl Into<String>) -> ConfigError {
    ConfigError::Validation {
        message: message.into(),
    }
}

/// Returns the HTTPS host portion of a URL, rejecting non-HTTPS or malformed
/// URLs without needing a URL-parsing dependency.
pub fn https_host(url: &str) -> Result<String, String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "must use https://".to_string())?;
    if rest.is_empty() {
        return Err("missing host".into());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("missing host".into());
    }
    if authority.contains('@') {
        return Err("must not contain URL userinfo".into());
    }
    if authority.chars().any(|c| c.is_whitespace()) {
        return Err("contains whitespace".into());
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| "unterminated IPv6 host".to_string())?;
        let host = &rest[..end];
        let tail = &rest[end + 1..];
        if !tail.is_empty() {
            let port = tail
                .strip_prefix(':')
                .ok_or_else(|| "unexpected characters after IPv6 host".to_string())?;
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return Err("invalid port".into());
            }
        }
        host
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => {
                if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                    return Err("invalid port".into());
                }
                host
            }
            None => authority,
        }
    };
    if host.is_empty() {
        return Err("missing host".into());
    }
    Ok(host.to_ascii_lowercase())
}

pub fn is_placeholder_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host == "invalid"
        || host == "test"
        || host.ends_with(".invalid")
        || host.ends_with(".example")
        || host.ends_with(".test")
        || host == "example.com"
        || host.ends_with(".example.com")
        || host == "example.org"
        || host.ends_with(".example.org")
        || host == "example.net"
        || host.ends_with(".example.net")
}

fn normalize_bedrock_provider(provider: &mut ProviderConfig) {
    if normalize_provider_kind(&provider.kind) != "bedrock" {
        return;
    }
    provider.region = Some(provider.effective_region());
    let model_id = provider.effective_model_id();
    provider.model = model_id.clone();
    provider.model_id = Some(model_id);
}

fn is_placeholder_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model == "replace-with-tested-model"
        || model.starts_with("replace-with-")
        || model.contains("placeholder")
        || model.is_empty()
}

/// Normalize a provider kind to its canonical lowercase form.
pub fn normalize_provider_kind(kind: &str) -> String {
    kind.trim().to_ascii_lowercase()
}

/// Default base URL for the OpenAI Codex (ChatGPT OAuth) responses endpoint.
pub const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// Default model for the OpenAI Codex provider.
pub const DEFAULT_CODEX_MODEL: &str = "gpt-5.1-codex";
/// Token store key / OAuth provider name for OpenAI Codex.
pub const CODEX_TOKEN_KEY: &str = "openai-codex";

/// Whether this provider uses the stored OpenAI Codex OAuth token, either with
/// `kind = "openai-codex"` or `preset = "openai-codex"`.
pub fn is_codex_provider(provider: &ProviderConfig) -> bool {
    if normalize_provider_kind(&provider.kind) == "openai-codex" {
        return true;
    }
    normalize_provider_kind(&provider.kind) == "openai-compatible"
        && provider
            .preset
            .as_deref()
            .map(str::trim)
            .is_some_and(|name| name.eq_ignore_ascii_case("openai-codex"))
}

fn validate_bedrock_region(region: &str) -> Result<(), ConfigError> {
    if region.trim().is_empty() {
        return Err(validation("provider.region must not be empty"));
    }
    if region.len() > 64
        || !region
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(validation(
            "provider.region must contain only ASCII letters, digits and hyphens",
        ));
    }
    Ok(())
}

/// Validate an HTTP(S) URL, allowing plain HTTP only for loopback endpoints
/// (local model servers such as Ollama/LM Studio).
fn validate_provider_url(url: &str, context: &str) -> Result<(), ConfigError> {
    if let Some(rest) = url.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let loopback = authority == "127.0.0.1"
            || authority.starts_with("127.0.0.1:")
            || authority == "localhost"
            || authority.starts_with("localhost:")
            || authority == "[::1]"
            || authority.starts_with("[::1]:");
        if loopback {
            return Ok(());
        }
        return Err(validation(format!("{context} must use https://")));
    }
    https_host(url).map_err(|reason| validation(format!("{context} {reason}")))?;
    Ok(())
}

/// Validate a loopback `http://` or `ws://` URL used by local-only tools.
fn validate_loopback_tool_url(url: &str, context: &str) -> Result<(), ConfigError> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("ws://"))
        .ok_or_else(|| validation(format!("{context} must be a loopback http:// or ws:// URL")))?;
    if rest.is_empty() || rest.contains(['?', '#']) {
        return Err(validation(format!("{context} is not a valid URL")));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains(' ') {
        return Err(validation(format!("{context} is not a valid URL")));
    }
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| validation(format!("{context} has an unterminated IPv6 host")))?;
        &after_bracket[..end]
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let loopback = host == "127.0.0.1"
        || host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("::1");
    if !loopback {
        return Err(validation(format!(
            "{context} must use a loopback host (127.0.0.1, localhost or ::1)"
        )));
    }
    Ok(())
}

impl ProviderConfig {
    /// Resolve the effective provider base URL, applying presets.
    pub fn effective_base_url(&self) -> Result<String, ConfigError> {
        let kind = normalize_provider_kind(&self.kind);
        if !matches!(
            kind.as_str(),
            "openai-compatible" | "anthropic" | "gemini" | "xai-oauth" | "openai-codex" | "bedrock"
        ) {
            return Err(validation(format!(
                "provider.kind must be `openai-compatible`, `anthropic`, `gemini`, `xai-oauth`, `openai-codex` or `bedrock`, got `{}`",
                self.kind
            )));
        }
        if kind == "bedrock" {
            if self
                .preset
                .as_deref()
                .map(str::trim)
                .is_some_and(|name| !name.is_empty())
            {
                return Err(validation(
                    "provider.preset is not valid for provider.kind `bedrock`",
                ));
            }
            let base = self.base_url.trim();
            if !base.is_empty() && !base.eq_ignore_ascii_case("preset") {
                return Err(validation(
                    "provider.base_url is not used with provider.kind `bedrock`",
                ));
            }
            let region = self.effective_region();
            return Ok(format!("https://bedrock-runtime.{region}.amazonaws.com"));
        }
        if kind == "openai-codex" {
            let base = self.base_url.trim();
            if base.is_empty() || base.eq_ignore_ascii_case("preset") {
                return Ok(DEFAULT_CODEX_BASE_URL.to_string());
            }
            return Ok(self.base_url.clone());
        }
        if kind == "xai-oauth" {
            let base = self.base_url.trim();
            if base.is_empty() || base.eq_ignore_ascii_case("preset") {
                let name = self
                    .preset
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .unwrap_or("xai");
                let url = pico_wire::presets::openai_compatible_preset(name).ok_or_else(|| {
                    validation(format!("unknown provider.preset `{name}` for xai-oauth"))
                })?;
                return Ok(url.to_string());
            }
            return Ok(self.base_url.clone());
        }
        let base = self.base_url.trim();
        let use_preset = base.is_empty() || base.eq_ignore_ascii_case("preset");
        let preset = self
            .preset
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        if kind == "openai-compatible"
            && preset.is_some_and(|name| name.eq_ignore_ascii_case("openai-codex"))
        {
            let base = self.base_url.trim();
            if base.is_empty() || base.eq_ignore_ascii_case("preset") {
                return Ok(DEFAULT_CODEX_BASE_URL.to_string());
            }
            return Ok(self.base_url.clone());
        }
        if preset.is_some() && kind != "openai-compatible" {
            return Err(validation(
                "provider.preset is only valid for provider.kind `openai-compatible`",
            ));
        }
        if use_preset {
            let Some(name) = preset else {
                return Err(validation(
                    "provider.base_url is required unless provider.preset is set",
                ));
            };
            let url = pico_wire::presets::openai_compatible_preset(name)
                .ok_or_else(|| validation(format!("unknown provider.preset `{name}`")))?;
            return Ok(url.to_string());
        }
        Ok(self.base_url.clone())
    }

    /// Effective AWS region for `kind = "bedrock"`.
    pub fn effective_region(&self) -> String {
        self.region
            .as_deref()
            .map(str::trim)
            .filter(|region| !region.is_empty())
            .unwrap_or(DEFAULT_BEDROCK_REGION)
            .to_owned()
    }

    /// Effective Bedrock model id for `kind = "bedrock"`.
    pub fn effective_model_id(&self) -> String {
        self.model_id
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .or_else(|| {
                let model = self.model.trim();
                if model.is_empty() {
                    None
                } else {
                    Some(model)
                }
            })
            .unwrap_or(DEFAULT_BEDROCK_MODEL)
            .to_owned()
    }

    /// Credential source for Bedrock without exposing any credential values:
    /// `"env"`, `"file"` or `"missing"`.
    pub fn bedrock_credentials_source(&self) -> &'static str {
        if pico_wire::bedrock::credentials_from_env().is_ok() {
            return "env";
        }
        if !self.key_file.as_os_str().is_empty()
            && pico_wire::bedrock::credentials_from_key_file(&self.key_file).is_ok()
        {
            return "file";
        }
        "missing"
    }
}

impl ChannelConfig {
    /// Resolve the channel base URL, filling known defaults at wiring time.
    pub fn effective_base_url(&self, channel: &str) -> Result<String, ConfigError> {
        let explicit = self
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        match channel {
            "discord" => Ok(explicit.unwrap_or("https://discord.com").to_string()),
            "slack" => Ok(explicit.unwrap_or("https://slack.com/api").to_string()),
            "mattermost" => explicit
                .map(str::to_string)
                .ok_or_else(|| validation("channels.mattermost.base_url is required")),
            "matrix" => explicit
                .map(str::to_string)
                .ok_or_else(|| validation("channels.matrix.base_url is required")),
            other => Err(validation(format!("unknown channel `{other}`"))),
        }
    }
}

impl ToolsConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        let web = &self.web;
        if web.timeout_secs == 0 {
            return Err(validation("tools.web.timeout_secs must be at least 1"));
        }
        if web.max_bytes == 0 {
            return Err(validation("tools.web.max_bytes must be at least 1"));
        }
        if web.max_text_bytes == 0 {
            return Err(validation("tools.web.max_text_bytes must be at least 1"));
        }
        if let Some(path) = &web.brave_api_key_file {
            if path.as_os_str().is_empty() {
                return Err(validation(
                    "tools.web.brave_api_key_file must not be an empty path",
                ));
            }
        }
        if let Some(path) = &web.ca_file {
            if path.as_os_str().is_empty() {
                return Err(validation("tools.web.ca_file must not be an empty path"));
            }
        }
        match web.search {
            WebSearchKind::None => {}
            WebSearchKind::Searxng => {
                let url = web
                    .searxng_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                    .ok_or_else(|| {
                        validation(
                            "tools.web.searxng_url is required when tools.web.search = \"searxng\"",
                        )
                    })?;
                validate_provider_url(url, "tools.web.searxng_url")?;
            }
            WebSearchKind::Brave => {
                if web
                    .brave_api_key_file
                    .as_ref()
                    .is_none_or(|path| path.as_os_str().is_empty())
                {
                    return Err(validation(
                        "tools.web.brave_api_key_file is required when tools.web.search = \"brave\"",
                    ));
                }
            }
        }

        let terminal = &self.terminal;
        if terminal.timeout_secs == 0 {
            return Err(validation("tools.terminal.timeout_secs must be at least 1"));
        }
        if terminal.max_output_bytes == 0 {
            return Err(validation(
                "tools.terminal.max_output_bytes must be at least 1",
            ));
        }
        let ssh = &self.ssh;
        if ssh.timeout_secs == 0 {
            return Err(validation("tools.ssh.timeout_secs must be at least 1"));
        }
        if ssh.max_output_bytes == 0 {
            return Err(validation("tools.ssh.max_output_bytes must be at least 1"));
        }
        if ssh
            .known_hosts_file
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(validation(
                "tools.ssh.known_hosts_file must not be an empty path",
            ));
        }
        if ssh
            .key_file
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(validation("tools.ssh.key_file must not be an empty path"));
        }
        if ssh.enabled {
            if ssh.known_hosts_file.is_none() {
                return Err(validation(
                    "tools.ssh.known_hosts_file is required when tools.ssh.enabled = true",
                ));
            }
            if ssh.key_file.is_none() {
                return Err(validation(
                    "tools.ssh.key_file is required when tools.ssh.enabled = true",
                ));
            }
        }
        let subagent = &self.subagent;
        if subagent.max_turns == 0 {
            return Err(validation("tools.subagent.max_turns must be at least 1"));
        }
        if subagent.max_total_tool_calls == 0 {
            return Err(validation(
                "tools.subagent.max_total_tool_calls must be at least 1",
            ));
        }
        for (index, tool) in subagent.allowed_tools.iter().enumerate() {
            if tool.trim().is_empty() {
                return Err(validation(format!(
                    "tools.subagent.allowed_tools[{index}] must not be empty"
                )));
            }
        }
        for (index, toolset) in subagent.allowed_toolsets.iter().enumerate() {
            if pico_agent::subagent::AgentToolset::parse(toolset).is_none() {
                return Err(validation(format!(
                    "tools.subagent.allowed_toolsets[{index}] must be one of read_only, research, reviewer, engineering"
                )));
            }
        }
        for (index, model) in subagent.allowed_models.iter().enumerate() {
            if model.trim().is_empty() || model.len() > 128 || model.contains('\0') {
                return Err(validation(format!(
                    "tools.subagent.allowed_models[{index}] must be a non-empty model id (<= 128 bytes, no NUL)"
                )));
            }
        }
        for (index, provider) in subagent.allowed_providers.iter().enumerate() {
            if provider.trim().is_empty() || provider.len() > 128 || provider.contains('\0') {
                return Err(validation(format!(
                    "tools.subagent.allowed_providers[{index}] must be a non-empty provider identity (<= 128 bytes, no NUL)"
                )));
            }
        }
        if let Some(subdir) = &subagent.child_root_subdir {
            pico_agent::subagent::validate_relative_subdir(
                "tools.subagent.child_root_subdir",
                subdir,
            )
            .map_err(validation)?;
        }
        for (index, command) in terminal.allow_commands.iter().enumerate() {
            if command.trim().is_empty() {
                return Err(validation(format!(
                    "tools.terminal.allow_commands[{index}] must not be empty"
                )));
            }
        }
        let browser = &self.browser;
        if browser.max_text_bytes == 0 {
            return Err(validation(
                "tools.browser.max_text_bytes must be at least 1",
            ));
        }
        validate_loopback_tool_url(&browser.cdp_url, "tools.browser.cdp_url")?;
        let documents = &self.documents;
        if documents.max_bytes == 0 {
            return Err(validation("tools.documents.max_bytes must be at least 1"));
        }
        let orchestra = &self.orchestra;
        if orchestra.max_agents == 0 || orchestra.max_agents > 8 {
            return Err(validation(
                "tools.orchestra.max_agents must be between 1 and 8",
            ));
        }
        if !matches!(orchestra.max_parallel, 1 | 2 | 4) {
            return Err(validation(
                "tools.orchestra.max_parallel must be 1 (minimal) or an opt-in 2/4 (standard)",
            ));
        }
        if orchestra.mode != "parallel" && orchestra.mode != "sequential" {
            return Err(validation(
                "tools.orchestra.mode must be \"parallel\" or \"sequential\"",
            ));
        }
        if orchestra.failure_policy != "continue" && orchestra.failure_policy != "fail_fast" {
            return Err(validation(
                "tools.orchestra.failure_policy must be \"continue\" or \"fail_fast\"",
            ));
        }
        if let Some(cwd) = &terminal.cwd_subdir {
            let trimmed = cwd.trim();
            if trimmed.is_empty() {
                return Err(validation("tools.terminal.cwd_subdir must not be empty"));
            }
            if trimmed.contains('\0') {
                return Err(validation("tools.terminal.cwd_subdir must not contain NUL"));
            }
            let path = Path::new(trimmed);
            if path.is_absolute()
                || path
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
            {
                return Err(validation(
                    "tools.terminal.cwd_subdir must be a relative path without `..`",
                ));
            }
        }
        let mut disabled_names = std::collections::BTreeSet::new();
        for (index, name) in self.disabled.iter().enumerate() {
            if name.trim().is_empty() {
                return Err(validation(format!(
                    "tools.disabled[{index}] must not be empty"
                )));
            }
            if name != name.trim() || !pico_tools::registry::is_known_tool_name(name) {
                return Err(validation(format!(
                    "tools.disabled[{index}] `{name}` is not a known safe tool name"
                )));
            }
            if !disabled_names.insert(name.clone()) {
                return Err(validation(format!(
                    "tools.disabled contains duplicate name `{name}`"
                )));
            }
        }
        if let Some(command) = &self.runner.command {
            if command.trim().is_empty() {
                return Err(validation(
                    "tools.runner.command must not be empty when set",
                ));
            }
        }
        let visible: Vec<String> = pico_tools::registry::builtin_metadata()
            .into_iter()
            .map(|meta| meta.name)
            .collect();
        let mut pipeline_names = std::collections::BTreeSet::new();
        for (index, pipeline) in self.pipelines.iter().enumerate() {
            pico_tools::pipeline::validate_pipeline(pipeline, &visible).map_err(|err| {
                validation(format!(
                    "tools.pipeline[{index}] ({}): {err}",
                    pipeline.name
                ))
            })?;
            if !pipeline_names.insert(pipeline.name.clone()) {
                return Err(validation(format!(
                    "tools.pipeline contains duplicate name `{}`",
                    pipeline.name
                )));
            }
        }
        if self.git.timeout_secs == 0 {
            return Err(validation("tools.git.timeout_secs must be at least 1"));
        }
        if self.git.max_output_bytes == 0 {
            return Err(validation("tools.git.max_output_bytes must be at least 1"));
        }
        if self.presets.enabled && self.presets.commands.is_empty() {
            return Err(validation(
                "tools.presets.commands must not be empty when tools.presets.enabled = true",
            ));
        }
        let mut preset_names = std::collections::BTreeSet::new();
        for (index, preset) in self.presets.commands.iter().enumerate() {
            if preset.name.trim().is_empty()
                || preset.name.len() > 64
                || !preset
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(validation(format!(
                    "tools.presets.commands[{index}].name must be 1..=64 safe characters"
                )));
            }
            if !preset_names.insert(preset.name.clone()) {
                return Err(validation(format!(
                    "tools.presets.commands contains duplicate name `{}`",
                    preset.name
                )));
            }
            if preset.argv.is_empty() || preset.argv[0].trim().is_empty() {
                return Err(validation(format!(
                    "tools.presets.commands[{index}].argv must not be empty"
                )));
            }
            for arg in &preset.argv {
                if arg.contains('\0') {
                    return Err(validation(format!(
                        "tools.presets.commands[{index}].argv must not contain NUL"
                    )));
                }
            }
            if preset.timeout_secs == 0 {
                return Err(validation(format!(
                    "tools.presets.commands[{index}].timeout_secs must be at least 1"
                )));
            }
            if preset.max_output_bytes == 0 {
                return Err(validation(format!(
                    "tools.presets.commands[{index}].max_output_bytes must be at least 1"
                )));
            }
            if let Some(workdir) = &preset.workdir {
                let trimmed = workdir.trim();
                if trimmed.is_empty()
                    || trimmed.contains('\0')
                    || Path::new(trimmed).is_absolute()
                    || Path::new(trimmed)
                        .components()
                        .any(|component| matches!(component, std::path::Component::ParentDir))
                {
                    return Err(validation(format!(
                        "tools.presets.commands[{index}].workdir must be a relative path without `..`"
                    )));
                }
            }
        }
        Ok(())
    }
}

impl ChannelsConfig {
    /// Names of the configured optional chat channels in stable order.
    pub fn enabled_names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.discord.is_some() {
            names.push("discord");
        }
        if self.slack.is_some() {
            names.push("slack");
        }
        if self.mattermost.is_some() {
            names.push("mattermost");
        }
        if self.matrix.is_some() {
            names.push("matrix");
        }
        if self.whatsapp_cloud.is_some() {
            names.push("whatsapp_cloud");
        }
        if self.sms.is_some() {
            names.push("sms");
        }
        if self.google_chat.is_some() {
            names.push("google_chat");
        }
        if self.line.is_some() {
            names.push("line");
        }
        if self.teams.is_some() {
            names.push("teams");
        }
        if self.ntfy.is_some() {
            names.push("ntfy");
        }
        if self.irc.is_some() {
            names.push("irc");
        }
        if self.email.is_some() {
            names.push("email");
        }
        names
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let entries: [(&str, &Option<ChannelConfig>); 4] = [
            ("discord", &self.discord),
            ("slack", &self.slack),
            ("mattermost", &self.mattermost),
            ("matrix", &self.matrix),
        ];
        for (name, channel) in entries {
            let Some(channel) = channel else {
                continue;
            };
            if channel.token_file.as_os_str().is_empty() {
                return Err(validation(format!(
                    "channels.{name}.token_file must not be empty"
                )));
            }
            if channel.owner_id.trim().is_empty() {
                return Err(validation(format!(
                    "channels.{name}.owner_id must not be empty"
                )));
            }
            if channel.chat_id.trim().is_empty() {
                return Err(validation(format!(
                    "channels.{name}.chat_id must not be empty"
                )));
            }
            let base = channel.effective_base_url(name)?;
            validate_provider_url(&base, &format!("channels.{name}.base_url"))?;
        }

        if let Some(channel) = &self.whatsapp_cloud {
            validate_webhook_channel(
                "whatsapp_cloud",
                &channel.token_file,
                &channel.secret_file,
                &channel.owner_id,
                &channel.chat_id,
                &channel.bind,
                &channel.path,
            )?;
            if channel.phone_number_id.trim().is_empty() {
                return Err(validation(
                    "channels.whatsapp_cloud.phone_number_id must not be empty",
                ));
            }
        }
        if let Some(channel) = &self.sms {
            validate_webhook_channel(
                "sms",
                &channel.auth_token_file,
                &channel.secret_file,
                &channel.owner_id,
                &channel.chat_id,
                &channel.bind,
                &channel.path,
            )?;
            if channel.account_sid.trim().is_empty() {
                return Err(validation("channels.sms.account_sid must not be empty"));
            }
            if channel.from.trim().is_empty() {
                return Err(validation("channels.sms.from must not be empty"));
            }
        }
        if let Some(channel) = &self.google_chat {
            validate_webhook_channel(
                "google_chat",
                &channel.token_file,
                &channel.secret_file,
                &channel.owner_id,
                &channel.chat_id,
                &channel.bind,
                &channel.path,
            )?;
        }
        if let Some(channel) = &self.line {
            validate_webhook_channel(
                "line",
                &channel.channel_access_token_file,
                &channel.secret_file,
                &channel.owner_id,
                &channel.chat_id,
                &channel.bind,
                &channel.path,
            )?;
            if channel.channel_secret_file.as_os_str().is_empty() {
                return Err(validation(
                    "channels.line.channel_secret_file must not be empty",
                ));
            }
        }
        if let Some(channel) = &self.teams {
            validate_webhook_channel(
                "teams",
                &channel.client_secret_file,
                &channel.secret_file,
                &channel.owner_id,
                &channel.chat_id,
                &channel.bind,
                &channel.path,
            )?;
            if channel.tenant_id.trim().is_empty() {
                return Err(validation("channels.teams.tenant_id must not be empty"));
            }
            if channel.client_id.trim().is_empty() {
                return Err(validation("channels.teams.client_id must not be empty"));
            }
        }
        if let Some(ntfy) = &self.ntfy {
            if ntfy.topic.trim().is_empty() {
                return Err(validation("channels.ntfy.topic must not be empty"));
            }
            if ntfy.owner_id.trim().is_empty() {
                return Err(validation("channels.ntfy.owner_id must not be empty"));
            }
            if ntfy.interval_secs == 0 {
                return Err(validation("channels.ntfy.interval_secs must be at least 1"));
            }
            if let Some(token_file) = &ntfy.token_file {
                if token_file.as_os_str().is_empty() {
                    return Err(validation(
                        "channels.ntfy.token_file must not be an empty path",
                    ));
                }
            }
            validate_provider_url(&ntfy.effective_base_url(), "channels.ntfy.base_url")?;
        }
        if let Some(irc) = &self.irc {
            if irc.host.trim().is_empty() {
                return Err(validation("channels.irc.host must not be empty"));
            }
            if irc.port == 0 {
                return Err(validation("channels.irc.port must be non-zero"));
            }
            if irc.nick.trim().is_empty() {
                return Err(validation("channels.irc.nick must not be empty"));
            }
            if irc.owner_id.trim().is_empty() {
                return Err(validation("channels.irc.owner_id must not be empty"));
            }
            if irc.channels.is_empty() {
                return Err(validation(
                    "channels.irc.channels must contain at least one channel",
                ));
            }
            for (index, channel) in irc.channels.iter().enumerate() {
                if channel.trim().is_empty() {
                    return Err(validation(format!(
                        "channels.irc.channels[{index}] must not be empty"
                    )));
                }
            }
            if irc
                .chat_id
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
            {
                return Err(validation("channels.irc.chat_id must not be empty"));
            }
            if irc
                .password_file
                .as_ref()
                .is_some_and(|path| path.as_os_str().is_empty())
            {
                return Err(validation(
                    "channels.irc.password_file must not be an empty path",
                ));
            }
        }
        if let Some(email) = &self.email {
            if email.imap_host.trim().is_empty() {
                return Err(validation("channels.email.imap_host must not be empty"));
            }
            if email.imap_port == 0 {
                return Err(validation("channels.email.imap_port must be non-zero"));
            }
            if email.smtp_host.trim().is_empty() {
                return Err(validation("channels.email.smtp_host must not be empty"));
            }
            if email.smtp_port == 0 {
                return Err(validation("channels.email.smtp_port must be non-zero"));
            }
            if email.username.trim().is_empty() {
                return Err(validation("channels.email.username must not be empty"));
            }
            if email.password_file.as_os_str().is_empty() {
                return Err(validation("channels.email.password_file must not be empty"));
            }
            if email.from_address.trim().is_empty() {
                return Err(validation("channels.email.from_address must not be empty"));
            }
            if email.owner_id.trim().is_empty() {
                return Err(validation("channels.email.owner_id must not be empty"));
            }
            if email.mailbox.trim().is_empty() {
                return Err(validation("channels.email.mailbox must not be empty"));
            }
            if email.interval_secs == 0 {
                return Err(validation(
                    "channels.email.interval_secs must be at least 1",
                ));
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_webhook_channel(
    name: &str,
    token_file: &Path,
    secret_file: &Path,
    owner_id: &str,
    chat_id: &str,
    bind: &str,
    path: &str,
) -> Result<(), ConfigError> {
    if token_file.as_os_str().is_empty() {
        return Err(validation(format!(
            "channels.{name} token/secret file path must not be empty"
        )));
    }
    if secret_file.as_os_str().is_empty() {
        return Err(validation(format!(
            "channels.{name}.secret_file must not be empty"
        )));
    }
    if owner_id.trim().is_empty() {
        return Err(validation(format!(
            "channels.{name}.owner_id must not be empty"
        )));
    }
    if chat_id.trim().is_empty() {
        return Err(validation(format!(
            "channels.{name}.chat_id must not be empty"
        )));
    }
    if bind.trim().is_empty() {
        return Err(validation(format!(
            "channels.{name}.bind must not be empty"
        )));
    }
    if path.trim().is_empty() || !path.starts_with('/') {
        return Err(validation(format!(
            "channels.{name}.path must start with '/'"
        )));
    }
    Ok(())
}

impl Config {
    /// Parse and semantically validate a TOML configuration string.
    /// Placeholder endpoint rejection is a separate production check so the
    /// spec's example configuration remains parseable for tooling/tests.
    pub fn parse_str(input: &str) -> Result<Self, ConfigError> {
        let mut config: Config = toml::from_str(input).map_err(|error| ConfigError::Parse {
            message: error.to_string(),
        })?;
        config.apply_provider_tables()?;
        config.normalize_bedrock_providers();
        config.validate()?;
        Ok(config)
    }

    fn apply_provider_tables(&mut self) -> Result<(), ConfigError> {
        let Some(bedrock) = self.providers.bedrock.clone() else {
            return Ok(());
        };
        if !self.provider.kind.trim().is_empty() {
            return Err(validation(
                "specify either [provider] or [providers.bedrock], not both",
            ));
        }
        self.provider = ProviderConfig {
            kind: "bedrock".to_owned(),
            base_url: String::new(),
            model: String::new(),
            key_file: bedrock.key_file.unwrap_or_default(),
            context_tokens: default_context_tokens(),
            reserve_output_tokens: default_reserve_output_tokens(),
            preset: None,
            key_env: None,
            ca_file: bedrock.ca_file,
            fallbacks: Vec::new(),
            region: Some(bedrock.region),
            model_id: Some(bedrock.model_id),
            supports_reasoning_effort: false,
            reasoning_effort: None,
            price_input_micros_per_million: None,
            price_output_micros_per_million: None,
            supports_vision: None,
        };
        Ok(())
    }

    fn normalize_bedrock_providers(&mut self) {
        normalize_bedrock_provider(&mut self.provider);
        for fallback in &mut self.provider.fallbacks {
            normalize_bedrock_provider(fallback);
        }
    }

    /// OAuth token store path under `data_dir/oauth/tokens.json`.
    pub fn oauth_token_store_path(&self) -> PathBuf {
        self.data_dir.join("oauth").join("tokens.json")
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let input = std::fs::read_to_string(path).map_err(|error| ConfigError::Io {
            path: path.to_path_buf(),
            reason: error.kind().to_string(),
        })?;
        Self::parse_str(&input)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.schema_version != 1 {
            return Err(validation(format!(
                "schema_version must be 1, got {}",
                self.schema_version
            )));
        }
        if self.data_dir.as_os_str().is_empty() {
            return Err(validation("data_dir must not be empty"));
        }
        if self.workspace.as_os_str().is_empty() {
            return Err(validation("workspace must not be empty"));
        }
        if normalize_provider_kind(&self.provider.kind) == "bedrock" {
            validate_bedrock_region(&self.provider.effective_region())?;
        }
        let base_url = self.provider.effective_base_url()?;
        validate_provider_url(&base_url, "provider.base_url")?;
        if self.provider.model.trim().is_empty() {
            return Err(validation("provider.model must not be empty"));
        }
        if self.provider.fallbacks.len() > 4 {
            return Err(validation("provider.fallback supports at most 4 entries"));
        }
        for (index, fallback) in self.provider.fallbacks.iter().enumerate() {
            if !fallback.fallbacks.is_empty() {
                return Err(validation(format!(
                    "provider.fallback[{index}] must not nest fallbacks"
                )));
            }
            let url = fallback
                .effective_base_url()
                .map_err(|error| validation(format!("provider.fallback[{index}]: {error}")))?;
            validate_provider_url(&url, &format!("provider.fallback[{index}].base_url"))?;
            if fallback.model.trim().is_empty() {
                return Err(validation(format!(
                    "provider.fallback[{index}].model must not be empty"
                )));
            }
            if normalize_provider_kind(&fallback.kind) == "bedrock" {
                validate_bedrock_region(&fallback.effective_region())?;
            }
            if fallback.context_tokens == 0
                || fallback.reserve_output_tokens == 0
                || fallback.context_tokens <= fallback.reserve_output_tokens
            {
                return Err(validation(format!(
                    "provider.fallback[{index}] context_tokens must be greater than reserve_output_tokens"
                )));
            }
        }
        if self.provider.key_file.as_os_str().is_empty()
            && normalize_provider_kind(&self.provider.kind) != "bedrock"
        {
            return Err(validation("provider.key_file must not be empty"));
        }
        if let Some(ca_file) = &self.provider.ca_file {
            if ca_file.as_os_str().is_empty() {
                return Err(validation("provider.ca_file must not be empty"));
            }
        }
        if let Some(key_env) = &self.provider.key_env {
            if key_env.trim().is_empty() {
                return Err(validation("provider.key_env must not be empty"));
            }
        }
        self.channels.validate()?;
        self.tools.validate()?;
        self.skills.validate()?;
        self.mcp.validate()?;
        self.hooks.parse_hooks()?;
        self.memory.semantic.validate()?;
        self.voice.validate()?;
        self.tasks.validate()?;
        self.learning.validate()?;
        self.a2a.validate()?;
        self.webui.validate()?;
        if self.provider.context_tokens == 0
            || self.provider.reserve_output_tokens == 0
            || self.provider.context_tokens <= self.provider.reserve_output_tokens
        {
            return Err(validation(
                "provider context_tokens must be greater than reserve_output_tokens, both non-zero",
            ));
        }

        // Identity configuration fails closed.
        if self.telegram.token_file.as_os_str().is_empty() {
            return Err(validation("telegram.token_file must not be empty"));
        }
        if self.telegram.owner_id <= 0 || self.telegram.chat_id <= 0 {
            return Err(validation(
                "telegram owner_id and chat_id are required positive identity values",
            ));
        }

        if self.limits.active_turns == 0 {
            return Err(validation("limits.active_turns must be at least 1"));
        }
        if self.limits.queue_depth == 0 || self.limits.queue_depth > 16 {
            return Err(validation("limits.queue_depth must be between 1 and 16"));
        }
        if self.limits.turn_timeout_secs == 0 {
            return Err(validation("limits.turn_timeout_secs must be at least 1"));
        }
        if self.limits.max_calls == 0 || self.limits.max_calls > 16 {
            return Err(validation("limits.max_calls must be between 1 and 16"));
        }
        if self.limits.storage_mib == 0 {
            return Err(validation("limits.storage_mib must be at least 1"));
        }

        let mut aliases = std::collections::BTreeSet::new();
        for (index, host) in self.hosts.iter().enumerate() {
            if host.alias.trim().is_empty() {
                return Err(validation(format!(
                    "hosts[{index}].alias must not be empty"
                )));
            }
            if !aliases.insert(host.alias.as_str()) {
                return Err(validation(format!("duplicate host alias `{}`", host.alias)));
            }
            https_host(&host.url)
                .map_err(|reason| validation(format!("hosts[{index}].url {reason}")))?;
            if host.node.trim().is_empty() {
                return Err(validation(format!("hosts[{index}].node must not be empty")));
            }
            if host.ca_file.as_os_str().is_empty() {
                return Err(validation(format!(
                    "hosts[{index}].ca_file must not be empty"
                )));
            }
            if host.token_file.as_os_str().is_empty() {
                return Err(validation(format!(
                    "hosts[{index}].token_file must not be empty"
                )));
            }
            if host.interval_secs == 0 {
                return Err(validation(format!(
                    "hosts[{index}].interval_secs must be at least 1"
                )));
            }
            if host.failures_to_open == 0 || host.successes_to_close == 0 {
                return Err(validation(format!(
                    "hosts[{index}] failures_to_open and successes_to_close must be at least 1"
                )));
            }
        }
        Ok(())
    }

    /// Reject example/placeholder endpoints and model names for a production
    /// load. The spec example uses `.invalid` hosts and a placeholder model.
    pub fn validate_production(&self) -> Result<(), ConfigError> {
        let effective = self.provider.effective_base_url()?;
        let base_host = https_host(&effective).map_err(|reason| ConfigError::Validation {
            message: format!("provider.base_url {reason}"),
        })?;
        if is_placeholder_host(&base_host) {
            return Err(ConfigError::Placeholder {
                field: "provider.base_url",
                detail: format!("uses placeholder host `{base_host}`"),
            });
        }
        if is_placeholder_model(&self.provider.model) {
            return Err(ConfigError::Placeholder {
                field: "provider.model",
                detail: format!("is a placeholder value `{}`", self.provider.model),
            });
        }
        for host in &self.hosts {
            let parsed = https_host(&host.url).map_err(|reason| ConfigError::Validation {
                message: format!("hosts `{}` url {reason}", host.alias),
            })?;
            if is_placeholder_host(&parsed) {
                return Err(ConfigError::Placeholder {
                    field: "hosts.url",
                    detail: format!(
                        "host `{}` uses placeholder endpoint host `{parsed}`",
                        host.alias
                    ),
                });
            }
        }
        Ok(())
    }

    /// Check whether the provider key file is usable without reading or
    /// exposing its contents. A missing key file disables model turns while
    /// the monitoring configuration still loads normally.
    pub fn model_turns_status(&self) -> ModelTurnsStatus {
        if normalize_provider_kind(&self.provider.kind) == "bedrock" {
            return if self.provider.bedrock_credentials_source() == "missing" {
                ModelTurnsStatus::DisabledMissingKeyFile
            } else {
                ModelTurnsStatus::Enabled
            };
        }
        if normalize_provider_kind(&self.provider.kind) == "xai-oauth" {
            let store = pico_wire::oauth::TokenStore::new(self.oauth_token_store_path());
            let present = matches!(store.load("xai-oauth"), Ok(Some(_)));
            return if present {
                ModelTurnsStatus::Enabled
            } else {
                ModelTurnsStatus::DisabledMissingKeyFile
            };
        }
        if is_codex_provider(&self.provider) {
            let store = pico_wire::oauth::TokenStore::new(self.oauth_token_store_path());
            let present = matches!(store.load(CODEX_TOKEN_KEY), Ok(Some(_)));
            return if present {
                ModelTurnsStatus::Enabled
            } else {
                ModelTurnsStatus::DisabledMissingKeyFile
            };
        }
        if let Some(key_env) = &self.provider.key_env {
            let key_env = key_env.trim();
            if !key_env.is_empty()
                && crate::env_compat::var(key_env)
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false)
            {
                return ModelTurnsStatus::Enabled;
            }
        }
        let metadata = std::fs::metadata(&self.provider.key_file);
        let usable = metadata.map(|m| m.is_file()).unwrap_or(false)
            && std::fs::File::open(&self.provider.key_file).is_ok();
        if usable {
            ModelTurnsStatus::Enabled
        } else {
            ModelTurnsStatus::DisabledMissingKeyFile
        }
    }

    pub fn model_turns_enabled(&self) -> bool {
        self.model_turns_status().is_enabled()
    }

    pub fn host_alias(&self, alias: &str) -> Option<&HostConfig> {
        self.hosts.iter().find(|host| host.alias == alias)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const VALID_EXAMPLE: &str = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"

[provider]
kind = "openai-compatible"
base_url = "https://llm.example.invalid/v1"
model = "replace-with-tested-model"
key_file = "/etc/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "/etc/picochili/secrets/telegram"
owner_id = 123456789
chat_id = 123456789

[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64

[[hosts]]
alias = "lab"
url = "https://pve.example.invalid:8006"
node = "pve"
ca_file = "/etc/picochili/pve-ca.pem"
token_file = "/etc/picochili/secrets/pve"
interval_secs = 30
failures_to_open = 3
successes_to_close = 2
"#;

    #[test]
    fn valid_example_parses() {
        let config = Config::parse_str(VALID_EXAMPLE).unwrap();
        assert_eq!(config.schema_version, 1);
        assert_eq!(config.data_dir, PathBuf::from("/var/lib/picochili"));
        assert_eq!(config.workspace, PathBuf::from("/srv/picochili/work"));
        assert_eq!(config.provider.kind, "openai-compatible");
        assert_eq!(config.provider.base_url, "https://llm.example.invalid/v1");
        assert_eq!(config.provider.model, "replace-with-tested-model");
        assert_eq!(config.provider.context_tokens, 8192);
        assert_eq!(config.provider.reserve_output_tokens, 1024);
        assert_eq!(config.telegram.owner_id, 123456789);
        assert_eq!(config.telegram.chat_id, 123456789);
        assert_eq!(config.limits.queue_depth, 16);
        assert_eq!(config.limits.max_calls, 16);
        assert_eq!(config.hosts.len(), 1);
        assert_eq!(config.hosts[0].alias, "lab");
        assert_eq!(config.hosts[0].node, "pve");
        assert_eq!(config.hosts[0].interval_secs, 30);
        assert_eq!(config.hosts[0].failures_to_open, 3);
        assert_eq!(config.hosts[0].successes_to_close, 2);
    }

    #[test]
    fn unknown_keys_are_rejected_at_every_level() {
        let top = format!("{VALID_EXAMPLE}\nextra_key = 1\n");
        let err = Config::parse_str(&top).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let provider = VALID_EXAMPLE.replace(
            "reserve_output_tokens = 1024",
            "reserve_output_tokens = 1024\nmystery = true",
        );
        let err = Config::parse_str(&provider).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let telegram = VALID_EXAMPLE.replace(
            "owner_id = 123456789",
            "owner_id = 123456789\nadmin_ids = [1]",
        );
        let err = Config::parse_str(&telegram).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let limits = VALID_EXAMPLE.replace("storage_mib = 64", "storage_mib = 64\nburst = 2");
        let err = Config::parse_str(&limits).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let host = VALID_EXAMPLE.replace("node = \"pve\"", "node = \"pve\"\nextra = \"x\"");
        let err = Config::parse_str(&host).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn missing_identity_fails_closed() {
        // Missing entire [telegram] table.
        let without_telegram = VALID_EXAMPLE
            .split("[telegram]")
            .next()
            .unwrap()
            .to_string()
            + "[limits]\nactive_turns = 1\nqueue_depth = 16\nturn_timeout_secs = 180\nmax_calls = 16\nstorage_mib = 64\n";
        let err = Config::parse_str(&without_telegram).unwrap_err();
        assert!(
            err.to_string().contains("missing field `telegram`"),
            "{err}"
        );

        // Missing owner_id / chat_id fields.
        let missing_owner = VALID_EXAMPLE.replace("owner_id = 123456789\n", "");
        let err = Config::parse_str(&missing_owner).unwrap_err();
        assert!(err.to_string().contains("owner_id"), "{err}");

        let missing_chat = VALID_EXAMPLE.replace("chat_id = 123456789\n", "");
        let err = Config::parse_str(&missing_chat).unwrap_err();
        assert!(err.to_string().contains("chat_id"), "{err}");

        // Zero owner identity is invalid and fails closed.
        let zero_owner = VALID_EXAMPLE.replace("owner_id = 123456789", "owner_id = 0");
        let err = Config::parse_str(&zero_owner).unwrap_err();
        assert!(err.to_string().contains("identity"), "{err}");

        let empty_token = VALID_EXAMPLE.replace(
            "token_file = \"/etc/picochili/secrets/telegram\"",
            "token_file = \"\"",
        );
        let err = Config::parse_str(&empty_token).unwrap_err();
        assert!(err.to_string().contains("telegram.token_file"), "{err}");
    }

    #[test]
    fn placeholder_endpoints_rejected_in_production() {
        let config = Config::parse_str(VALID_EXAMPLE).unwrap();
        let err = config.validate_production().unwrap_err();
        assert!(err.to_string().contains("placeholder"), "{err}");

        // Replace every placeholder with production values.
        let production = VALID_EXAMPLE
            .replace(
                "https://llm.example.invalid/v1",
                "https://llm.internalhost.net/v1",
            )
            .replace("replace-with-tested-model", "qwen3-8b-instruct")
            .replace(
                "https://pve.example.invalid:8006",
                "https://pve.internalhost.net:8006",
            );
        let config = Config::parse_str(&production).unwrap();
        config.validate_production().unwrap();

        // A placeholder model alone is also rejected.
        let placeholder_model =
            production.replace("qwen3-8b-instruct", "replace-with-tested-model");
        let config = Config::parse_str(&placeholder_model).unwrap();
        assert!(matches!(
            config.validate_production(),
            Err(ConfigError::Placeholder {
                field: "provider.model",
                ..
            })
        ));
    }

    #[test]
    fn missing_provider_key_file_disables_model_but_monitoring_loads() {
        let config = Config::parse_str(VALID_EXAMPLE).unwrap();
        // The example key_file path does not exist in the test environment.
        assert_eq!(
            config.model_turns_status(),
            ModelTurnsStatus::DisabledMissingKeyFile
        );
        assert!(!config.model_turns_enabled());
        // Monitoring configuration is still present and loaded.
        assert_eq!(config.hosts.len(), 1);
        assert_eq!(config.hosts[0].alias, "lab");
        assert!(config.host_alias("lab").is_some());
    }

    #[test]
    fn semantic_validation_rejects_bad_values() {
        let bad_schema = VALID_EXAMPLE.replace("schema_version = 1", "schema_version = 2");
        assert!(Config::parse_str(&bad_schema)
            .unwrap_err()
            .to_string()
            .contains("schema_version"));

        let bad_budget = VALID_EXAMPLE.replace("context_tokens = 8192", "context_tokens = 1024");
        assert!(Config::parse_str(&bad_budget)
            .unwrap_err()
            .to_string()
            .contains("context_tokens"));

        let http_url = VALID_EXAMPLE.replace(
            "https://llm.example.invalid/v1",
            "http://llm.example.invalid/v1",
        );
        assert!(Config::parse_str(&http_url)
            .unwrap_err()
            .to_string()
            .contains("https"));

        let bad_kind =
            VALID_EXAMPLE.replace("kind = \"openai-compatible\"", "kind = \"something-else\"");
        assert!(Config::parse_str(&bad_kind)
            .unwrap_err()
            .to_string()
            .contains("provider.kind"));

        let duplicate_hosts = format!(
            "{VALID_EXAMPLE}\n[[hosts]]\nalias = \"lab\"\nurl = \"https://pve2.internalhost.net:8006\"\nnode = \"pve2\"\nca_file = \"/etc/pve-ca.pem\"\ntoken_file = \"/etc/pve\"\ninterval_secs = 30\nfailures_to_open = 3\nsuccesses_to_close = 2\n"
        );
        assert!(Config::parse_str(&duplicate_hosts)
            .unwrap_err()
            .to_string()
            .contains("duplicate host alias"));

        let too_many_calls = VALID_EXAMPLE.replace("max_calls = 16", "max_calls = 17");
        assert!(Config::parse_str(&too_many_calls)
            .unwrap_err()
            .to_string()
            .contains("max_calls"));
    }

    #[test]
    fn load_reports_io_error_without_leaking_contents() {
        let missing = Path::new("/nonexistent/picochili/config.toml");
        let err = Config::load(missing).unwrap_err();
        assert!(matches!(err, ConfigError::Io { .. }));
        assert!(err.to_string().contains("config.toml"));
    }

    #[test]
    fn preset_fills_base_url_for_openai_compatible() {
        let text = VALID_EXAMPLE.replace(
            "base_url = \"https://llm.example.invalid/v1\"",
            "base_url = \"\"\npreset = \"deepseek\"",
        );
        let config = Config::parse_str(&text).unwrap();
        assert_eq!(config.provider.preset.as_deref(), Some("deepseek"));
        assert_eq!(
            config.provider.effective_base_url().unwrap(),
            "https://api.deepseek.com/v1"
        );

        // base_url = "preset" is also accepted and fills from the preset.
        let text = VALID_EXAMPLE.replace(
            "base_url = \"https://llm.example.invalid/v1\"",
            "base_url = \"preset\"\npreset = \"DEEPSEEK\"",
        );
        let config = Config::parse_str(&text).unwrap();
        assert_eq!(
            config.provider.effective_base_url().unwrap(),
            "https://api.deepseek.com/v1"
        );
    }

    #[test]
    fn anthropic_and_gemini_kinds_are_accepted() {
        for kind in ["anthropic", "Gemini", "ANTHROPIC"] {
            let text = VALID_EXAMPLE.replace(
                "kind = \"openai-compatible\"",
                &format!("kind = \"{kind}\""),
            );
            let config = Config::parse_str(&text).unwrap();
            assert_eq!(config.provider.kind, kind);
            assert_eq!(
                config.provider.effective_base_url().unwrap(),
                "https://llm.example.invalid/v1"
            );
        }

        // Preset is rejected for non-openai-compatible kinds.
        let text = VALID_EXAMPLE
            .replace("kind = \"openai-compatible\"", "kind = \"anthropic\"")
            .replace(
                "base_url = \"https://llm.example.invalid/v1\"",
                "base_url = \"preset\"\npreset = \"deepseek\"",
            );
        let err = Config::parse_str(&text).unwrap_err();
        assert!(err.to_string().contains("preset"), "{err}");
    }

    #[test]
    fn bedrock_provider_config_accepts_providers_table_and_provider_kind() {
        let providers_table = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"

[providers.bedrock]

[telegram]
token_file = "/etc/picochili/secrets/telegram"
owner_id = 123456789
chat_id = 123456789
"#;
        let config = Config::parse_str(providers_table).unwrap();
        assert_eq!(config.provider.kind, "bedrock");
        assert_eq!(config.provider.effective_region(), "us-east-1");
        assert_eq!(config.provider.model, "amazon.nova-micro-v1:0");
        assert_eq!(
            config.provider.effective_model_id(),
            "amazon.nova-micro-v1:0"
        );
        assert_eq!(
            config.provider.effective_base_url().unwrap(),
            "https://bedrock-runtime.us-east-1.amazonaws.com"
        );
        assert!(config.provider.key_file.as_os_str().is_empty());
        config.validate_production().unwrap();
        assert!(pico_wire::presets::preset_requires_native_auth("bedrock").is_some());

        let custom = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"

[provider]
kind = "bedrock"
region = "eu-west-1"
model_id = "anthropic.claude-3-5-sonnet-20240620-v1:0"
key_file = "/etc/picochili/bedrock-creds"
ca_file = "/etc/picochili/ca.pem"

[telegram]
token_file = "/etc/picochili/secrets/telegram"
owner_id = 123456789
chat_id = 123456789
"#;
        let config = Config::parse_str(custom).unwrap();
        assert_eq!(config.provider.kind, "bedrock");
        assert_eq!(config.provider.effective_region(), "eu-west-1");
        assert_eq!(
            config.provider.model,
            "anthropic.claude-3-5-sonnet-20240620-v1:0"
        );
        assert_eq!(
            config.provider.ca_file.as_deref(),
            Some(Path::new("/etc/picochili/ca.pem"))
        );

        // Both [provider] and [providers.bedrock] is rejected.
        let both = format!("{custom}\n[providers.bedrock]\nregion = \"us-east-1\"\n");
        assert!(Config::parse_str(&both)
            .unwrap_err()
            .to_string()
            .contains("not both"));

        // Invalid region, preset, and base_url are rejected.
        let bad_region = custom.replace("eu-west-1", "eu west");
        assert!(Config::parse_str(&bad_region)
            .unwrap_err()
            .to_string()
            .contains("provider.region"));
        let bad_preset = custom.replace(
            "model_id = \"anthropic.claude-3-5-sonnet-20240620-v1:0\"",
            "model_id = \"anthropic.claude-3-5-sonnet-20240620-v1:0\"\npreset = \"deepseek\"",
        );
        assert!(Config::parse_str(&bad_preset)
            .unwrap_err()
            .to_string()
            .contains("preset"));
        let bad_base_url = custom.replace(
            "region = \"eu-west-1\"",
            "region = \"eu-west-1\"\nbase_url = \"https://llm.example.invalid/v1\"",
        );
        assert!(Config::parse_str(&bad_base_url)
            .unwrap_err()
            .to_string()
            .contains("base_url"));
    }

    #[test]
    fn unknown_preset_is_rejected() {
        let text = VALID_EXAMPLE.replace(
            "base_url = \"https://llm.example.invalid/v1\"",
            "base_url = \"\"\npreset = \"not-a-real-preset\"",
        );
        let err = Config::parse_str(&text).unwrap_err();
        assert!(err.to_string().contains("unknown provider.preset"), "{err}");

        // Empty base_url without a preset is rejected.
        let text = VALID_EXAMPLE.replace(
            "base_url = \"https://llm.example.invalid/v1\"",
            "base_url = \"\"",
        );
        let err = Config::parse_str(&text).unwrap_err();
        assert!(err.to_string().contains("provider.base_url"), "{err}");
    }

    #[test]
    fn channels_section_parses_and_validates() {
        let text = format!(
            "{VALID_EXAMPLE}\n[channels.slack]\ntoken_file = \"/etc/slack\"\nowner_id = \"U1\"\nchat_id = \"C1\"\n\n[channels.discord]\ntoken_file = \"/etc/discord\"\nowner_id = \"1\"\nchat_id = \"2\"\n"
        );
        let config = Config::parse_str(&text).unwrap();
        assert_eq!(config.channels.enabled_names(), vec!["discord", "slack"]);
        assert_eq!(
            config
                .channels
                .slack
                .as_ref()
                .unwrap()
                .effective_base_url("slack")
                .unwrap(),
            "https://slack.com/api"
        );
        assert_eq!(
            config
                .channels
                .discord
                .as_ref()
                .unwrap()
                .effective_base_url("discord")
                .unwrap(),
            "https://discord.com"
        );
        assert_eq!(config.channels.slack.as_ref().unwrap().owner_id, "U1");

        // Mattermost and Matrix require an explicit base_url.
        let mattermost = format!(
            "{VALID_EXAMPLE}\n[channels.mattermost]\ntoken_file = \"/etc/mm\"\nowner_id = \"u\"\nchat_id = \"c\"\n"
        );
        let err = Config::parse_str(&mattermost).unwrap_err();
        assert!(
            err.to_string().contains("channels.mattermost.base_url"),
            "{err}"
        );

        let matrix = format!(
            "{VALID_EXAMPLE}\n[channels.matrix]\ntoken_file = \"/etc/mx\"\nowner_id = \"@u:ex\"\nchat_id = \"!r:ex\"\nbase_url = \"https://matrix.internalhost.net\"\n"
        );
        let config = Config::parse_str(&matrix).unwrap();
        assert_eq!(config.channels.enabled_names(), vec!["matrix"]);
        assert_eq!(
            config.channels.matrix.as_ref().unwrap().base_url.as_deref(),
            Some("https://matrix.internalhost.net")
        );

        // Unknown channel keys still fail closed.
        let bad = format!(
            "{VALID_EXAMPLE}\n[channels.telegram]\ntoken_file = \"/etc/t\"\nowner_id = \"1\"\nchat_id = \"2\"\n"
        );
        let err = Config::parse_str(&bad).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let bad_field = format!(
            "{VALID_EXAMPLE}\n[channels.slack]\ntoken_file = \"/etc/s\"\nowner_id = \"U\"\nchat_id = \"C\"\nextra = true\n"
        );
        let err = Config::parse_str(&bad_field).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn v5_channel_sections_parse_minimal_toml_and_defaults() {
        let text = format!(
            "{VALID_EXAMPLE}\n\
[channels.whatsapp_cloud]\nphone_number_id = \"12345\"\ntoken_file = \"/etc/wa-token\"\nowner_id = \"15551230001\"\nchat_id = \"15551230001\"\nbind = \"127.0.0.1:8080\"\npath = \"/webhooks/whatsapp\"\nsecret_file = \"/etc/wa-secret\"\n\n\
[channels.sms]\naccount_sid = \"AC1\"\nauth_token_file = \"/etc/sms-token\"\nfrom = \"+15550000000\"\nowner_id = \"+15551230001\"\nchat_id = \"+15551230001\"\nbind = \"127.0.0.1:8081\"\npath = \"/webhooks/sms\"\nsecret_file = \"/etc/sms-secret\"\n\n\
[channels.google_chat]\ntoken_file = \"/etc/gc-token\"\nowner_id = \"users/1\"\nchat_id = \"spaces/AAA\"\nbind = \"127.0.0.1:8082\"\npath = \"/webhooks/google-chat\"\nsecret_file = \"/etc/gc-secret\"\n\n\
[channels.line]\nchannel_access_token_file = \"/etc/line-token\"\nchannel_secret_file = \"/etc/line-channel-secret\"\nowner_id = \"U1\"\nchat_id = \"U1\"\nbind = \"127.0.0.1:8083\"\npath = \"/webhooks/line\"\nsecret_file = \"/etc/line-secret\"\n\n\
[channels.teams]\ntenant_id = \"tenant\"\nclient_id = \"client\"\nclient_secret_file = \"/etc/teams-client-secret\"\nowner_id = \"user-1\"\nchat_id = \"conv-1\"\nbind = \"127.0.0.1:8084\"\npath = \"/webhooks/teams\"\nsecret_file = \"/etc/teams-hook-secret\"\n\n\
[channels.ntfy]\ntopic = \"pico-alerts\"\n\n\
[channels.irc]\nhost = \"irc.internalhost.net\"\nnick = \"pico\"\nchannels = [\"#pico\"]\nowner_id = \"alice\"\n\n\
[channels.email]\nimap_host = \"imap.internalhost.net\"\nsmtp_host = \"smtp.internalhost.net\"\nusername = \"bot@internalhost.net\"\npassword_file = \"/etc/email-password\"\nfrom_address = \"bot@internalhost.net\"\nowner_id = \"owner@internalhost.net\"\n"
        );
        let config = Config::parse_str(&text).unwrap();
        assert_eq!(
            config.channels.enabled_names(),
            vec![
                "whatsapp_cloud",
                "sms",
                "google_chat",
                "line",
                "teams",
                "ntfy",
                "irc",
                "email"
            ]
        );

        let wa = config.channels.whatsapp_cloud.as_ref().unwrap();
        assert_eq!(wa.phone_number_id, "12345");
        assert_eq!(wa.token_file, PathBuf::from("/etc/wa-token"));
        assert_eq!(wa.secret_file, PathBuf::from("/etc/wa-secret"));
        assert_eq!(wa.bind, "127.0.0.1:8080");
        assert_eq!(wa.path, "/webhooks/whatsapp");
        assert!(wa.ca_file.is_none());

        let sms = config.channels.sms.as_ref().unwrap();
        assert_eq!(sms.account_sid, "AC1");
        assert_eq!(sms.auth_token_file, PathBuf::from("/etc/sms-token"));
        assert_eq!(sms.from, "+15550000000");
        assert!(sms.ca_file.is_none());

        let gc = config.channels.google_chat.as_ref().unwrap();
        assert_eq!(gc.token_file, PathBuf::from("/etc/gc-token"));
        assert_eq!(gc.owner_id, "users/1");
        assert_eq!(gc.chat_id, "spaces/AAA");
        assert!(gc.ca_file.is_none());

        let line = config.channels.line.as_ref().unwrap();
        assert_eq!(
            line.channel_access_token_file,
            PathBuf::from("/etc/line-token")
        );
        assert_eq!(
            line.channel_secret_file,
            PathBuf::from("/etc/line-channel-secret")
        );
        assert_eq!(line.secret_file, PathBuf::from("/etc/line-secret"));
        assert!(line.ca_file.is_none());

        let teams = config.channels.teams.as_ref().unwrap();
        assert_eq!(teams.tenant_id, "tenant");
        assert_eq!(teams.client_id, "client");
        assert_eq!(
            teams.client_secret_file,
            PathBuf::from("/etc/teams-client-secret")
        );
        assert_eq!(teams.secret_file, PathBuf::from("/etc/teams-hook-secret"));
        assert!(teams.ca_file.is_none());

        let ntfy = config.channels.ntfy.as_ref().unwrap();
        assert_eq!(ntfy.base_url, "https://ntfy.sh");
        assert_eq!(ntfy.topic, "pico-alerts");
        assert_eq!(ntfy.owner_id, "ntfy");
        assert_eq!(ntfy.interval_secs, 10);
        assert!(ntfy.token_file.is_none());
        assert!(ntfy.ca_file.is_none());

        let irc = config.channels.irc.as_ref().unwrap();
        assert_eq!(irc.host, "irc.internalhost.net");
        assert_eq!(irc.port, 6667);
        assert_eq!(irc.nick, "pico");
        assert_eq!(irc.channels, vec!["#pico".to_string()]);
        assert_eq!(irc.effective_chat_id(), Some("#pico"));
        assert!(irc.password_file.is_none());

        let email = config.channels.email.as_ref().unwrap();
        assert_eq!(email.imap_host, "imap.internalhost.net");
        assert_eq!(email.imap_port, 993);
        assert_eq!(email.smtp_host, "smtp.internalhost.net");
        assert_eq!(email.smtp_port, 587);
        assert_eq!(email.mailbox, "INBOX");
        assert_eq!(email.interval_secs, 30);
        assert_eq!(email.effective_chat_id(), "bot@internalhost.net");
    }

    #[test]
    fn v5_channel_unknown_fields_are_rejected() {
        let bad = format!("{VALID_EXAMPLE}\n[channels.ntfy]\ntopic = \"alerts\"\nextra = 1\n");
        let err = Config::parse_str(&bad).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let bad_irc = format!(
            "{VALID_EXAMPLE}\n[channels.irc]\nhost = \"irc.internalhost.net\"\nnick = \"pico\"\nowner_id = \"alice\"\n"
        );
        let err = Config::parse_str(&bad_irc).unwrap_err();
        assert!(
            err.to_string().contains("missing field `channels`"),
            "{err}"
        );
    }

    #[test]
    fn tools_sections_default_enabled_with_stable_defaults() {
        let config = Config::parse_str(VALID_EXAMPLE).unwrap();
        assert!(config.tools.web.enabled);
        assert_eq!(config.tools.web.search, WebSearchKind::None);
        assert_eq!(config.tools.web.search.as_str(), "none");
        assert!(config.tools.web.searxng_url.is_none());
        assert!(config.tools.web.brave_api_key_file.is_none());
        assert!(config.tools.web.ca_file.is_none());
        assert_eq!(config.tools.web.timeout_secs, 10);
        assert_eq!(config.tools.web.max_bytes, 262_144);
        assert_eq!(config.tools.web.max_text_bytes, 16_384);
        assert!(!config.tools.web.allow_private);

        assert!(config.tools.terminal.enabled);
        assert!(config.tools.terminal.allow_commands.is_empty());
        assert_eq!(config.tools.terminal.timeout_secs, 30);
        assert_eq!(config.tools.terminal.max_output_bytes, 16_384);
        assert!(config.tools.terminal.cwd_subdir.is_none());
        assert!(config.tools.terminal.shell);

        assert!(!config.tools.ssh.enabled);
        assert!(config.tools.ssh.known_hosts_file.is_none());
        assert!(config.tools.ssh.key_file.is_none());
        assert_eq!(config.tools.ssh.timeout_secs, 15);
        assert_eq!(config.tools.ssh.max_output_bytes, 16_384);

        let full = format!(
            "{VALID_EXAMPLE}\n\
[tools.web]\n\
enabled = true\n\
search = \"searxng\"\n\
searxng_url = \"https://search.internalhost.net\"\n\
ca_file = \"/etc/picochili/web-ca.pem\"\n\
timeout_secs = 5\n\
max_bytes = 1024\n\
max_text_bytes = 512\n\
allow_private = true\n\
\n\
[tools.terminal]\n\
enabled = true\n\
allow_commands = [\"touch\", \"printf\"]\n\
timeout_secs = 12\n\
max_output_bytes = 2048\n\
cwd_subdir = \"sub\"\nshell = true\n"
        );
        let config = Config::parse_str(&full).unwrap();
        assert!(config.tools.web.enabled);
        assert_eq!(config.tools.web.search, WebSearchKind::Searxng);
        assert_eq!(
            config.tools.web.searxng_url.as_deref(),
            Some("https://search.internalhost.net")
        );
        assert_eq!(
            config.tools.web.ca_file,
            Some(PathBuf::from("/etc/picochili/web-ca.pem"))
        );
        assert_eq!(config.tools.web.timeout_secs, 5);
        assert_eq!(config.tools.web.max_bytes, 1024);
        assert_eq!(config.tools.web.max_text_bytes, 512);
        assert!(config.tools.web.allow_private);
        assert!(config.tools.terminal.enabled);
        assert_eq!(
            config.tools.terminal.allow_commands,
            vec!["touch".to_string(), "printf".to_string()]
        );
        assert_eq!(config.tools.terminal.timeout_secs, 12);
        assert_eq!(config.tools.terminal.max_output_bytes, 2048);
        assert_eq!(config.tools.terminal.cwd_subdir.as_deref(), Some("sub"));
        assert!(config.tools.terminal.shell);

        let brave = format!(
            "{VALID_EXAMPLE}\n\
[tools.web]\n\
enabled = true\n\
search = \"brave\"\n\
brave_api_key_file = \"/etc/picochili/secrets/brave\"\n"
        );
        let config = Config::parse_str(&brave).unwrap();
        assert_eq!(config.tools.web.search, WebSearchKind::Brave);
        assert_eq!(
            config.tools.web.brave_api_key_file,
            Some(PathBuf::from("/etc/picochili/secrets/brave"))
        );

        let ssh = format!(
            "{VALID_EXAMPLE}\n\
[tools.ssh]\n\
enabled = true\n\
known_hosts_file = \"/etc/picochili/known_hosts\"\n\
key_file = \"/etc/picochili/secrets/id_ed25519\"\n\
timeout_secs = 9\n\
max_output_bytes = 4096\n"
        );
        let config = Config::parse_str(&ssh).unwrap();
        assert!(config.tools.ssh.enabled);
        assert_eq!(
            config.tools.ssh.known_hosts_file,
            Some(PathBuf::from("/etc/picochili/known_hosts"))
        );
        assert_eq!(
            config.tools.ssh.key_file,
            Some(PathBuf::from("/etc/picochili/secrets/id_ed25519"))
        );
        assert_eq!(config.tools.ssh.timeout_secs, 9);
        assert_eq!(config.tools.ssh.max_output_bytes, 4096);
    }

    #[test]
    fn tools_sections_reject_unknown_fields() {
        let bad_web = format!("{VALID_EXAMPLE}\n[tools.web]\nenabled = false\nmystery = 1\n");
        let err = Config::parse_str(&bad_web).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let bad_terminal =
            format!("{VALID_EXAMPLE}\n[tools.terminal]\nenabled = false\nmystery = 1\n");
        let err = Config::parse_str(&bad_terminal).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let bad_ssh = format!("{VALID_EXAMPLE}\n[tools.ssh]\nenabled = false\nmystery = 1\n");
        let err = Config::parse_str(&bad_ssh).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");

        let bad_tools = format!("{VALID_EXAMPLE}\n[tools]\nmystery = true\n");
        let err = Config::parse_str(&bad_tools).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn tools_sections_validation_fails_closed() {
        let missing_url = format!("{VALID_EXAMPLE}\n[tools.web]\nsearch = \"searxng\"\n");
        let err = Config::parse_str(&missing_url).unwrap_err();
        assert!(err.to_string().contains("searxng_url"), "{err}");

        let empty_url =
            format!("{VALID_EXAMPLE}\n[tools.web]\nsearch = \"searxng\"\nsearxng_url = \"  \"\n");
        let err = Config::parse_str(&empty_url).unwrap_err();
        assert!(err.to_string().contains("searxng_url"), "{err}");

        let bad_url = format!(
            "{VALID_EXAMPLE}\n[tools.web]\nsearch = \"searxng\"\nsearxng_url = \"not-a-url\"\n"
        );
        let err = Config::parse_str(&bad_url).unwrap_err();
        assert!(err.to_string().contains("searxng_url"), "{err}");

        let missing_key = format!("{VALID_EXAMPLE}\n[tools.web]\nsearch = \"brave\"\n");
        let err = Config::parse_str(&missing_key).unwrap_err();
        assert!(err.to_string().contains("brave_api_key_file"), "{err}");

        let empty_key = format!(
            "{VALID_EXAMPLE}\n[tools.web]\nsearch = \"brave\"\nbrave_api_key_file = \"\"\n"
        );
        let err = Config::parse_str(&empty_key).unwrap_err();
        assert!(err.to_string().contains("brave_api_key_file"), "{err}");

        let bad_web_timeout = format!("{VALID_EXAMPLE}\n[tools.web]\ntimeout_secs = 0\n");
        let err = Config::parse_str(&bad_web_timeout).unwrap_err();
        assert!(err.to_string().contains("tools.web.timeout_secs"), "{err}");

        let bad_web_bytes = format!("{VALID_EXAMPLE}\n[tools.web]\nmax_bytes = 0\n");
        let err = Config::parse_str(&bad_web_bytes).unwrap_err();
        assert!(err.to_string().contains("tools.web.max_bytes"), "{err}");

        let bad_web_text = format!("{VALID_EXAMPLE}\n[tools.web]\nmax_text_bytes = 0\n");
        let err = Config::parse_str(&bad_web_text).unwrap_err();
        assert!(
            err.to_string().contains("tools.web.max_text_bytes"),
            "{err}"
        );

        let bad_term_version = format!("{VALID_EXAMPLE}\n[tools.terminal]\ntimeout_secs = 0\n");
        let err = Config::parse_str(&bad_term_version).unwrap_err();
        assert!(
            err.to_string().contains("tools.terminal.timeout_secs"),
            "{err}"
        );

        let bad_term_output = format!("{VALID_EXAMPLE}\n[tools.terminal]\nmax_output_bytes = 0\n");
        let err = Config::parse_str(&bad_term_output).unwrap_err();
        assert!(
            err.to_string().contains("tools.terminal.max_output_bytes"),
            "{err}"
        );

        let empty_command =
            format!("{VALID_EXAMPLE}\n[tools.terminal]\nallow_commands = [\"  \"]\n");
        let err = Config::parse_str(&empty_command).unwrap_err();
        assert!(err.to_string().contains("allow_commands"), "{err}");

        let abs_cwd = format!("{VALID_EXAMPLE}\n[tools.terminal]\ncwd_subdir = \"/tmp\"\n");
        let err = Config::parse_str(&abs_cwd).unwrap_err();
        assert!(err.to_string().contains("cwd_subdir"), "{err}");

        let parent_cwd = format!("{VALID_EXAMPLE}\n[tools.terminal]\ncwd_subdir = \"../escape\"\n");
        let err = Config::parse_str(&parent_cwd).unwrap_err();
        assert!(err.to_string().contains("cwd_subdir"), "{err}");

        let ssh_missing_hosts =
            format!("{VALID_EXAMPLE}\n[tools.ssh]\nenabled = true\nkey_file = \"/etc/key\"\n");
        let err = Config::parse_str(&ssh_missing_hosts).unwrap_err();
        assert!(
            err.to_string().contains("tools.ssh.known_hosts_file"),
            "{err}"
        );

        let ssh_missing_key = format!(
            "{VALID_EXAMPLE}\n[tools.ssh]\nenabled = true\nknown_hosts_file = \"/etc/kh\"\n"
        );
        let err = Config::parse_str(&ssh_missing_key).unwrap_err();
        assert!(err.to_string().contains("tools.ssh.key_file"), "{err}");

        let ssh_empty_hosts =
            format!("{VALID_EXAMPLE}\n[tools.ssh]\nenabled = false\nknown_hosts_file = \"\"\n");
        let err = Config::parse_str(&ssh_empty_hosts).unwrap_err();
        assert!(
            err.to_string().contains("tools.ssh.known_hosts_file"),
            "{err}"
        );

        let ssh_bad_timeout = format!("{VALID_EXAMPLE}\n[tools.ssh]\ntimeout_secs = 0\n");
        let err = Config::parse_str(&ssh_bad_timeout).unwrap_err();
        assert!(err.to_string().contains("tools.ssh.timeout_secs"), "{err}");

        let ssh_bad_output = format!("{VALID_EXAMPLE}\n[tools.ssh]\nmax_output_bytes = 0\n");
        let err = Config::parse_str(&ssh_bad_output).unwrap_err();
        assert!(
            err.to_string().contains("tools.ssh.max_output_bytes"),
            "{err}"
        );
    }

    #[test]
    fn v10_sections_parse_with_defaults() {
        let config = Config::parse_str(VALID_EXAMPLE).unwrap();
        assert!(config.mcp.servers.is_empty());
        assert!(config.hooks.hooks.is_empty());
        assert!(!config.tools.subagent.enabled);
        assert_eq!(config.tools.subagent.max_turns, 4);
        assert_eq!(config.tools.subagent.max_total_tool_calls, 16);
        assert!(config.tools.subagent.allowed_tools.is_empty());
        assert!(config.provider.fallbacks.is_empty());

        let full = format!(
            "{VALID_EXAMPLE}\n\
[[mcp.server]]\n\
name = \"files\"\n\
transport = \"stdio\"\n\
command = \"/usr/bin/mcp-files\"\n\
args = [\"--root\", \"/srv\"]\n\
env = {{ DEBUG = \"1\" }}\n\
\n\
[[mcp.server]]\n\
name = \"remote\"\n\
transport = \"http\"\n\
url = \"https://mcp.internalhost.net/mcp\"\n\
token_file = \"/etc/picochili/secrets/mcp\"\n\
timeout_secs = 12\n\
enabled = false\n\
\n\
[hooks]\n\
hooks = [{{ name = \"audit\", command = [\"/bin/echo\", '{{\"action\":\"allow\"}}'], events = [\"turn_start\", \"tool_before\"], timeout_secs = 7 }}]\n\
\n\
[tools.subagent]\n\
enabled = true\n\
max_turns = 6\n\
max_total_tool_calls = 9\n\
allowed_tools = [\"read_file\"]\n\
\n\
[[provider.fallback]]\n\
kind = \"openai-compatible\"\n\
base_url = \"https://backup.internalhost.net/v1\"\n\
model = \"backup-model\"\n\
key_file = \"/etc/picochili/secrets/backup\"\n\
context_tokens = 8192\n\
reserve_output_tokens = 1024\n"
        );
        let config = Config::parse_str(&full).unwrap();
        assert_eq!(config.mcp.servers.len(), 2);
        assert_eq!(config.mcp.servers[0].name, "files");
        assert_eq!(config.mcp.servers[0].normalized_transport(), "stdio");
        assert_eq!(config.mcp.servers[0].timeout_secs, 30);
        assert!(config.mcp.servers[0].enabled);
        assert_eq!(
            config.mcp.servers[0].env.get("DEBUG").map(String::as_str),
            Some("1")
        );
        assert_eq!(config.mcp.servers[1].timeout_secs, 12);
        assert!(!config.mcp.servers[1].enabled);
        assert_eq!(config.mcp.enabled_servers().len(), 1);

        assert_eq!(config.hooks.hooks.len(), 1);
        let hooks = config.hooks.parse_hooks().unwrap();
        assert_eq!(hooks[0].name, "audit");
        assert_eq!(hooks[0].timeout_secs, 7);

        assert!(config.tools.subagent.enabled);
        assert_eq!(config.tools.subagent.max_turns, 6);
        assert_eq!(config.tools.subagent.max_total_tool_calls, 9);
        assert_eq!(config.tools.subagent.allowed_tools, vec!["read_file"]);

        assert_eq!(config.provider.fallbacks.len(), 1);
        assert_eq!(config.provider.fallbacks[0].model, "backup-model");
    }

    #[test]
    fn v10_sections_validation_fails_closed() {
        let missing_cmd =
            format!("{VALID_EXAMPLE}\n[[mcp.server]]\nname = \"x\"\ntransport = \"stdio\"\n");
        let err = Config::parse_str(&missing_cmd).unwrap_err();
        assert!(err.to_string().contains("requires `command`"), "{err}");

        let missing_url =
            format!("{VALID_EXAMPLE}\n[[mcp.server]]\nname = \"x\"\ntransport = \"http\"\n");
        let err = Config::parse_str(&missing_url).unwrap_err();
        assert!(err.to_string().contains("requires `url`"), "{err}");

        let bad_transport = format!(
            "{VALID_EXAMPLE}\n[[mcp.server]]\nname = \"x\"\ntransport = \"sse\"\ncommand = \"/bin/true\"\n"
        );
        let err = Config::parse_str(&bad_transport).unwrap_err();
        assert!(err.to_string().contains("stdio"), "{err}");

        let duplicate = format!(
            "{VALID_EXAMPLE}\n[[mcp.server]]\nname = \"x\"\ncommand = \"/bin/true\"\n[[mcp.server]]\nname = \"x\"\ncommand = \"/bin/true\"\n"
        );
        let err = Config::parse_str(&duplicate).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");

        let mut five = VALID_EXAMPLE.to_string();
        for i in 0..5 {
            five.push_str(&format!(
                "\n[[mcp.server]]\nname = \"s{i}\"\ncommand = \"/bin/true\"\n"
            ));
        }
        let err = Config::parse_str(&five).unwrap_err();
        assert!(err.to_string().contains("at most 4"), "{err}");

        let bad_hook = format!(
            "{VALID_EXAMPLE}\n[hooks]\nhooks = [{{ name = \"h\", command = [\"/bin/true\"], events = [\"bogus\"] }}]\n"
        );
        let err = Config::parse_str(&bad_hook).unwrap_err();
        assert!(err.to_string().contains("unknown event"), "{err}");

        let bad_subagent =
            format!("{VALID_EXAMPLE}\n[tools.subagent]\nenabled = true\nmax_turns = 0\n");
        let err = Config::parse_str(&bad_subagent).unwrap_err();
        assert!(err.to_string().contains("max_turns"), "{err}");

        let nested = format!(
            "{VALID_EXAMPLE}\n[[provider.fallback]]\nkind = \"openai-compatible\"\nbase_url = \"https://backup.internalhost.net/v1\"\nmodel = \"m2\"\nkey_file = \"/etc/key2\"\ncontext_tokens = 8192\nreserve_output_tokens = 1024\n[[provider.fallback.fallback]]\nkind = \"openai-compatible\"\nbase_url = \"https://third.internalhost.net/v1\"\nmodel = \"m3\"\nkey_file = \"/etc/key3\"\ncontext_tokens = 8192\nreserve_output_tokens = 1024\n"
        );
        let err = Config::parse_str(&nested).unwrap_err();
        assert!(err.to_string().contains("nest"), "{err}");

        let unknown = format!("{VALID_EXAMPLE}\n[mcp]\nmystery = 1\n");
        let err = Config::parse_str(&unknown).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn v12_sections_parse_with_defaults() {
        let config = Config::parse_str(VALID_EXAMPLE).unwrap();
        assert!(!config.memory.semantic.enabled);
        assert_eq!(config.memory.semantic.model, "text-embedding-3-small");
        assert_eq!(config.memory.semantic.top_k, 5);
        assert_eq!(config.memory.semantic.base_url, "https://api.openai.com/v1");
        assert!(config.memory.semantic.auto_refresh);
        assert!(!config.voice.configured());
        assert_eq!(config.voice.stt_model, "whisper-1");
        assert_eq!(config.voice.tts_model, "tts-1");
        assert_eq!(config.voice.voice, "alloy");
        assert!(!config.a2a.enabled);
        assert_eq!(config.a2a.bind, "127.0.0.1:8791");
        assert_eq!(config.a2a.path, "/a2a");
        assert!(!config.a2a.run_turn);
        assert!(!config.webui.enabled);
        assert_eq!(config.webui.bind, "127.0.0.1:8790");
        assert_eq!(config.webui.path, "/");
        assert_eq!(config.webui.title, "PicoChili");
        assert!(!config.tools.browser.enabled);
        assert_eq!(config.tools.browser.cdp_url, "http://127.0.0.1:9222");
        assert_eq!(config.tools.browser.max_text_bytes, 16_384);

        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("key");
        std::fs::write(&key, "secret\n").unwrap();
        let full = format!(
            "{VALID_EXAMPLE}\n\
[memory.semantic]\n\
enabled = true\n\
base_url = \"https://embed.internalhost.net/v1\"\n\
model = \"embed-model\"\n\
key_file = \"{}\"\n\
ca_file = \"/etc/picochili/embed-ca.pem\"\n\
top_k = 7\n\
\n\
[voice]\n\
base_url = \"https://voice.internalhost.net/v1\"\n\
key_file = \"{}\"\n\
stt_model = \"whisper-x\"\n\
tts_model = \"tts-x\"\n\
voice = \"nova\"\n\
timeout_secs = 12\n\
\n\
[a2a]\n\
enabled = true\n\
bind = \"127.0.0.1:8791\"\n\
path = \"/a2a\"\n\
secret_file = \"/etc/picochili/a2a-secret\"\n\
name = \"Pico\"\n\
description = \"Agent\"\n\
url = \"http://127.0.0.1:8791/a2a\"\n\
version = \"1.2.3\"\n\
run_turn = true\n\
\n\
[[a2a.skills]]\n\
id = \"chat\"\n\
name = \"Chat\"\n\
description = \"Answer questions\"\n\
\n\
[webui]\n\
enabled = true\n\
bind = \"127.0.0.1:8790\"\n\
path = \"/ui/\"\n\
secret_file = \"/etc/picochili/webui-secret\"\n\
title = \"Pico UI\"\n\
\n\
[tools.browser]\n\
enabled = true\n\
cdp_url = \"http://127.0.0.1:9222\"\n\
max_text_bytes = 4096\n",
            key.display(),
            key.display()
        );
        let config = Config::parse_str(&full).unwrap();
        assert!(config.memory.semantic.enabled);
        assert_eq!(config.memory.semantic.top_k, 7);
        assert_eq!(config.memory.semantic.model, "embed-model");
        assert!(config.voice.configured());
        assert_eq!(config.voice.stt_model, "whisper-x");
        assert_eq!(config.voice.timeout_secs, 12);
        assert!(config.a2a.enabled && config.a2a.run_turn);
        assert_eq!(config.a2a.skills.len(), 1);
        assert_eq!(config.a2a.skills[0].id, "chat");
        assert!(config.webui.enabled);
        assert_eq!(config.webui.path, "/ui/");
        assert_eq!(config.webui.title, "Pico UI");
        assert!(config.tools.browser.enabled);
        assert_eq!(config.tools.browser.max_text_bytes, 4096);
    }

    #[test]
    fn v12_sections_validation_fails_closed() {
        let cases = [
            (
                format!("{VALID_EXAMPLE}\n[memory.semantic]\nenabled = true\n"),
                "memory.semantic.key_file",
            ),
            (
                format!("{VALID_EXAMPLE}\n[memory.semantic]\ntop_k = 0\n"),
                "memory.semantic.top_k",
            ),
            (
                format!("{VALID_EXAMPLE}\n[memory.semantic]\nmodel = \"\"\n"),
                "memory.semantic.model",
            ),
            (
                format!("{VALID_EXAMPLE}\n[voice]\ntimeout_secs = 0\n"),
                "voice.timeout_secs",
            ),
            (
                format!("{VALID_EXAMPLE}\n[voice]\nstt_model = \"\"\n"),
                "voice.stt_model",
            ),
            (
                format!("{VALID_EXAMPLE}\n[a2a]\nenabled = true\n"),
                "a2a.secret_file",
            ),
            (
                format!("{VALID_EXAMPLE}\n[a2a]\npath = \"a2a\"\n"),
                "a2a.path",
            ),
            (
                format!("{VALID_EXAMPLE}\n[webui]\nenabled = true\n"),
                "webui.secret_file",
            ),
            (
                format!("{VALID_EXAMPLE}\n[webui]\npath = \"/ui\"\n"),
                "webui.path",
            ),
            (
                format!(
                    "{VALID_EXAMPLE}\n[tools.browser]\ncdp_url = \"http://192.168.1.5:9222\"\n"
                ),
                "tools.browser.cdp_url",
            ),
            (
                format!("{VALID_EXAMPLE}\n[tools.browser]\nmax_text_bytes = 0\n"),
                "tools.browser.max_text_bytes",
            ),
            (
                format!("{VALID_EXAMPLE}\n[memory.semantic]\nmystery = true\n"),
                "unknown field",
            ),
            (
                format!("{VALID_EXAMPLE}\n[webui]\nmystery = true\n"),
                "unknown field",
            ),
        ];
        for (text, expected) in cases {
            let err = Config::parse_str(&text).unwrap_err().to_string();
            assert!(err.contains(expected), "expected `{expected}` in `{err}`");
        }

        // Duplicate A2A skill ids are rejected.
        let dup = format!(
            "{VALID_EXAMPLE}\n[a2a]\n[[a2a.skills]]\nid = \"x\"\nname = \"X\"\ndescription = \"D\"\n[[a2a.skills]]\nid = \"x\"\nname = \"X2\"\ndescription = \"D2\"\n"
        );
        let err = Config::parse_str(&dup).unwrap_err().to_string();
        assert!(err.contains("duplicate a2a.skills"), "{err}");
    }

    #[test]
    fn v16b_documents_and_orchestra_config_defaults_and_validation() {
        let base = Config::parse_str(VALID_EXAMPLE).unwrap();
        assert!(!base.tools.documents.enabled);
        assert_eq!(base.tools.documents.max_bytes, 65_536);
        assert!(!base.tools.orchestra.enabled);
        assert_eq!(base.tools.orchestra.max_agents, 4);
        assert_eq!(base.tools.orchestra.mode, "parallel");
        assert_eq!(base.tools.orchestra.failure_policy, "continue");

        let full = format!(
            "{VALID_EXAMPLE}\n[tools.documents]\nenabled = true\nmax_bytes = 1024\n\n[tools.orchestra]\nenabled = true\nmax_agents = 8\nmode = \"sequential\"\nfailure_policy = \"fail_fast\"\n"
        );
        let parsed = Config::parse_str(&full).unwrap();
        assert!(parsed.tools.documents.enabled);
        assert_eq!(parsed.tools.documents.max_bytes, 1024);
        assert!(parsed.tools.orchestra.enabled);
        assert_eq!(parsed.tools.orchestra.max_agents, 8);
        assert_eq!(parsed.tools.orchestra.mode, "sequential");
        assert_eq!(parsed.tools.orchestra.failure_policy, "fail_fast");

        let cases = [
            (
                format!("{VALID_EXAMPLE}\n[tools.documents]\nmax_bytes = 0\n"),
                "tools.documents.max_bytes",
            ),
            (
                format!("{VALID_EXAMPLE}\n[tools.orchestra]\nmax_agents = 0\n"),
                "tools.orchestra.max_agents",
            ),
            (
                format!("{VALID_EXAMPLE}\n[tools.orchestra]\nmax_agents = 9\n"),
                "tools.orchestra.max_agents",
            ),
            (
                format!("{VALID_EXAMPLE}\n[tools.orchestra]\nmode = \"random\"\n"),
                "tools.orchestra.mode",
            ),
            (
                format!("{VALID_EXAMPLE}\n[tools.orchestra]\nfailure_policy = \"stop\"\n"),
                "tools.orchestra.failure_policy",
            ),
            (
                format!("{VALID_EXAMPLE}\n[tools.documents]\nmystery = true\n"),
                "unknown field",
            ),
            (
                format!("{VALID_EXAMPLE}\n[tools.orchestra]\nmystery = true\n"),
                "unknown field",
            ),
            (
                format!("{VALID_EXAMPLE}\n[tools]\nmystery = 1\n"),
                "unknown field",
            ),
        ];
        for (text, expected) in cases {
            let err = Config::parse_str(&text).unwrap_err().to_string();
            assert!(err.contains(expected), "expected `{expected}` in `{err}`");
        }
    }

    #[test]
    fn v17_tasks_and_telegram_voice_reply_config_defaults_and_validation() {
        let base = Config::parse_str(VALID_EXAMPLE).unwrap();
        assert!(!base.tasks.auto_resume);
        assert_eq!(base.tasks.max_attempts, 2);
        assert!(!base.channels.telegram.voice_replies);
        assert!(base.channels.telegram.streaming);
        assert_eq!(
            base.channels.telegram.progress,
            pico_gateway::telegram::ProgressVerbosity::Summary
        );

        let parsed = Config::parse_str(&format!(
            "{VALID_EXAMPLE}\n[tasks]\nauto_resume = true\nmax_attempts = 4\n\n[channels.telegram]\nvoice_replies = true\nstreaming = false\nprogress = \"tools\"\n"
        ))
        .unwrap();
        assert!(parsed.tasks.auto_resume);
        assert_eq!(parsed.tasks.max_attempts, 4);
        assert!(parsed.channels.telegram.voice_replies);
        assert!(!parsed.channels.telegram.streaming);
        assert_eq!(
            parsed.channels.telegram.progress,
            pico_gateway::telegram::ProgressVerbosity::Tools
        );
        assert!(parsed.channels.enabled_names().is_empty());

        let err = Config::parse_str(&format!("{VALID_EXAMPLE}\n[tasks]\nmax_attempts = 0\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("tasks.max_attempts"), "{err}");
        let err = Config::parse_str(&format!(
            "{VALID_EXAMPLE}\n[channels.telegram]\nmystery = true\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn aidv_section_defaults_and_partial_values_parse() {
        // Section absente → défauts (worktree_root None, gates activées,
        // aucun modèle de phase surchargé).
        let base = Config::parse_str(VALID_EXAMPLE).unwrap();
        assert!(base.aidv.worktree_root.is_none());
        assert!(base.aidv.require_gates);
        assert!(base.aidv.models.ask.is_none());
        assert!(base.aidv.models.itemize.is_none());
        assert!(base.aidv.models.r#do.is_none());
        assert!(base.aidv.models.verify.is_none());

        // Section partielle : seules les clés présentes sont lues.
        let partial = Config::parse_str(&format!(
            "{VALID_EXAMPLE}\n[aidv]\nworktree_root = \"/tmp/wt-aidv\"\nrequire_gates = false\n\n[aidv.models]\nask = \"openrouter/model-ask\"\nverify = \"anthropic/claude-verify\"\n"
        ))
        .unwrap();
        assert_eq!(
            partial.aidv.worktree_root.as_deref(),
            Some("/tmp/wt-aidv")
        );
        assert!(!partial.aidv.require_gates);
        assert_eq!(
            partial.aidv.models.ask.as_deref(),
            Some("openrouter/model-ask")
        );
        assert!(partial.aidv.models.itemize.is_none());
        assert!(partial.aidv.models.r#do.is_none());
        assert_eq!(
            partial.aidv.models.verify.as_deref(),
            Some("anthropic/claude-verify")
        );

        // Modèles seuls : les autres défauts restent appliqués.
        let models_only = Config::parse_str(&format!(
            "{VALID_EXAMPLE}\n[aidv.models]\ndo = \"openai-compatible/model-do\"\n"
        ))
        .unwrap();
        assert!(models_only.aidv.worktree_root.is_none());
        assert!(models_only.aidv.require_gates);
        assert_eq!(
            models_only.aidv.models.r#do.as_deref(),
            Some("openai-compatible/model-do")
        );

        // Clé inconnue rejetée dans [aidv] comme partout ailleurs.
        let err = Config::parse_str(&format!("{VALID_EXAMPLE}\n[aidv]\nmystery = 1\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field"), "{err}");
    }
}
