//! Persistent AIDV mode + per-phase model resolution.
//!
//! The mode state lives in `<data_dir>/aidv/mode.json`: a JSON object whose
//! keys are the triplet `owner|chat|repo` and values `"aidv"` or `"code"`.
//! Any missing, truncated or unreadable read falls back to [`AidvMode::Code`]
//! (fail-safe: no AIDV mission is opened by accident).
//!
//! Per-phase models come from `[aidv.models]` (`ask`, `itemize`, `do`,
//! `verify`) in `provider/model` format (or plain `model`), optionally
//! overridden per conversation in `<data_dir>/aidv/models.json` (key
//! `owner|chat|repo|phase`). The per-conversation override has priority over
//! the config; a phase without override uses the default model of
//! `[provider]`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::{normalize_provider_kind, Config};
use crate::session_controls::{apply_model_override, valid_model_id, ModelOverride};

/// Working mode of the conversation for a given repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AidvMode {
    /// Direct work (default): `/feature` is refused.
    Code,
    /// AIDV mode: `/feature` opens an Ask → Itemize → Do → Verify mission.
    Aidv,
}

impl AidvMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Aidv => "aidv",
        }
    }

    /// Parses a mode value (`aidv` / `code`, case-insensitive).
    /// Returns `None` for any other value or an empty string.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "aidv" => Some(Self::Aidv),
            "code" => Some(Self::Code),
            _ => None,
        }
    }
}

/// The four phases of the AIDV flow, each with its eventual dedicated model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AidvPhase {
    Ask,
    Itemize,
    Do,
    Verify,
}

impl AidvPhase {
    /// All phases in flow order (used by `/mode`).
    pub const ALL: [AidvPhase; 4] = [
        AidvPhase::Ask,
        AidvPhase::Itemize,
        AidvPhase::Do,
        AidvPhase::Verify,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Itemize => "itemize",
            Self::Do => "do",
            Self::Verify => "verify",
        }
    }

    /// Parses a phase (`ask` / `itemize` / `do` / `verify`, case-insensitive).
    /// Returns `None` for any other value.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "itemize" => Some(Self::Itemize),
            "do" => Some(Self::Do),
            "verify" => Some(Self::Verify),
            _ => None,
        }
    }
}

/// Message returned when `/feature` is attempted outside AIDV mode.
pub const FEATURE_MODE_REQUIRED: &str = "AIDV mode inactive: enable it with /mode aidv";

/// Help message of `/mode`.
pub const MODE_USAGE: &str = "usage: /mode [aidv|code]";

type ModeMap = BTreeMap<String, String>;

fn mode_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("aidv").join("mode.json")
}

fn mode_key(owner: &str, chat: &str, repo: &str) -> String {
    format!("{owner}|{chat}|{repo}")
}

/// Reads the modes table. Missing file, unreadable or invalid JSON → empty
/// table (all triplets are therefore in `code` mode).
fn read_mode_map(data_dir: &Path) -> ModeMap {
    match std::fs::read_to_string(mode_path(data_dir)) {
        Ok(text) => serde_json::from_str::<ModeMap>(&text).unwrap_or_default(),
        Err(_) => ModeMap::new(),
    }
}

/// Current mode for the triplet `(owner, chat, repo)`. Default: [`AidvMode::Code`].
pub fn get_mode(data_dir: &Path, owner: &str, chat: &str, repo: &str) -> AidvMode {
    let map = read_mode_map(data_dir);
    match map.get(&mode_key(owner, chat, repo)).map(String::as_str) {
        Some("aidv") => AidvMode::Aidv,
        _ => AidvMode::Code,
    }
}

/// Records the mode of the triplet `(owner, chat, repo)`. Creates the missing
/// directories and writes atomically (temp file + `rename`), preserving the
/// other keys already present in `mode.json`.
pub fn set_mode(
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    mode: AidvMode,
) -> Result<(), String> {
    let mut map = read_mode_map(data_dir);
    map.insert(mode_key(owner, chat, repo), mode.as_str().to_string());
    write_json_map(&mode_path(data_dir), &map)
}

