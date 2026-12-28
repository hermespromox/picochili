//! Tests d'intégration du mode AIDV persistant, de la config `[aidv]` avec
//! modèles par phase, de la résolution/override de modèle et de `/mode`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use pico_gateway::telegram::{parse_command, Command};
use picochili::aidv_mode::{
    apply_phase_model, get_mode, mode_reply, parse_model_spec, phase_model_label,
    resolve_phase_model, set_mode, AidvMode, AidvPhase, FEATURE_MODE_REQUIRED, MODE_USAGE,
};
use picochili::config::Config;

const BASE_TOML: &str = r#"schema_version = 1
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

fn test_config(extra: &str) -> Config {
    Config::parse_str(&format!("{BASE_TOML}{extra}")).expect("config de test valide")
}

#[test]
fn mode_is_isolated_by_owner_chat_and_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");

    // Défaut sans fichier : Code.
    assert_eq!(
        get_mode(&data, "alice", "chat-1", "/repo/a"),
        AidvMode::Code
    );

    set_mode(&data, "alice", "chat-1", "/repo/a", AidvMode::Aidv).unwrap();
    assert_eq!(
        get_mode(&data, "alice", "chat-1", "/repo/a"),
        AidvMode::Aidv
    );
    // Deux chats séparés : l'autre conversation et l'autre dépôt restent Code.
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

    // Réglages multiples : chaque triplet conserve sa valeur.
    set_mode(&data, "alice", "chat-2", "/repo/a", AidvMode::Aidv).unwrap();
    set_mode(&data, "bob", "chat-1", "/repo/a", AidvMode::Aidv).unwrap();
    set_mode(&data, "alice", "chat-1", "/repo/a", AidvMode::Code).unwrap();
    assert_eq!(
        get_mode(&data, "alice", "chat-1", "/repo/a"),
        AidvMode::Code
    );
    assert_eq!(
        get_mode(&data, "alice", "chat-2", "/repo/a"),
        AidvMode::Aidv
    );
    assert_eq!(
        get_mode(&data, "bob", "chat-1", "/repo/a"),
        AidvMode::Aidv
    );

    // Persistance après relecture directe du fichier JSON.
    let raw = std::fs::read_to_string(data.join("aidv").join("mode.json")).unwrap();
    let map: BTreeMap<String, String> = serde_json::from_str(&raw).unwrap();
    assert_eq!(map.len(), 3);
    assert_eq!(map["alice|chat-1|/repo/a"], "code");
    assert_eq!(map["alice|chat-2|/repo/a"], "aidv");
    assert_eq!(map["bob|chat-1|/repo/a"], "aidv");
    assert_eq!(
        get_mode(&data, "alice", "chat-2", "/repo/a"),
        AidvMode::Aidv
    );
}

#[test]
fn mode_defaults_to_code_on_missing_or_corrupt_file() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("absent");
    assert_eq!(get_mode(&data, "o", "c", "r"), AidvMode::Code);
    assert!(!data.join("aidv").join("mode.json").exists());

    let corrupt = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(corrupt.path().join("aidv")).unwrap();
    std::fs::write(corrupt.path().join("aidv").join("mode.json"), b"not json").unwrap();
    assert_eq!(get_mode(corrupt.path(), "o", "c", "r"), AidvMode::Code);

    // Valeur de mode inconnue → Code.
    std::fs::write(
        corrupt.path().join("aidv").join("mode.json"),
        b"{\"o|c|r\":\"other\"}",
    )
    .unwrap();
    assert_eq!(get_mode(corrupt.path(), "o", "c", "r"), AidvMode::Code);

    assert_eq!(AidvMode::parse("AIDV"), Some(AidvMode::Aidv));
    assert_eq!(AidvMode::parse("code"), Some(AidvMode::Code));
    assert_eq!(AidvMode::parse("nope"), None);
}

