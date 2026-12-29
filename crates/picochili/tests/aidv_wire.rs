//! Tests of the Telegram `/aidv` wiring: `/aidv` / `/aidv off` toggle,
//! `/aidv model` (display, per-conversation override, reset) and routing of
//! control commands before the flow (`parse_aidv_flow`) and read-only path.

#![forbid(unsafe_code)]

use std::path::Path;

use pico_gateway::telegram::{parse_command, Command};
use picochili::aidv_mode::{get_mode, get_phase_override, set_phase_override, AidvMode, AidvPhase};
use picochili::aidv_telegram::{
    aidv_control_reply, aidv_text_command, parse_aidv_control, parse_aidv_flow, AidvControlAction,
    AIDV_MODEL_USAGE, AIDV_USAGE,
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

const REPO: &str = "/tmp/picochili-work";
const OWNER: &str = "42";
const CHAT: &str = "77";

fn test_config(extra: &str) -> Config {
    Config::parse_str(&format!("{BASE_TOML}{extra}")).expect("config de test valide")
}

#[test]
fn gateway_passes_raw_aidv_args_for_toggle_off_and_model() {
    // The gateway parser delivers the raw arguments in `Command::Aidv`.
    assert_eq!(
        parse_command("/aidv"),
        Some(Command::Aidv {
            args: String::new()
        })
    );
    assert_eq!(
        parse_command("/aidv off"),
        Some(Command::Aidv {
            args: "off".to_string()
        })
    );
    assert_eq!(
        parse_command("/aidv model"),
        Some(Command::Aidv {
            args: "model".to_string()
        })
    );
    assert_eq!(
        parse_command("/aidv model ask provider/model"),
        Some(Command::Aidv {
            args: "model ask provider/model".to_string()
        })
    );
    assert_eq!(
        parse_command("/aidv model reset do"),
        Some(Command::Aidv {
            args: "model reset do".to_string()
        })
    );

    // The control commands are well recognized...
    assert_eq!(parse_aidv_control(""), Some(AidvControlAction::On));
    assert_eq!(parse_aidv_control("off"), Some(AidvControlAction::Off));
    assert_eq!(
        parse_aidv_control("model"),
        Some(AidvControlAction::ModelShow)
    );

    // ...and cannibalize neither the flow nor the read-only path.
    for args in ["list", "show M1", "answer M1 Q1 oui", "go M1", "run M1"] {
        assert_eq!(parse_aidv_control(args), None, "{args}");
    }
    assert_eq!(parse_aidv_flow("off"), None);
    assert_eq!(parse_aidv_flow("model"), None);
    // Without a control route, `off` / `model` would fall back to the short usage.
    assert_eq!(
        aidv_text_command("off", Path::new("/nonexistent")),
        AIDV_USAGE
    );
    assert_eq!(
        aidv_text_command("model", Path::new("/nonexistent")),
        AIDV_USAGE
    );
}

#[test]
fn toggle_off_and_model_reply_persist_per_conversation() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config("");
    let data_dir = tmp.path().join("data");

    // `/aidv` enables the mode for the triplet (owner, chat, repo).
    let reply = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::On,
    );
    assert!(reply.contains("AIDV mode enabled"), "{reply}");
    assert!(reply.contains(&format!("repository {REPO}")), "{reply}");
    assert!(reply.contains("Simply write your request"), "{reply}");
    assert!(reply.contains("/aidv off"), "{reply}");
    assert_eq!(get_mode(&data_dir, OWNER, CHAT, REPO), AidvMode::Aidv);

    // `/aidv` replayed: same "already active" style, no error.
    let again = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::On,
    );
    assert!(again.contains("already active"), "{again}");
    assert_eq!(get_mode(&data_dir, OWNER, CHAT, REPO), AidvMode::Aidv);
    // Another conversation stays in Code mode.
    assert_eq!(
        get_mode(&data_dir, OWNER, "other-chat", REPO),
        AidvMode::Code
    );

    // `/aidv model` without argument: the 4 phases, default per phase.
    let shown = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelShow,
    );
    for phase in ["ask", "itemize", "do", "verify"] {
        assert!(shown.contains(&format!("\n{phase}: default")), "{shown}");
    }
    assert!(!shown.contains("conversation override"), "{shown}");

    // `/aidv model ask provider/model`: conversation override.
    let set = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelSet {
            phase: AidvPhase::Ask,
            spec: "provider/model".to_string(),
        },
    );
    assert!(set.contains("provider/model"), "{set}");
    assert!(set.contains("ask"), "{set}");
    assert_eq!(
        get_phase_override(&data_dir, OWNER, CHAT, REPO, AidvPhase::Ask),
        Some("provider/model".to_string())
    );

    // The resolved model is signaled as a conversation override; the other
    // phases stay at default.
    let shown = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelShow,
    );
    assert!(
        shown.contains("ask: provider/model (conversation override)"),
        "{shown}"
    );
    assert!(shown.contains("do: default"), "{shown}");
    // Isolation: the other conversation keeps the default.
    let other = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        "other-chat",
        REPO,
        &AidvControlAction::ModelShow,
    );
    assert!(other.contains("ask: default"), "{other}");
    assert!(!other.contains("conversation override"), "{other}");

    // Reset of a phase without override → explicit message.
    let none = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelReset {
            phase: AidvPhase::Do,
        },
    );
    assert!(none.contains("No model override"), "{none}");
    assert_eq!(
        get_phase_override(&data_dir, OWNER, CHAT, REPO, AidvPhase::Do),
        None
    );

    // Reset of the existing override → confirmation and disappearance.
    let removed = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelReset {
            phase: AidvPhase::Ask,
        },
    );
    assert!(
        removed.contains("Override for model ask removed"),
        "{removed}"
    );
    assert_eq!(
        get_phase_override(&data_dir, OWNER, CHAT, REPO, AidvPhase::Ask),
        None
    );

    // Unknown phase / invalid spec → readable reason + command help.
    for bad in [
        "model bogus x",
        "model ask",
        "model ask a b",
        "model ask /model",
        "model reset",
        "model reset bogus",
    ] {
        let action = parse_aidv_control(bad).expect("control action");
        let text = aidv_control_reply(&config, &data_dir, OWNER, CHAT, REPO, &action);
        assert!(
            text.contains(AIDV_MODEL_USAGE),
            "{bad} → texte sans aide: {text}"
        );
        assert!(text.lines().count() >= 2, "{bad} → {text}");
    }

    // `/aidv off`: back to direct work, then already disabled.
    let off = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::Off,
    );
    assert!(
        off.contains("AIDV mode disabled (back to direct work)"),
        "{off}"
    );
    assert_eq!(get_mode(&data_dir, OWNER, CHAT, REPO), AidvMode::Code);
    let off_again = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::Off,
    );
    assert!(off_again.contains("already disabled"), "{off_again}");
}

#[test]
fn model_show_reports_config_override_and_conversation_override() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config("\n[aidv.models]\nitemize = \"openai-compatible/cfg-itemize\"\n");
    let data_dir = tmp.path().join("data");

    let shown = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelShow,
    );
    assert!(
        shown.contains("itemize: openai-compatible/cfg-itemize (config override)"),
        "{shown}"
    );
    assert!(shown.contains("ask: default"), "{shown}");

    // The conversation override has priority over `[aidv.models]`.
    set_phase_override(
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        AidvPhase::Itemize,
        "openrouter/conv-itemize",
    )
    .unwrap();
    let shown = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelShow,
    );
    assert!(
        shown.contains("itemize: openrouter/conv-itemize (conversation override)"),
        "{shown}"
    );

    // An override without provider is displayed as is.
    let set = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelSet {
            phase: AidvPhase::Verify,
            spec: "simple-model".to_string(),
        },
    );
    assert!(set.contains("simple-model"), "{set}");
    let shown = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelShow,
    );
    assert!(
        shown.contains("verify: simple-model (conversation override)"),
        "{shown}"
    );
}