/// Atomically writes a JSON table (key → value) into `path`, creating the
/// missing parent directories.
fn write_json_map(path: &Path, map: &ModeMap) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let bytes = serde_json::to_vec_pretty(map)
        .map_err(|error| format!("cannot encode {name}: {error}"))?;
    pico_store::fsutil::atomic_write(path, &bytes).map_err(|error| {
        format!(
            "cannot atomically write {}: {error}",
            path.display()
        )
    })
}

fn models_path(data_dir: &Path) -> PathBuf {
    data_dir.join("aidv").join("models.json")
}

fn models_key(owner: &str, chat: &str, repo: &str, phase: AidvPhase) -> String {
    format!("{owner}|{chat}|{repo}|{}", phase.as_str())
}

/// Reads the per-conversation model overrides table.
/// Missing file, unreadable or invalid JSON → empty table.
fn read_models_map(data_dir: &Path) -> ModeMap {
    match std::fs::read_to_string(models_path(data_dir)) {
        Ok(text) => serde_json::from_str::<ModeMap>(&text).unwrap_or_default(),
        Err(_) => ModeMap::new(),
    }
}

/// Model override persisted for `(owner, chat, repo, phase)`.
/// Missing file, corrupted or unusable value → `None`.
pub fn get_phase_override(
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    phase: AidvPhase,
) -> Option<String> {
    let map = read_models_map(data_dir);
    let raw = map.get(&models_key(owner, chat, repo, phase))?;
    parse_model_spec(raw)?;
    Some(raw.clone())
}

/// Records the model override of `phase` for the conversation
/// `(owner, chat, repo)`. The spec must be valid ([`parse_model_spec`]):
/// otherwise `Err` is returned without writing anything. Atomic write, the other
/// keys of `models.json` are preserved.
pub fn set_phase_override(
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    phase: AidvPhase,
    spec: &str,
) -> Result<(), String> {
    if parse_model_spec(spec).is_none() {
        return Err(format!("invalid model specification: `{spec}`"));
    }
    let mut map = read_models_map(data_dir);
    map.insert(
        models_key(owner, chat, repo, phase),
        spec.trim().to_string(),
    );
    write_json_map(&models_path(data_dir), &map)
}

/// Removes the model override of `phase` for the conversation
/// `(owner, chat, repo)`. Missing key → `Ok(())` (no write).
pub fn clear_phase_override(
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    phase: AidvPhase,
) -> Result<(), String> {
    let mut map = read_models_map(data_dir);
    if map
        .remove(&models_key(owner, chat, repo, phase))
        .is_none()
    {
        return Ok(());
    }
    write_json_map(&models_path(data_dir), &map)
}

/// Parses a model specification `provider/model`.
///
/// * `"provider/model"` → `Some((Some("provider"), "model"))` if both
///   parts are non-empty;
/// * a single non-empty string without `/` → `Some((None, "model"))` (the
///   default provider is kept);
/// * empty, or `/` with an empty part → `None`.
pub fn parse_model_spec(spec: &str) -> Option<(Option<String>, String)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    match spec.split_once('/') {
        Some((provider, model)) => {
            let provider = provider.trim();
            let model = model.trim();
            if provider.is_empty() || model.is_empty() {
                None
            } else {
                Some((Some(provider.to_string()), model.to_string()))
            }
        }
        None => Some((None, spec.to_string())),
    }
}

/// Resolves the configured model override for `phase` (`[aidv.models]`).
/// `None` if the phase has no override (or an empty/invalid value).
pub fn resolve_phase_model(config: &Config, phase: AidvPhase) -> Option<(Option<String>, String)> {
    let raw = match phase {
        AidvPhase::Ask => config.aidv.models.ask.as_deref(),
        AidvPhase::Itemize => config.aidv.models.itemize.as_deref(),
        AidvPhase::Do => config.aidv.models.r#do.as_deref(),
        AidvPhase::Verify => config.aidv.models.verify.as_deref(),
    }?;
    parse_model_spec(raw)
}

