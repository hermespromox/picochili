//! Per-session provider overrides and bounded usage counters for chat
//! channels (`/model`, `/think`, `/usage`).
//!
//! State is compact JSON persisted atomically under the data directory and
//! capped at [`MAX_CONTROL_SESSIONS`] entries (least-recently-used evicted).
//! No remote catalog is fetched; provider/model validation only accepts the
//! configured provider entries (main + fallbacks).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::{normalize_provider_kind, Config};

/// Maximum number of session entries kept in the bounded state file.
pub const MAX_CONTROL_SESSIONS: usize = 64;
/// Maximum accepted model identifier length.
pub const MAX_MODEL_CHARS: usize = 128;
/// Reasoning levels accepted by `/think`.
pub const THINK_LEVELS: &[&str] = &["off", "low", "medium", "high"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOverride {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCounters {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// `None` means the provider did not report cache tokens (missing, not 0).
    #[serde(default)]
    pub cache_tokens: Option<u64>,
    #[serde(default)]
    pub reported_calls: u64,
    #[serde(default)]
    pub unreported_calls: u64,
    /// Estimated cost in micro-USD (`1 USD = 1_000_000`), only when prices are
    /// configured. `None` means unavailable, never zero.
    #[serde(default)]
    pub cost_micros_usd: Option<u64>,
}

impl UsageCounters {
    pub fn saturating_add(&mut self, other: &UsageCounters) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_tokens = match (self.cache_tokens, other.cache_tokens) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        self.reported_calls = self.reported_calls.saturating_add(other.reported_calls);
        self.unreported_calls = self.unreported_calls.saturating_add(other.unreported_calls);
        self.cost_micros_usd = match (self.cost_micros_usd, other.cost_micros_usd) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        };
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayUsage {
    /// Days since the Unix epoch (UTC).
    #[serde(default)]
    pub day: u64,
    #[serde(default)]
    pub counters: UsageCounters,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionControlState {
    #[serde(default)]
    pub model: Option<ModelOverride>,
    #[serde(default)]
    pub think: Option<String>,
    #[serde(default)]
    pub usage_session: UsageCounters,
    #[serde(default)]
    pub usage_day: DayUsage,
    #[serde(default)]
    last_used: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedState {
    #[serde(default)]
    sessions: BTreeMap<String, SessionControlState>,
}

/// Durable, bounded per-session control and usage state.
pub struct SessionControls {
    path: PathBuf,
    state: PersistedState,
}

impl SessionControls {
    /// Open (or initialize) the state file. A missing file starts empty; a
    /// corrupt file is also recovered as empty rather than aborting the daemon.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let state = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => PersistedState::default(),
        };
        Self { path, state }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn save(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let bytes = serde_json::to_vec(&self.state).map_err(|e| e.to_string())?;
        pico_store::fsutil::atomic_write(&self.path, &bytes).map_err(|e| e.to_string())
    }

    fn touch(&mut self, session: &str) -> &mut SessionControlState {
        let now = crate::paths::now_unix();
        if !self.state.sessions.contains_key(session)
            && self.state.sessions.len() >= MAX_CONTROL_SESSIONS
        {
            if let Some(oldest) = self
                .state
                .sessions
                .iter()
                .min_by_key(|(_, state)| state.last_used)
                .map(|(key, _)| key.clone())
            {
                self.state.sessions.remove(&oldest);
            }
        }
        let entry = self.state.sessions.entry(session.to_string()).or_default();
        entry.last_used = now;
        entry
    }

    pub fn get(&self, session: &str) -> Option<&SessionControlState> {
        self.state.sessions.get(session)
    }

    pub fn model_override(&self, session: &str) -> Option<ModelOverride> {
        self.get(session).and_then(|s| s.model.clone())
    }

    pub fn think_level(&self, session: &str) -> Option<String> {
        self.get(session).and_then(|s| s.think.clone())
    }

    pub fn set_model(&mut self, session: &str, provider: &str, model: &str) -> Result<(), String> {
        self.touch(session).model = Some(ModelOverride {
            provider: provider.to_string(),
            model: model.to_string(),
        });
        self.save()
    }

    pub fn clear_model(&mut self, session: &str) -> Result<(), String> {
        self.touch(session).model = None;
        self.save()
    }

    pub fn set_think(&mut self, session: &str, level: &str) -> Result<(), String> {
        self.touch(session).think = Some(level.to_string());
        self.save()
    }

    pub fn clear_think(&mut self, session: &str) -> Result<(), String> {
        self.touch(session).think = None;
        self.save()
    }

    /// Record one finished turn's provider usage. `usage` is `None` when the
    /// provider reported no usage event at all.
    pub fn record_turn_usage(
        &mut self,
        session: &str,
        day: u64,
        usage: Option<(u64, u64)>,
        cost_micros_usd: Option<u64>,
    ) -> Result<(), String> {
        let mut delta = UsageCounters::default();
        match usage {
            Some((input, output)) => {
                delta.input_tokens = input;
                delta.output_tokens = output;
                delta.reported_calls = 1;
                delta.cost_micros_usd = cost_micros_usd;
            }
            None => {
                delta.unreported_calls = 1;
            }
        }
        let entry = self.touch(session);
        entry.usage_session.saturating_add(&delta);
        if entry.usage_day.day != day {
            entry.usage_day.day = day;
            entry.usage_day.counters = delta.clone();
        } else {
            entry.usage_day.counters.saturating_add(&delta);
        }
        self.save()
    }

    pub fn usage_session(&self, session: &str) -> UsageCounters {
        self.get(session)
            .map(|s| s.usage_session.clone())
            .unwrap_or_default()
    }

    pub fn usage_today(&self, session: &str, day: u64) -> UsageCounters {
        match self.get(session) {
            Some(state) if state.usage_day.day == day => state.usage_day.counters.clone(),
            _ => UsageCounters::default(),
        }
    }
}

/// `(provider_kind, model)` pairs that are configured (main + fallbacks),
/// de-duplicated in configuration order. No remote catalog is consulted.
pub fn configured_models(config: &Config) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |kind: &str, model: &str| {
        let kind = normalize_provider_kind(kind);
        let model = model.trim().to_string();
        if kind.is_empty() || model.is_empty() {
            return;
        }
        if !out.iter().any(|(k, m)| *k == kind && *m == model) {
            out.push((kind, model));
        }
    };
    push(&config.provider.kind, &config.provider.model);
    for fallback in &config.provider.fallbacks {
        push(&fallback.kind, &fallback.model);
    }
    out
}

/// Whether the configured provider advertises an OpenAI-style
/// `reasoning_effort` control.
pub fn reasoning_supported(provider: &crate::config::ProviderConfig) -> bool {
    normalize_provider_kind(&provider.kind) == "openai-compatible"
        && provider.supports_reasoning_effort
}

/// Validate a model identifier: non-empty, bounded, safe ASCII subset.
pub fn valid_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_MODEL_CHARS
        && !model.contains("..")
        && !model.starts_with('/')
        && !model.ends_with('/')
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'))
}

fn find_provider(config: &Config, provider: &str) -> Option<crate::config::ProviderConfig> {
    let provider = normalize_provider_kind(provider);
    if normalize_provider_kind(&config.provider.kind) == provider {
        return Some(config.provider.clone());
    }
    config
        .provider
        .fallbacks
        .iter()
        .find(|fallback| normalize_provider_kind(&fallback.kind) == provider)
        .cloned()
}

/// Apply a session model override to a copy of the config, switching to the
/// matching configured provider (main or fallback) and setting its model.
/// Returns `None` if the provider is not configured.
pub fn apply_model_override(config: &Config, ov: &ModelOverride) -> Option<Config> {
    let provider = find_provider(config, &ov.provider)?;
    let mut effective = config.clone();
    let kind = normalize_provider_kind(&provider.kind);
    if normalize_provider_kind(&config.provider.kind) == kind {
        effective.provider.model = ov.model.clone();
        if kind == "bedrock" {
            effective.provider.model_id = Some(ov.model.clone());
        }
    } else {
        // Promote the matching fallback to primary, keeping its endpoint and
        // credentials; remaining fallbacks stay in place.
        let mut promoted = provider;
        promoted.model = ov.model.clone();
        if kind == "bedrock" {
            promoted.model_id = Some(ov.model.clone());
        }
        effective.provider = promoted;
    }
    Some(effective)
}

/// Apply a session reasoning level to a config copy when supported. Returns
/// `false` when the provider has no reasoning controls.
pub fn apply_think_override(config: &mut Config, level: &str) -> bool {
    if !reasoning_supported(&config.provider) {
        return false;
    }
    config.provider.reasoning_effort = if level == "off" {
        None
    } else {
        Some(level.to_string())
    };
    true
}

/// Estimate cost in micro-USD for a turn using configured integer prices
/// (micro-USD per million tokens). `None` when prices are not configured.
pub fn estimate_cost_micros(
    provider: &crate::config::ProviderConfig,
    input_tokens: u64,
    output_tokens: u64,
) -> Option<u64> {
    let input_rate = provider.price_input_micros_per_million?;
    let output_rate = provider.price_output_micros_per_million?;
    let input = input_tokens.saturating_mul(input_rate) / 1_000_000;
    let output = output_tokens.saturating_mul(output_rate) / 1_000_000;
    Some(input.saturating_add(output))
}

/// Handle `/model [list|reset|provider:model]` for `session`.
pub fn handle_model_command(
    config: &Config,
    controls: &mut SessionControls,
    session: &str,
    arg: Option<&str>,
) -> String {
    let default_kind = normalize_provider_kind(&config.provider.kind);
    let default_model = config.provider.model.clone();
    match arg.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("show") => {
            let current = match controls.model_override(session) {
                Some(ov) => format!("{}:{} (session override)", ov.provider, ov.model),
                None => format!("{default_kind}:{default_model} (config default)"),
            };
            format!("current model: {current}; use /model list to see configured models")
        }
        Some("list") => {
            let models = configured_models(config);
            if models.is_empty() {
                "no providers configured".to_string()
            } else {
                let list = models
                    .iter()
                    .map(|(kind, model)| format!("{kind}:{model}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("configured models: {list}")
            }
        }
        Some("reset") => {
            if let Err(err) = controls.clear_model(session) {
                return format!("error: could not save model reset: {err}");
            }
            format!("model override reset; using config default {default_kind}:{default_model}")
        }
        Some(value) => {
            let (provider, model) = match value.split_once(':') {
                Some((provider, model)) => {
                    (normalize_provider_kind(provider), model.trim().to_string())
                }
                None => (default_kind.clone(), value.to_string()),
            };
            if find_provider(config, &provider).is_none() {
                return format!(
                    "error: provider `{provider}` is not configured (allowed: {})",
                    configured_models(config)
                        .iter()
                        .map(|(k, _)| k.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !valid_model_id(&model) {
                return "error: model must be 1..=128 safe ASCII characters; existing setting kept"
                    .to_string();
            }
            if let Err(err) = controls.set_model(session, &provider, &model) {
                return format!("error: could not save model override: {err}");
            }
            format!("model set for this session: {provider}:{model} (applies to the next turn)")
        }
    }
}

/// Handle `/think [level|reset]` for `session`.
pub fn handle_think_command(
    config: &Config,
    controls: &mut SessionControls,
    session: &str,
    arg: Option<&str>,
) -> String {
    let supported = reasoning_supported(&config.provider);
    match arg.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("show") => {
            let current = controls
                .think_level(session)
                .unwrap_or_else(|| "off (default)".to_string());
            let support = if supported {
                "supported"
            } else {
                "unsupported by provider"
            };
            format!("reasoning level: {current} ({support}; allowed: off, low, medium, high)")
        }
        Some("reset") | Some("off") => {
            if let Err(err) = controls.clear_think(session) {
                return format!("error: could not save reasoning reset: {err}");
            }
            "reasoning level reset to off".to_string()
        }
        Some(level) => {
            let level = level.to_ascii_lowercase();
            if !THINK_LEVELS.contains(&level.as_str()) || level == "off" {
                return format!(
                    "error: unknown reasoning level `{level}`; allowed: off, low, medium, high"
                );
            }
            if !supported {
                return format!(
                    "unsupported: provider kind `{}` has no reasoning controls configured; existing setting kept",
                    normalize_provider_kind(&config.provider.kind)
                );
            }
            if let Err(err) = controls.set_think(session, &level) {
                return format!("error: could not save reasoning level: {err}");
            }
            format!("reasoning level set to {level} for this session (applies to the next turn)")
        }
    }
}

/// Format a usage report, distinguishing missing provider data from zero.
pub fn format_usage(session: &str, scope: &str, counters: &UsageCounters) -> String {
    let tokens = if counters.reported_calls == 0 {
        "input tokens: missing (provider has not reported usage yet; not zero)\noutput tokens: missing (provider has not reported usage yet; not zero)".to_string()
    } else {
        format!(
            "input tokens: {}\noutput tokens: {}",
            counters.input_tokens, counters.output_tokens
        )
    };
    let cache = match counters.cache_tokens {
        Some(tokens) => format!("cache tokens: {tokens}"),
        None => "cache tokens: missing (provider did not report cache usage)".to_string(),
    };
    let cost = match counters.cost_micros_usd {
        Some(micros) => format!(
            "estimated cost: ${}.{:06} USD (estimated from configured prices)",
            micros / 1_000_000,
            micros % 1_000_000
        ),
        None => "estimated cost: unavailable (no price configured; not zero)".to_string(),
    };
    format!(
        "usage ({scope}, session {session}):\n{tokens}\n{cache}\ncalls: reported={} unreported={}\n{cost}",
        counters.reported_calls, counters.unreported_calls
    )
}

/// Handle `/usage [session|today]` for `session`.
pub fn handle_usage_command(
    controls: &SessionControls,
    session: &str,
    arg: Option<&str>,
    now_day: u64,
) -> String {
    match arg.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("session") => {
            format_usage(session, "session", &controls.usage_session(session))
        }
        Some("today") => format_usage(session, "today", &controls.usage_today(session, now_day)),
        Some(other) => format!("usage: /usage [session|today] (unknown scope `{other}`)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_config(root: &Path, extra: &str) -> Config {
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "model-a"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024
{}
[telegram]
token_file = "/nonexistent/token"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4

[[provider.fallback]]
kind = "anthropic"
base_url = "https://anthropic.internalhost.net"
model = "claude-a"
key_file = "/nonexistent/key"
"#,
            root.join("data").display(),
            root.join("work").display(),
            extra
        );
        Config::parse_str(&text).unwrap()
    }

    #[test]
    fn model_override_is_per_session_and_persists_across_restart() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path(), "");
        let path = tmp.path().join("controls.json");
        let mut controls = SessionControls::open(&path);
        let reply = handle_model_command(
            &config,
            &mut controls,
            "s1",
            Some("openai-compatible:model-b"),
        );
        assert!(reply.contains("model set"), "{reply}");
        assert!(handle_model_command(&config, &mut controls, "s2", None).contains("model-a"));
        let ov = controls.model_override("s1").unwrap();
        assert_eq!(ov.provider, "openai-compatible");
        assert_eq!(ov.model, "model-b");
        let effective = apply_model_override(&config, &ov).unwrap();
        assert_eq!(effective.provider.model, "model-b");
        assert_eq!(config.provider.model, "model-a");
        // Fallback provider can be selected by its configured kind.
        let reply = handle_model_command(&config, &mut controls, "s2", Some("anthropic:claude-b"));
        assert!(reply.contains("model set"), "{reply}");
        assert_eq!(controls.model_override("s2").unwrap().provider, "anthropic");

        // Recovery after reopen keeps overrides.
        let reopened = SessionControls::open(&path);
        assert_eq!(reopened.model_override("s1").unwrap().model, "model-b");
        assert_eq!(reopened.model_override("s2").unwrap().provider, "anthropic");
    }

    #[test]
    fn invalid_provider_or_model_leaves_existing_override_intact() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path(), "");
        let mut controls = SessionControls::open(tmp.path().join("controls.json"));
        handle_model_command(
            &config,
            &mut controls,
            "s1",
            Some("openai-compatible:model-b"),
        );
        let bad = handle_model_command(&config, &mut controls, "s1", Some("nope:model-x"));
        assert!(bad.contains("not configured"), "{bad}");
        let bad = handle_model_command(
            &config,
            &mut controls,
            "s1",
            Some("openai-compatible:../bad"),
        );
        assert!(bad.contains("error:"), "{bad}");
        assert_eq!(controls.model_override("s1").unwrap().model, "model-b");
        let reset = handle_model_command(&config, &mut controls, "s1", Some("reset"));
        assert!(reset.contains("reset"), "{reset}");
        assert!(controls.model_override("s1").is_none());
    }

    #[test]
    fn unsupported_reasoning_reports_unsupported_and_keeps_state() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path(), "");
        let mut controls = SessionControls::open(tmp.path().join("controls.json"));
        let reply = handle_think_command(&config, &mut controls, "s1", Some("high"));
        assert!(reply.contains("unsupported"), "{reply}");
        assert!(controls.think_level("s1").is_none());

        let supported = test_config(tmp.path(), "supports_reasoning_effort = true");
        let reply = handle_think_command(&supported, &mut controls, "s1", Some("high"));
        assert!(reply.contains("reasoning level set to high"), "{reply}");
        let mut effective = supported.clone();
        assert!(apply_think_override(&mut effective, "high"));
        assert_eq!(effective.provider.reasoning_effort.as_deref(), Some("high"));
        let reopened = SessionControls::open(controls.path());
        assert_eq!(reopened.think_level("s1").as_deref(), Some("high"));
    }

    #[test]
    fn usage_distinguishes_missing_from_zero_and_tracks_sessions_independently() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(
            tmp.path(),
            "price_input_micros_per_million = 1000000\nprice_output_micros_per_million = 2000000\n",
        );
        let mut controls = SessionControls::open(tmp.path().join("controls.json"));
        let missing = handle_usage_command(&controls, "s1", None, 10);
        assert!(missing.contains("missing"), "{missing}");
        assert!(!missing.contains("input tokens: 0"), "{missing}");

        let cost = estimate_cost_micros(&config.provider, 500, 250);
        assert_eq!(cost, Some(1000));
        controls
            .record_turn_usage("s1", 10, Some((500, 250)), cost)
            .unwrap();
        controls
            .record_turn_usage("s2", 10, Some((1, 0)), Some(1))
            .unwrap();
        controls.record_turn_usage("s2", 10, None, None).unwrap();
        let report = handle_usage_command(&controls, "s1", None, 10);
        assert!(report.contains("input tokens: 500"), "{report}");
        assert!(report.contains("output tokens: 250"), "{report}");
        assert!(report.contains("cache tokens: missing"), "{report}");
        assert!(report.contains("$0.001000 USD"), "{report}");
        let today = handle_usage_command(&controls, "s1", Some("today"), 10);
        assert!(today.contains("input tokens: 500"), "{today}");
        let other = handle_usage_command(&controls, "s2", Some("today"), 10);
        assert!(other.contains("input tokens: 1"), "{other}");
        assert!(other.contains("unreported=1"), "{other}");
        // Next UTC day resets the daily bucket but not the session counters.
        let next_day = handle_usage_command(&controls, "s2", Some("today"), 11);
        assert!(next_day.contains("missing"), "{next_day}");
        let session = handle_usage_command(&controls, "s2", None, 11);
        assert!(session.contains("input tokens: 1"), "{session}");

        let reopened = SessionControls::open(controls.path());
        let report = handle_usage_command(&reopened, "s1", None, 10);
        assert!(report.contains("input tokens: 500"), "{report}");
    }

    #[test]
    fn state_is_bounded_and_recovers_from_corrupt_files() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("controls.json");
        let mut controls = SessionControls::open(&path);
        for index in 0..(MAX_CONTROL_SESSIONS + 5) {
            controls
                .record_turn_usage(&format!("s{index}"), 1, Some((1, 1)), None)
                .unwrap();
        }
        assert!(controls
            .get(&format!("s{}", MAX_CONTROL_SESSIONS + 4))
            .is_some());
        let reopened = SessionControls::open(&path);
        assert!(reopened.state.sessions.len() <= MAX_CONTROL_SESSIONS);

        std::fs::write(&path, b"{not json").unwrap();
        let recovered = SessionControls::open(&path);
        assert!(recovered.get("s0").is_none());
    }
}
