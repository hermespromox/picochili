//! Integration tests of persistent AIDV mode, `[aidv]` config with
//! per-phase models, model resolution/override and `/mode`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use pico_gateway::telegram::{parse_command, Command};
use picochili::aidv_mode::{
    apply_phase_model, apply_phase_model_for, clear_phase_override, get_mode, get_phase_override,
    mode_reply, parse_model_spec, phase_model_label, resolve_phase_model, resolve_phase_model_for,
    set_mode, set_phase_override, AidvMode, AidvPhase, FEATURE_MODE_REQUIRED, MODE_USAGE,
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

    // Default without file: Code.
    assert_eq!(
        get_mode(&data, "alice", "chat-1", "/repo/a"),
        AidvMode::Code
    );

    set_mode(&data, "alice", "chat-1", "/repo/a", AidvMode::Aidv).unwrap();
    assert_eq!(
        get_mode(&data, "alice", "chat-1", "/repo/a"),
        AidvMode::Aidv
    );
    // Two separate chats: the other conversation and the other repo stay Code.
    assert_eq!(
        get_mode(&data, "alice", "chat-2", "/repo/a"),
        AidvMode::Code
    );
    assert_eq!(
        get_mode(&data, "alice", "chat-1", "/repo/b"),
        AidvMode::Code
    );
    assert_eq!(get_mode(&data, "bob", "chat-1", "/repo/a"), AidvMode::Code);

    // Multiple settings: each triplet keeps its value.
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
    assert_eq!(get_mode(&data, "bob", "chat-1", "/repo/a"), AidvMode::Aidv);

    // Persistence after direct re-read of the JSON file.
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

    // Unknown mode value → Code.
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
    // Missing section → defaults.
    let base = test_config("");
    assert!(base.aidv.worktree_root.is_none());
    assert!(base.aidv.require_gates);
    assert!(base.aidv.models.ask.is_none());
    assert!(base.aidv.models.itemize.is_none());
    assert!(base.aidv.models.r#do.is_none());
    assert!(base.aidv.models.verify.is_none());

    // Complete section with models.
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

    // Partial section: missing defaults stay applied.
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

    // Proemptyr matching the configured kind → model replaced.
    let ask = apply_phase_model(&config, AidvPhase::Ask);
    assert_eq!(ask.provider.model, "ask-model");
    assert_eq!(ask.provider.kind, "openai-compatible");
    assert_eq!(ask.provider.base_url, config.provider.base_url);

    // Without provider → same provider, new model.
    let itemize = apply_phase_model(&config, AidvPhase::Itemize);
    assert_eq!(itemize.provider.model, "itemize-only");

    let verify = apply_phase_model(&config, AidvPhase::Verify);
    assert_eq!(verify.provider.model, "verify-model");

    // Unknown provider → config unchanged (documented limitation).
    let do_phase = apply_phase_model(&config, AidvPhase::Do);
    assert_eq!(do_phase.provider.model, config.provider.model);

    // Base without override → identical config.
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

    // Default display: code mode, repo, gates, 4 phases.
    let shown = mode_reply(&config, tmp.path(), "alice", "chat-1", repo, "");
    assert!(shown.contains("mode: code"), "{shown}");
    assert!(shown.contains(repo), "{shown}");
    assert!(shown.contains("require_gates: false"), "{shown}");
    assert!(
        shown.contains("model ask: openai-compatible/ask-model (override)"),
        "{shown}"
    );
    assert!(
        shown.contains("model itemize: default (openai-compatible:qwen3-8b-instruct)"),
        "{shown}"
    );
    assert!(shown.contains("model do: default"), "{shown}");
    assert!(shown.contains("model verify: default"), "{shown}");

    // Activation: the mode is persisted for the triplet and displayed.
    let activated = mode_reply(&config, tmp.path(), "alice", "chat-1", repo, "aidv");
    assert!(activated.contains("AIDV mode enabled"), "{activated}");
    assert_eq!(
        get_mode(tmp.path(), "alice", "chat-1", repo),
        AidvMode::Aidv
    );
    let shown = mode_reply(&config, tmp.path(), "alice", "chat-1", repo, " ");
    assert!(shown.contains("mode: aidv"), "{shown}");

    // Back to code mode.
    let code = mode_reply(&config, tmp.path(), "alice", "chat-1", repo, "code");
    assert!(code.contains("code mode enabled"), "{code}");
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

#[test]
fn phase_override_is_isolated_by_conversation_and_phase() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");

    // Fichier absent → None.
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        None
    );

    // Two chats of the same base triplet: distinct values.
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Ask,
        "openrouter/ask-1",
    )
    .unwrap();
    set_phase_override(
        &data,
        "alice",
        "chat-2",
        "/repo/a",
        AidvPhase::Ask,
        "openai-compatible/ask-2",
    )
    .unwrap();
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        Some("openrouter/ask-1".to_string())
    );
    assert_eq!(
        get_phase_override(&data, "alice", "chat-2", "/repo/a", AidvPhase::Ask),
        Some("openai-compatible/ask-2".to_string())
    );

    // Same chat, two phases: distinct values, other phases stay empty.
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Do,
        "do-model",
    )
    .unwrap();
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        Some("openrouter/ask-1".to_string())
    );
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Do),
        Some("do-model".to_string())
    );
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Itemize),
        None
    );
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Verify),
        None
    );

    // Other repo / other owner: isolated too.
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/b", AidvPhase::Ask),
        None
    );
    assert_eq!(
        get_phase_override(&data, "bob", "chat-1", "/repo/a", AidvPhase::Ask),
        None
    );

    // Phases : as_str/parse aller-retour.
    for phase in AidvPhase::ALL {
        assert_eq!(AidvPhase::parse(phase.as_str()), Some(phase));
    }
    assert_eq!(AidvPhase::parse("ASK"), Some(AidvPhase::Ask));
    assert_eq!(AidvPhase::parse("nope"), None);
}

