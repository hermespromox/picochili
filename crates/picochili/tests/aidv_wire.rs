//! Tests du câblage Telegram `/aidv` : bascule `/aidv` / `/aidv off`,
//! `/aidv model` (affichage, surcharge par conversation, reset) et routage des
//! commandes de contrôle avant le flux (`parse_aidv_flow`) et la lecture seule.

#![forbid(unsafe_code)]

use std::path::Path;

use pico_gateway::telegram::{parse_command, Command};
use picochili::aidv_mode::{
    get_mode, get_phase_override, set_phase_override, AidvMode, AidvPhase,
};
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
    // Le parseur gateway livre les arguments bruts dans `Command::Aidv`.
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

    // Les commandes de contrôle sont bien reconnues...
    assert_eq!(parse_aidv_control(""), Some(AidvControlAction::On));
    assert_eq!(parse_aidv_control("off"), Some(AidvControlAction::Off));
    assert_eq!(
        parse_aidv_control("model"),
        Some(AidvControlAction::ModelShow)
    );

    // ...et ne cannibalisent ni le flux ni la lecture seule.
    for args in ["list", "show M1", "answer M1 Q1 oui", "go M1", "run M1"] {
        assert_eq!(parse_aidv_control(args), None, "{args}");
    }
    assert_eq!(parse_aidv_flow("off"), None);
    assert_eq!(parse_aidv_flow("model"), None);
    // Sans route de contrôle, `off` / `model` retomberaient sur l'usage court.
    assert_eq!(aidv_text_command("off", Path::new("/nonexistent")), AIDV_USAGE);
    assert_eq!(aidv_text_command("model", Path::new("/nonexistent")), AIDV_USAGE);
}

#[test]
fn toggle_off_and_model_reply_persist_per_conversation() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config("");
    let data_dir = tmp.path().join("data");

    // `/aidv` active le mode pour le triplet (owner, chat, dépôt).
    let reply = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::On,
    );
    assert!(reply.contains("Mode AIDV activé"), "{reply}");
    assert!(reply.contains(&format!("dépôt {REPO}")), "{reply}");
    assert!(reply.contains("Écris simplement ta demande"), "{reply}");
    assert!(reply.contains("/aidv off"), "{reply}");
    assert_eq!(get_mode(&data_dir, OWNER, CHAT, REPO), AidvMode::Aidv);

    // `/aidv` rejoué : même style « déjà actif », aucune erreur.
    let again = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::On,
    );
    assert!(again.contains("déjà actif"), "{again}");
    assert_eq!(get_mode(&data_dir, OWNER, CHAT, REPO), AidvMode::Aidv);
    // Une autre conversation reste en mode Code.
    assert_eq!(get_mode(&data_dir, OWNER, "other-chat", REPO), AidvMode::Code);

    // `/aidv model` sans argument : les 4 phases, défaut par phase.
    let shown = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelShow,
    );
    for phase in ["ask", "itemize", "do", "verify"] {
        assert!(shown.contains(&format!("\n{phase}: défaut")), "{shown}");
    }
    assert!(!shown.contains("override conversation"), "{shown}");

    // `/aidv model ask provider/model` : surcharge de la conversation.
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

    // Le modèle résolu est signalé comme override conversation ; les autres
    // phases restent en défaut.
    let shown = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::ModelShow,
    );
    assert!(
        shown.contains("ask: provider/model (override conversation)"),
        "{shown}"
    );
    assert!(shown.contains("do: défaut"), "{shown}");
    // Isolation : l'autre conversation garde le défaut.
    let other = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        "other-chat",
        REPO,
        &AidvControlAction::ModelShow,
    );
    assert!(other.contains("ask: défaut"), "{other}");
    assert!(!other.contains("override conversation"), "{other}");

    // Reset d'une phase sans surcharge → message explicite.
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
    assert!(none.contains("Aucun override"), "{none}");
    assert_eq!(
        get_phase_override(&data_dir, OWNER, CHAT, REPO, AidvPhase::Do),
        None
    );

    // Reset de la surcharge existante → confirmation et disparition.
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
        removed.contains("Override du modèle ask supprimé"),
        "{removed}"
    );
    assert_eq!(
        get_phase_override(&data_dir, OWNER, CHAT, REPO, AidvPhase::Ask),
        None
    );

    // Phase inconnue / spec invalide → motif lisible + aide de la commande.
    for bad in [
        "model bogus x",
        "model ask",
        "model ask a b",
        "model ask /model",
        "model reset",
        "model reset bogus",
    ] {
        let action = parse_aidv_control(bad).expect("action de contrôle");
        let text = aidv_control_reply(&config, &data_dir, OWNER, CHAT, REPO, &action);
        assert!(
            text.contains(AIDV_MODEL_USAGE),
            "{bad} → texte sans aide: {text}"
        );
        assert!(text.lines().count() >= 2, "{bad} → {text}");
    }

    // `/aidv off` : retour au travail direct, puis déjà désactivé.
    let off = aidv_control_reply(
        &config,
        &data_dir,
        OWNER,
        CHAT,
        REPO,
        &AidvControlAction::Off,
    );
    assert!(
        off.contains("Mode AIDV désactivé (retour au travail direct)"),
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
    assert!(off_again.contains("déjà désactivé"), "{off_again}");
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
        shown.contains("itemize: openai-compatible/cfg-itemize (override config)"),
        "{shown}"
    );
    assert!(shown.contains("ask: défaut"), "{shown}");

    // La surcharge conversation a la priorité sur `[aidv.models]`.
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
        shown.contains("itemize: openrouter/conv-itemize (override conversation)"),
        "{shown}"
    );

    // Une surcharge sans provider reste affichée telle quelle.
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
        shown.contains("verify: simple-model (override conversation)"),
        "{shown}"
    );
}