/// Applies the `(provider, model)` override on a copy of the config.
///
/// * provider absent → only `provider.model` changes (and `provider.model_id`
///   for a bedrock provider);
/// * provider present → match by `kind` (main provider or
///   fallback, via [`apply_model_override`]), then by configured `preset`.
///   If no configured provider matches, the override is ignored and the
///   config is returned unchanged: an unknown endpoint is never guessed.
///
/// Assumed limitation: a model identifier deemed invalid by
/// [`valid_model_id`] is also ignored (config unchanged).
fn apply_phase_override(config: &Config, provider: Option<&str>, model: &str) -> Option<Config> {
    if !valid_model_id(model) {
        return None;
    }
    let Some(provider) = provider.map(str::trim).filter(|value| !value.is_empty()) else {
        let mut effective = config.clone();
        let kind = normalize_provider_kind(&effective.provider.kind);
        effective.provider.model = model.to_string();
        if kind == "bedrock" {
            effective.provider.model_id = Some(model.to_string());
        }
        return Some(effective);
    };

    if let Some(effective) = apply_model_override(
        config,
        &ModelOverride {
            provider: provider.to_string(),
            model: model.to_string(),
        },
    ) {
        return Some(effective);
    }

    let matches_preset = |candidate: &crate::config::ProviderConfig| {
        candidate
            .preset
            .as_deref()
            .map(|preset| preset.trim().eq_ignore_ascii_case(provider))
            .unwrap_or(false)
    };
    if matches_preset(&config.provider) {
        let mut effective = config.clone();
        let kind = normalize_provider_kind(&effective.provider.kind);
        effective.provider.model = model.to_string();
        if kind == "bedrock" {
            effective.provider.model_id = Some(model.to_string());
        }
        return Some(effective);
    }
    if let Some(fallback) = config
        .provider
        .fallbacks
        .iter()
        .find(|fallback| matches_preset(fallback))
    {
        // Promotion of the matching fallback as main provider, like
        // `session_controls::apply_model_override`.
        let mut effective = config.clone();
        let mut promoted = fallback.clone();
        let kind = normalize_provider_kind(&promoted.kind);
        promoted.model = model.to_string();
        if kind == "bedrock" {
            promoted.model_id = Some(model.to_string());
        }
        effective.provider = promoted;
        return Some(effective);
    }
    None
}

/// Resolves the effective override of `phase` for a conversation: the override
/// persisted in `models.json` has priority over `[aidv.models]`; without
/// override (or unusable override), falls back to [`resolve_phase_model`].
pub fn resolve_phase_model_for(
    config: &Config,
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    phase: AidvPhase,
) -> Option<(Option<String>, String)> {
    if let Some(parsed) =
        get_phase_override(data_dir, owner, chat, repo, phase).and_then(|raw| parse_model_spec(&raw))
    {
        return Some(parsed);
    }
    resolve_phase_model(config, phase)
}

/// Applies an already computed `(provider, model)` resolution on a copy of
/// `config` (config unchanged if `None` or unusable override).
fn apply_resolved_phase_model(
    config: &Config,
    resolved: Option<(Option<String>, String)>,
) -> Config {
    let Some((provider, model)) = resolved else {
        return config.clone();
    };
    apply_phase_override(config, provider.as_deref(), &model).unwrap_or_else(|| config.clone())
}

/// Clones `config` applying the model override of `phase` if it exists.
/// Without override (or unusable override), the config is returned as is
/// (unchanged clone).
pub fn apply_phase_model(config: &Config, phase: AidvPhase) -> Config {
    apply_resolved_phase_model(config, resolve_phase_model(config, phase))
}