#[test]
fn phase_override_persists_in_models_json_and_preserves_other_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");

    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Ask,
        "openrouter/ask-1",
    )
    .unwrap();
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Do,
        "do-model",
    )
    .unwrap();
    set_phase_override(
        &data,
        "alice",
        "chat-2",
        "/repo/a",
        AidvPhase::Verify,
        "verify-model",
    )
    .unwrap();

    // Direct re-read of the JSON file on disk.
    let raw = std::fs::read_to_string(data.join("aidv").join("models.json")).unwrap();
    let map: BTreeMap<String, String> = serde_json::from_str(&raw).unwrap();
    assert_eq!(map.len(), 3);
    assert_eq!(map["alice|chat-1|/repo/a|ask"], "openrouter/ask-1");
    assert_eq!(map["alice|chat-1|/repo/a|do"], "do-model");
    assert_eq!(map["alice|chat-2|/repo/a|verify"], "verify-model");

    // Overwriting a key does not touch the others.
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Ask,
        "other/ask-2",
    )
    .unwrap();
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        Some("other/ask-2".to_string())
    );
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Do),
        Some("do-model".to_string())
    );
    assert_eq!(
        get_phase_override(&data, "alice", "chat-2", "/repo/a", AidvPhase::Verify),
        Some("verify-model".to_string())
    );

    // Corrupted file → None (no panic).
    std::fs::write(data.join("aidv").join("models.json"), b"{not json").unwrap();
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        None
    );
}

#[test]
fn phase_override_rejects_invalid_spec_without_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let path = data.join("aidv").join("models.json");

    // Rejection of empty or malformed specs on a fresh directory: no file created.
    for bad in ["", "   ", "/model", "provider/"] {
        assert!(
            set_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask, bad).is_err(),
            "spec `{bad}` must be rejected"
        );
    }
    assert!(!path.exists());

    // Rejection on an existing file: the previous value stays intact.
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Ask,
        "openrouter/ask-1",
    )
    .unwrap();
    assert!(set_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask, "").is_err());
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        Some("openrouter/ask-1".to_string())
    );
}

