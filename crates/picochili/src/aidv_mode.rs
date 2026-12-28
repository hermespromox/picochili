//! Mode AIDV persistant + résolution des modèles par phase.
//!
//! L'état du mode vit dans `<data_dir>/aidv/mode.json` : un objet JSON dont les
//! clés sont le triplet `owner|chat|repo` et les valeurs `"aidv"` ou `"code"`.
//! Toute lecture absente, tronquée ou illisible retombe sur [`AidvMode::Code`]
//! (fail-safe : aucune mission AIDV n'est ouverte par accident).
//!
//! Les modèles par phase viennent de `[aidv.models]` (`ask`, `itemize`, `do`,
//! `verify`) au format `provider/model` (ou simple `model`), éventuellement
//! surchargés par conversation dans `<data_dir>/aidv/models.json` (clé
//! `owner|chat|repo|phase`). La surcharge par conversation est prioritaire sur
//! la config ; une phase sans override utilise le modèle par défaut de
//! `[provider]`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::{normalize_provider_kind, Config};
use crate::session_controls::{apply_model_override, valid_model_id, ModelOverride};

/// Mode de travail de la conversation pour un dépôt donné.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AidvMode {
    /// Travail direct (défaut) : `/feature` est refusé.
    Code,
    /// Mode AIDV : `/feature` ouvre une mission Ask → Itemize → Do → Verify.
    Aidv,
}

impl AidvMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Aidv => "aidv",
        }
    }

    /// Analyse une valeur de mode (`aidv` / `code`, insensible à la casse).
    /// Retourne `None` pour toute autre valeur ou une chaîne vide.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "aidv" => Some(Self::Aidv),
            "code" => Some(Self::Code),
            _ => None,
        }
    }
}

/// Les quatre phases du flux AIDV, chacune avec son éventuel modèle dédié.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AidvPhase {
    Ask,
    Itemize,
    Do,
    Verify,
}

impl AidvPhase {
    /// Toutes les phases dans l'ordre du flux (utilisé par `/mode`).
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

    /// Analyse une phase (`ask` / `itemize` / `do` / `verify`, insensible à la
    /// casse). Retourne `None` pour toute autre valeur.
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

/// Message renvoyé quand `/feature` est tenté hors mode AIDV.
pub const FEATURE_MODE_REQUIRED: &str = "Mode AIDV inactif : active-le avec /mode aidv";

/// Message d'aide de `/mode`.
pub const MODE_USAGE: &str = "usage: /mode [aidv|code]";

type ModeMap = BTreeMap<String, String>;

fn mode_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("aidv").join("mode.json")
}

fn mode_key(owner: &str, chat: &str, repo: &str) -> String {
    format!("{owner}|{chat}|{repo}")
}

/// Lit la table des modes. Fichier absent, illisible ou JSON invalide → table
/// vide (tous les triplets sont donc en mode `code`).
fn read_mode_map(data_dir: &Path) -> ModeMap {
    match std::fs::read_to_string(mode_path(data_dir)) {
        Ok(text) => serde_json::from_str::<ModeMap>(&text).unwrap_or_default(),
        Err(_) => ModeMap::new(),
    }
}

/// Mode courant pour le triplet `(owner, chat, repo)`. Défaut : [`AidvMode::Code`].
pub fn get_mode(data_dir: &Path, owner: &str, chat: &str, repo: &str) -> AidvMode {
    let map = read_mode_map(data_dir);
    match map.get(&mode_key(owner, chat, repo)).map(String::as_str) {
        Some("aidv") => AidvMode::Aidv,
        _ => AidvMode::Code,
    }
}

/// Enregistre le mode du triplet `(owner, chat, repo)`. Crée les répertoires
/// manquants et écrit atomiquement (fichier temporaire + `rename`), en
/// préservant les autres clés déjà présentes dans `mode.json`.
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