#[test]
fn config_aidv_section_parses_defaults_and_models() {
    // Section absente → défauts.
    let base = test_config("");
    assert!(base.aidv.worktree_root.is_none());
    assert!(base.aidv.require_gates);
    assert!(base.aidv.models.ask.is_none());
    assert!(base.aidv.models.itemize.is_none());
    assert!(base.aidv.models.r#do.is_none());
    assert!(base.aidv.models.verify.is_none());

    // Section complète avec modèles.
    let full = test_config(
        "\n[aidv]\nworktree_root = \"/srv/aidv/worktrees\"\nrequire_gates = false\n\n[aidv.models]\nask = \"openrouter/claude-ask\"\nitemize = \"openrouter/claude-itemize\"\ndo = \"openai-compatible/do-model\"\nverify = \"anthropic/claude-verify\"\n",
    );
    assert_eq!(
        full.aidv.worktree_root.as_deref(),
        Some("/srv/aidv/worktrees")
    );
    assert!(!full.aidv.require_gates);
    assert_eq!(
        full.aidv.models.ask.as_deref(),
        Some("openrouter/claude-ask")
    );
    assert_eq!(
        full.aidv.models.itemize.as_deref(),
        Some("openrouter/claude-itemize")
    );
    assert_eq!(
        full.aidv.models.r#do.as_deref(),
        Some("openai-compatible/do-model")
    );
    assert_eq!(
        full.aidv.models.verify.as_deref(),
        Some("anthropic/claude-verify")
    );

    // Section partielle : les défauts manquants restent appliqués.
    let partial = test_config("\n[aidv.models]\nask = \"provider/model\"\n");
    assert!(partial.aidv.worktree_root.is_none());
    assert!(partial.aidv.require_gates);
    assert_eq!(partial.aidv.models.ask.as_deref(), Some("provider/model"));
    assert!(partial.aidv.models.r#do.is_none());
}

#[test]
fn model_spec_parsing_and_phase_resolution() {
    assert_eq!(parse_model_spec(""), None);
    assert_eq!(parse_model_spec("provider/"), None);
    assert_eq!(parse_model_spec("/model"), None);
    assert_eq!(
        parse_model_spec("openrouter/claude-3"),
        Some((Some("openrouter".to_string()), "claude-3".to_string()))
    );
    assert_eq!(
        parse_model_spec("qwen3-8b-instruct"),
        Some((None, "qwen3-8b-instruct".to_string()))
    );

    let config = test_config(
        "\n[aidv.models]\nask = \"openrouter/ask-model\"\nitemize = \"itemize-model\"\n",
    );
    assert_eq!(
        resolve_phase_model(&config, AidvPhase::Ask),
        Some((Some("openrouter".to_string()), "ask-model".to_string()))
    );
    assert_eq!(
        resolve_phase_model(&config, AidvPhase::Itemize),
        Some((None, "itemize-model".to_string()))
    );
    assert_eq!(resolve_phase_model(&config, AidvPhase::Do), None);
    assert_eq!(resolve_phase_model(&config, AidvPhase::Verify), None);
}

#[test]
fn apply_phase_model_overrides_configured_provider_model() {
    let config = test_config(
        "\n[aidv.models]\nask = \"openai-compatible/ask-model\"\nitemize = \"itemize-only\"\ndo = \"unknown-provider/do-model\"\nverify = \"openai-compatible/verify-model\"\n",
    );

    // Provider correspondant au kind configuré → modèle remplacé.
    let ask = apply_phase_model(&config, AidvPhase::Ask);
    assert_eq!(ask.provider.model, "ask-model");
    assert_eq!(ask.provider.kind, "openai-compatible");
    assert_eq!(ask.provider.base_url, config.provider.base_url);

    // Sans provider → même provider, nouveau modèle.
    let itemize = apply_phase_model(&config, AidvPhase::Itemize);
    assert_eq!(itemize.provider.model, "itemize-only");

    let verify = apply_phase_model(&config, AidvPhase::Verify);
    assert_eq!(verify.provider.model, "verify-model");

    // Provider inconnu → config inchangée (limite documentée).
    let do_phase = apply_phase_model(&config, AidvPhase::Do);
    assert_eq!(do_phase.provider.model, config.provider.model);

    // Base sans override → config identique.
    let base = test_config("");
    for phase in AidvPhase::ALL {
        assert_eq!(apply_phase_model(&base, phase), base);
    }
}

#[test]
fn mode_reply_displays_defaults_and_activates_aidv_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(
        "\n[aidv]\nrequire_gates = false\n\n[aidv.models]\nask = \"openai-compatible/ask-model\"\n",
    );
    let repo = "/tmp/repo-demo";

    // Affichage par défaut : mode code, dépôt, gates, 4 phases.
    let shown = mode_reply(&config, tmp.path(), "alice", "chat-1", repo, "");
    assert!(shown.contains("mode: code"), "{shown}");
    assert!(shown.contains(repo), "{shown}");
    assert!(shown.contains("require_gates: false"), "{shown}");
    assert!(shown.contains("modèle ask: openai-compatible/ask-model (override)"), "{shown}");
    assert!(
        shown.contains("modèle itemize: défaut (openai-compatible:qwen3-8b-instruct)"),
        "{shown}"
    );
    assert!(shown.contains("modèle do: défaut"), "{shown}");
    assert!(shown.contains("modèle verify: défaut"), "{shown}");

    // Activation : le mode est persisté pour le triplet et affiché.
    let activated = mode_reply(&config, tmp.path(), "alice", "chat-1", repo, "aidv");
    assert!(activated.contains("mode AIDV activé"), "{activated}");
    assert_eq!(
        get_mode(tmp.path(), "alice", "chat-1", repo),
        AidvMode::Aidv
    );
    let shown = mode_reply(&config, tmp.path(), "alice", "chat-1", repo, " ");
    assert!(shown.contains("mode: aidv"), "{shown}");

    // Retour en mode code.
    let code = mode_reply(&config, tmp.path(), "alice", "chat-1", repo, "code");
    assert!(code.contains("mode code activé"), "{code}");
    assert_eq!(
        get_mode(tmp.path(), "alice", "chat-1", repo),
        AidvMode::Code
    );

    // Argument inconnu → aide.
    assert_eq!(
        mode_reply(&config, tmp.path(), "alice", "chat-1", repo, "bogus"),
        MODE_USAGE
    );
    assert!(FEATURE_MODE_REQUIRED.contains("/mode aidv"));
    assert_eq!(
        phase_model_label(&config, AidvPhase::Ask),
        "openai-compatible/ask-model (override)"
    );
}

#[test]
fn gateway_parses_mode_command_forms() {
    assert_eq!(
        parse_command("/mode"),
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
}