/// Clones `config` applying the model override resolved **per
/// conversation** for `phase`: `models.json` override first, otherwise
/// `[aidv.models]`, otherwise config unchanged (same limitations as
/// [`apply_phase_model`]).
pub fn apply_phase_model_for(
    config: &Config,
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    phase: AidvPhase,
) -> Config {
    apply_resolved_phase_model(
        config,
        resolve_phase_model_for(config, data_dir, owner, chat, repo, phase),
    )
}

/// Readable label of the effective resolution of a phase: override or
/// "default" with the default model of `[provider]`.
pub fn phase_model_label(config: &Config, phase: AidvPhase) -> String {
    match resolve_phase_model(config, phase) {
        Some((Some(provider), model)) => format!("{provider}/{model} (override)"),
        Some((None, model)) => format!("{model} (override)"),
        None => format!(
            "default ({}:{})",
            normalize_provider_kind(&config.provider.kind),
            config.provider.model
        ),
    }
}

/// Text of `/mode [aidv|code]`: display (empty args) or mode change.
///
/// `repo` is the working repository path of the daemon (stable triplet key).
pub fn mode_reply(
    config: &Config,
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    args: &str,
) -> String {
    let arg = args.trim().to_ascii_lowercase();
    match arg.as_str() {
        "" => {
            let mode = get_mode(data_dir, owner, chat, repo);
            let worktree_root = match config.aidv.worktree_root.as_deref() {
                Some(root) if !root.trim().is_empty() => root.trim().to_string(),
                _ => data_dir.join("aidv").join("worktrees").display().to_string(),
            };
            let mut out = format!(
                "mode: {}\nrepo: {repo}\nrequire_gates: {}\nworktree_root: {}",
                mode.as_str(),
                if config.aidv.require_gates {
                    "true"
                } else {
                    "false"
                },
                worktree_root
            );
            for phase in AidvPhase::ALL {
                out.push_str(&format!(
                    "\nmodel {}: {}",
                    phase.as_str(),
                    phase_model_label(config, phase)
                ));
            }
            out
        }
        "aidv" | "code" => {
            let mode = if arg == "aidv" {
                AidvMode::Aidv
            } else {
                AidvMode::Code
            };
            match set_mode(data_dir, owner, chat, repo, mode) {
                Ok(()) => match mode {
                    AidvMode::Aidv => format!(
                        "AIDV mode enabled for repository {repo} (no work launched; open a mission with /feature <request>)"
                    ),
                    AidvMode::Code => format!(
                        "code mode enabled for repository {repo} (in-progress AIDV missions keep their contract)"
                    ),
                },
                Err(error) => format!("AIDV mode error: {error}"),
            }
        }
        _ => MODE_USAGE.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use tempfile::TempDir;

    const CONFIG_TOML: &str = r#"schema_version = 1
data_dir = "/tmp/picochili-data"
workspace = "/tmp/picochili-work"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024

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
"#;

    fn config_with_extra(extra: &str) -> Config {
        Config::parse_str(&format!("{CONFIG_TOML}{extra}")).unwrap()
    }

    #[test]
    fn parse_model_spec_splits_provider_and_model() {
        assert_eq!(parse_model_spec(""), None);
        assert_eq!(parse_model_spec("   "), None);
        assert_eq!(parse_model_spec("/model"), None);
        assert_eq!(parse_model_spec("provider/"), None);
        assert_eq!(
            parse_model_spec("openrouter/claude-3.5"),
            Some((Some("openrouter".to_string()), "claude-3.5".to_string()))
        );
        assert_eq!(
            parse_model_spec("  openai-compatible / qwen3  "),
            Some((Some("openai-compatible".to_string()), "qwen3".to_string()))
        );
        assert_eq!(
            parse_model_spec("qwen3-8b-instruct"),
            Some((None, "qwen3-8b-instruct".to_string()))
        );
        assert_eq!(
            parse_model_spec("openrouter/anthropic/claude-3.5"),
            Some((
                Some("openrouter".to_string()),
                "anthropic/claude-3.5".to_string()
            ))
        );
    }

    #[test]
    fn mode_round_trip_defaults_and_other_keys_preserved() {
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("data");

        // Missing file → Code by default.
        assert_eq!(
            get_mode(&data, "alice", "chat-1", "/repo/a"),
            AidvMode::Code
        );

        // Activation isolated by triplet: another chat stays Code.
        set_mode(&data, "alice", "chat-1", "/repo/a", AidvMode::Aidv).unwrap();
        assert_eq!(
            get_mode(&data, "alice", "chat-1", "/repo/a"),
            AidvMode::Aidv
        );
        assert_eq!(
            get_mode(&data, "alice", "chat-2", "/repo/a"),
            AidvMode::Code
        );
        assert_eq!(
            get_mode(&data, "alice", "chat-1", "/repo/b"),
            AidvMode::Code
        );
        assert_eq!(
            get_mode(&data, "bob", "chat-1", "/repo/a"),
            AidvMode::Code
        );

        // Persistence after disk re-read + preservation of other keys.
        set_mode(&data, "alice", "chat-2", "/repo/a", AidvMode::Aidv).unwrap();
        set_mode(&data, "alice", "chat-1", "/repo/a", AidvMode::Code).unwrap();
        let raw = std::fs::read_to_string(data.join("aidv").join("mode.json")).unwrap();
        let map: BTreeMap<String, String> = serde_json::from_str(&raw).unwrap();
        assert_eq!(map.get("alice|chat-1|/repo/a").map(String::as_str), Some("code"));
        assert_eq!(map.get("alice|chat-2|/repo/a").map(String::as_str), Some("aidv"));
        assert_eq!(
            get_mode(&data, "alice", "chat-2", "/repo/a"),
            AidvMode::Aidv
        );

        // Unreadable file → Code (fail-safe), without panic.
        std::fs::write(data.join("aidv").join("mode.json"), b"{not json").unwrap();
        assert_eq!(
            get_mode(&data, "alice", "chat-2", "/repo/a"),
            AidvMode::Code
        );
    }

    #[test]
    fn resolve_phase_model_reads_each_phase_override() {
        let config = config_with_extra(
            "\n[aidv.models]\nask = \"openrouter/claude-ask\"\nitemize = \"qwen3-itemize\"\ndo = \"\"\n",
        );
        assert_eq!(
            resolve_phase_model(&config, AidvPhase::Ask),
            Some((Some("openrouter".to_string()), "claude-ask".to_string()))
        );
        assert_eq!(
            resolve_phase_model(&config, AidvPhase::Itemize),
            Some((None, "qwen3-itemize".to_string()))
        );
        assert_eq!(resolve_phase_model(&config, AidvPhase::Do), None);
        assert_eq!(resolve_phase_model(&config, AidvPhase::Verify), None);

        let base = config_with_extra("");
        for phase in AidvPhase::ALL {
            assert_eq!(resolve_phase_model(&base, phase), None);
        }
    }

    #[test]
    fn apply_phase_model_changes_provider_on_override_and_keeps_default_otherwise() {
        let config = config_with_extra(
            "\n[aidv.models]\nask = \"openai-compatible/ask-model\"\nitemize = \"itemize-model\"\ndo = \"unknown-provider/do-model\"\n",
        );

        // Override with a provider matching the configured kind.
        let ask = apply_phase_model(&config, AidvPhase::Ask);
        assert_eq!(ask.provider.model, "ask-model");
        assert_eq!(ask.provider.kind, "openai-compatible");
        assert_eq!(ask.provider.base_url, config.provider.base_url);

        // Override without provider: only the model changes.
        let itemize = apply_phase_model(&config, AidvPhase::Itemize);
        assert_eq!(itemize.provider.model, "itemize-model");

        // Unknown provider: config unchanged (documented limitation).
        let do_phase = apply_phase_model(&config, AidvPhase::Do);
        assert_eq!(do_phase.provider.model, config.provider.model);

        // No override: config unchanged (clone).
        let verify = apply_phase_model(&config, AidvPhase::Verify);
        assert_eq!(verify, config);
    }
}