/// Écrit atomiquement une table JSON (clé → valeur) dans `path`, en créant
/// les répertoires parents manquants.
fn write_json_map(path: &Path, map: &ModeMap) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "création du répertoire {} impossible: {error}",
                parent.display()
            )
        })?;
    }
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("fichier");
    let bytes = serde_json::to_vec_pretty(map)
        .map_err(|error| format!("encodage de {name} impossible: {error}"))?;
    pico_store::fsutil::atomic_write(path, &bytes).map_err(|error| {
        format!(
            "écriture atomique de {} impossible: {error}",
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

/// Lit la table des surcharges de modèle par conversation.
/// Fichier absent, illisible ou JSON invalide → table vide.
fn read_models_map(data_dir: &Path) -> ModeMap {
    match std::fs::read_to_string(models_path(data_dir)) {
        Ok(text) => serde_json::from_str::<ModeMap>(&text).unwrap_or_default(),
        Err(_) => ModeMap::new(),
    }
}

/// Surcharge de modèle persistée pour `(owner, chat, repo, phase)`.
/// Fichier absent, corrompu ou valeur inexploitable → `None`.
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

/// Enregistre la surcharge de modèle de `phase` pour la conversation
/// `(owner, chat, repo)`. La spec doit être valide ([`parse_model_spec`]) :
/// sinon `Err` est retourné sans rien écrire. Écriture atomique, les autres
/// clés de `models.json` sont préservées.
pub fn set_phase_override(
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    phase: AidvPhase,
    spec: &str,
) -> Result<(), String> {
    if parse_model_spec(spec).is_none() {
        return Err(format!("spécification de modèle invalide: `{spec}`"));
    }
    let mut map = read_models_map(data_dir);
    map.insert(
        models_key(owner, chat, repo, phase),
        spec.trim().to_string(),
    );
    write_json_map(&models_path(data_dir), &map)
}

/// Supprime la surcharge de modèle de `phase` pour la conversation
/// `(owner, chat, repo)`. Clé absente → `Ok(())` (aucune écriture).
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

/// Analyse une spécification de modèle `provider/model`.
///
/// * `"provider/model"` → `Some((Some("provider"), "model"))` si les deux
///   parties sont non vides ;
/// * une seule chaîne non vide sans `/` → `Some((None, "model"))` (le
///   provider par défaut est conservé) ;
/// * vide, ou `/` avec une partie vide → `None`.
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

/// Résout l'override de modèle configuré pour `phase` (`[aidv.models]`).
/// `None` si la phase n'a pas d'override (ou une valeur vide/invalide).
pub fn resolve_phase_model(config: &Config, phase: AidvPhase) -> Option<(Option<String>, String)> {
    let raw = match phase {
        AidvPhase::Ask => config.aidv.models.ask.as_deref(),
        AidvPhase::Itemize => config.aidv.models.itemize.as_deref(),
        AidvPhase::Do => config.aidv.models.r#do.as_deref(),
        AidvPhase::Verify => config.aidv.models.verify.as_deref(),
    }?;
    parse_model_spec(raw)
}

/// Applique l'override `(provider, model)` sur une copie de la config.
///
/// * provider absent → seul `provider.model` change (et `provider.model_id`
///   pour un provider bedrock) ;
/// * provider présent → correspondance par `kind` (provider principal ou
///   fallback, via [`apply_model_override`]), puis par `preset` configuré.
///   Si aucun provider configuré ne correspond, l'override est ignoré et la
///   config est retournée inchangée : on ne devine pas un endpoint inconnu.
///
/// Limite assumée : un identifiant de modèle jugé invalide par
/// [`valid_model_id`] est également ignoré (config inchangée).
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
        // Promotion du fallback correspondant comme provider principal, comme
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

/// Résout l'override effectif de `phase` pour une conversation : la surcharge
/// persistée dans `models.json` est prioritaire sur `[aidv.models]` ; sans
/// surcharge (ou surcharge inexploitable), retombe sur
/// [`resolve_phase_model`].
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

/// Applique une résolution `(provider, model)` déjà calculée sur une copie de
/// `config` (config inchangée si `None` ou override inexploitable).
fn apply_resolved_phase_model(
    config: &Config,
    resolved: Option<(Option<String>, String)>,
) -> Config {
    let Some((provider, model)) = resolved else {
        return config.clone();
    };
    apply_phase_override(config, provider.as_deref(), &model).unwrap_or_else(|| config.clone())
}

/// Clone `config` en appliquant l'override de modèle de `phase` s'il existe.
/// Sans override (ou override inexploitable), la config est retournée telle
/// quelle (clone inchangé).
pub fn apply_phase_model(config: &Config, phase: AidvPhase) -> Config {
    apply_resolved_phase_model(config, resolve_phase_model(config, phase))
}

/// Clone `config` en appliquant l'override de modèle résolu **par
/// conversation** pour `phase` : surcharge `models.json` d'abord, sinon
/// `[aidv.models]`, sinon config inchangée (mêmes limites que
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

/// Libellé lisible de la résolution effective d'une phase : override ou
/// « défaut » avec le modèle par défaut de `[provider]`.
pub fn phase_model_label(config: &Config, phase: AidvPhase) -> String {
    match resolve_phase_model(config, phase) {
        Some((Some(provider), model)) => format!("{provider}/{model} (override)"),
        Some((None, model)) => format!("{model} (override)"),
        None => format!(
            "défaut ({}:{})",
            normalize_provider_kind(&config.provider.kind),
            config.provider.model
        ),
    }
}

/// Texte de `/mode [aidv|code]` : affichage (args vide) ou changement de mode.
///
/// `repo` est le chemin du dépôt de travail du daemon (clé stable du triplet).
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
                "mode: {}\ndépôt: {repo}\nrequire_gates: {}\nworktree_root: {}",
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
                    "\nmodèle {}: {}",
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
                        "mode AIDV activé pour le dépôt {repo} (aucun travail lancé ; ouvre une mission avec /feature <demande>)"
                    ),
                    AidvMode::Code => format!(
                        "mode code activé pour le dépôt {repo} (les missions AIDV en cours gardent leur contrat)"
                    ),
                },
                Err(error) => format!("erreur mode AIDV: {error}"),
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

        // Fichier absent → Code par défaut.
        assert_eq!(
            get_mode(&data, "alice", "chat-1", "/repo/a"),
            AidvMode::Code
        );

        // Activation isolée par triplet : un autre chat reste Code.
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

        // Persistance après relecture disque + préservation des autres clés.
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

        // Fichier illisible → Code (fail-safe), sans panique.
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

        // Override avec provider correspondant au kind configuré.
        let ask = apply_phase_model(&config, AidvPhase::Ask);
        assert_eq!(ask.provider.model, "ask-model");
        assert_eq!(ask.provider.kind, "openai-compatible");
        assert_eq!(ask.provider.base_url, config.provider.base_url);

        // Override sans provider : seul le modèle change.
        let itemize = apply_phase_model(&config, AidvPhase::Itemize);
        assert_eq!(itemize.provider.model, "itemize-model");

        // Provider inconnu : config inchangée (limite documentée).
        let do_phase = apply_phase_model(&config, AidvPhase::Do);
        assert_eq!(do_phase.provider.model, config.provider.model);

        // Aucun override : config inchangée (clone).
        let verify = apply_phase_model(&config, AidvPhase::Verify);
        assert_eq!(verify, config);
    }
}