#[test]
fn phase_override_clear_removes_key_and_is_ok_when_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");

    // Missing key (missing file) → Ok.
    clear_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask).unwrap();
    assert!(!data.join("aidv").join("models.json").exists());

    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Ask,
        "openrouter/ask-1",
    )
    .unwrap();
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Do,
        "do-model",
    )
    .unwrap();

    // Missing key (file present) → Ok without touching the others.
    clear_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Verify).unwrap();
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Do),
        Some("do-model".to_string())
    );

    // Effective clear → None, the other keys remain.
    clear_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask).unwrap();
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        None
    );
    assert_eq!(
        get_phase_override(&data, "alice", "chat-1", "/repo/a", AidvPhase::Do),
        Some("do-model".to_string())
    );
}

#[test]
fn resolve_phase_model_for_gives_priority_to_conversation_override() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let config = test_config(
        "\n[aidv.models]\nask = \"openrouter/config-ask\"\nitemize = \"itemize-config\"\ndo = \"do-config\"\n",
    );

    // Conversation override present: it wins over config.
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Ask,
        "openai-compatible/conv-ask",
    )
    .unwrap();
    assert_eq!(
        resolve_phase_model_for(&config, &data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        Some((
            Some("openai-compatible".to_string()),
            "conv-ask".to_string()
        ))
    );
    // Another chat has no override → config value.
    assert_eq!(
        resolve_phase_model_for(&config, &data, "alice", "chat-2", "/repo/a", AidvPhase::Ask),
        Some((Some("openrouter".to_string()), "config-ask".to_string()))
    );

    // No override on a configured phase → config value.
    assert_eq!(
        resolve_phase_model_for(
            &config,
            &data,
            "alice",
            "chat-1",
            "/repo/a",
            AidvPhase::Itemize
        ),
        Some((None, "itemize-config".to_string()))
    );

    // Neither one nor the other → None (case of a phase without config and without override).
    assert_eq!(
        resolve_phase_model_for(
            &config,
            &data,
            "alice",
            "chat-1",
            "/repo/a",
            AidvPhase::Verify
        ),
        None
    );

    // Config without [aidv.models] and without override → None.
    let base = test_config("");
    assert_eq!(
        resolve_phase_model_for(&base, &data, "alice", "chat-1", "/repo/a", AidvPhase::Do),
        None
    );
}

#[test]
fn apply_phase_model_for_uses_conversation_override_when_present() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let config = test_config(
        "\n[aidv.models]\nask = \"openai-compatible/config-ask\"\ndo = \"openai-compatible/config-do\"\n",
    );

    // Without conversation override: behavior identical to apply_phase_model.
    assert_eq!(
        apply_phase_model_for(&config, &data, "alice", "chat-1", "/repo/a", AidvPhase::Ask),
        apply_phase_model(&config, AidvPhase::Ask)
    );
    assert_eq!(
        apply_phase_model_for(&config, &data, "alice", "chat-1", "/repo/a", AidvPhase::Do)
            .provider
            .model,
        "config-do"
    );

    // Conversation override with matching provider → conversation model.
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Ask,
        "openai-compatible/conv-ask",
    )
    .unwrap();
    let ask = apply_phase_model_for(&config, &data, "alice", "chat-1", "/repo/a", AidvPhase::Ask);
    assert_eq!(ask.provider.model, "conv-ask");
    assert_eq!(ask.provider.kind, "openai-compatible");
    assert_eq!(ask.provider.base_url, config.provider.base_url);

    // Override without provider → only the model changes.
    set_phase_override(
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Do,
        "conv-do-only",
    )
    .unwrap();
    let do_phase =
        apply_phase_model_for(&config, &data, "alice", "chat-1", "/repo/a", AidvPhase::Do);
    assert_eq!(do_phase.provider.model, "conv-do-only");
    assert_eq!(do_phase.provider.kind, "openai-compatible");

    // Another chat stays on config.
    let other = apply_phase_model_for(&config, &data, "alice", "chat-2", "/repo/a", AidvPhase::Ask);
    assert_eq!(other.provider.model, "config-ask");

    // Phase without override or config → config unchanged.
    let verify = apply_phase_model_for(
        &config,
        &data,
        "alice",
        "chat-1",
        "/repo/a",
        AidvPhase::Verify,
    );
    assert_eq!(verify, config);
}
