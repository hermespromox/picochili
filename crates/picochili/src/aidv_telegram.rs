//! Passerelle Telegram en lecture seule vers les commandes `picochili aidv`.
//!
//! Ce module transforme le texte brut envoyé après `/aidv` en une
//! `AidvCommand` puis appelle l'API publique de `aidv_cli::execute_aidv`.
//! Aucune écriture dans le journal des missions n'est effectuée : seules les
//! sorties capturées sont renvoyées dans le canal Telegram.

use std::path::Path;

use crate::aidv_cli::execute_aidv;
use crate::aidv_mode::{
    clear_phase_override, get_mode, get_phase_override, parse_model_spec,
    resolve_phase_model_for, set_mode, set_phase_override, AidvMode, AidvPhase,
};
use crate::cli::AidvCommand;
use crate::config::{normalize_provider_kind, Config};

/// Aide courte renvoyée quand la sous-commande est absente, mal formée ou
/// inconnue.
pub const AIDV_USAGE: &str = "usage: /aidv list | show ID | tickets ID | verify ID SHA | answer <mission> <question_id> <réponse> | go <mission>";

/// Usage des sous-commandes d'écriture du flux AIDV (`answer`, `go`, `draft`,
/// `confirm`, `reject`, `run`), des commandes de lecture et des commandes de
/// bascule `/aidv`, `/aidv off` et `/aidv model`.
pub const AIDV_FLOW_USAGE: &str = "usage: /aidv [off] | /aidv model [<phase> <provider/model> | reset <phase>] | /aidv list | show ID | tickets ID | verify ID SHA | report ID | answer <mission> <question_id> <réponse> | go <mission> [demande] | draft <mission> [demande] | confirm <mission> [demande] | reject <mission> [raison] | run <mission>";

/// Aide de la commande `/aidv model`.
pub const AIDV_MODEL_USAGE: &str = "usage: /aidv model | /aidv model <ask|itemize|do|verify> <provider/model> | /aidv model reset <phase>";

/// Commandes de bascule `/aidv` (sans argument), `/aidv off` et `/aidv model`.
///
/// Elles sont routées **avant** [`parse_aidv_flow`] et [`aidv_text_command`]
/// pour ne pas être cannibalisées par le flux ou la lecture seule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AidvControlAction {
    /// `/aidv` : active le mode AIDV pour la conversation.
    On,
    /// `/aidv off` : retour au travail direct (mode Code).
    Off,
    /// `/aidv model` : affiche les modèles résolus des quatre phases.
    ModelShow,
    /// `/aidv model <phase> <spec>` : surcharge de modèle par conversation.
    ModelSet {
        /// Phase concernée (`ask`, `itemize`, `do`, `verify`).
        phase: AidvPhase,
        /// Spécification `provider/model` ou simple `model` (sans espace).
        spec: String,
    },
    /// `/aidv model reset <phase>` : supprime la surcharge de la conversation.
    ModelReset {
        /// Phase dont la surcharge est supprimée.
        phase: AidvPhase,
    },
    /// Commande `/aidv model` mal formée, avec le motif lisible.
    ModelInvalid {
        /// Motif d'erreur à afficher avant [`AIDV_MODEL_USAGE`].
        reason: String,
    },
}

/// Motif lisible pour une phase inconnue.
fn unknown_phase_reason(phase_word: &str) -> String {
    format!("phase inconnue : `{phase_word}` (phases : ask, itemize, do, verify)")
}

/// Analyse les arguments bruts de `/aidv` pour les commandes de bascule et de
/// modèles.
///
/// Retourne `None` si les arguments ne relèvent pas de ces commandes (le bras
/// appelant enchaîne alors sur [`parse_aidv_flow`] puis [`aidv_text_command`]).
pub fn parse_aidv_control(args: &str) -> Option<AidvControlAction> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Some(AidvControlAction::On);
    }
    let (action, rest) = take_word(trimmed)?;
    match action.to_ascii_lowercase().as_str() {
        "off" if rest.trim().is_empty() => Some(AidvControlAction::Off),
        "model" => Some(parse_model_control(rest)),
        _ => None,
    }
}

/// Analyse la partie située après `/aidv model`.
fn parse_model_control(rest: &str) -> AidvControlAction {
    let rest = rest.trim();
    if rest.is_empty() {
        return AidvControlAction::ModelShow;
    }
    let Some((first, remainder)) = take_word(rest) else {
        return AidvControlAction::ModelInvalid {
            reason: "commande `/aidv model` incomplète".to_string(),
        };
    };
    if first.eq_ignore_ascii_case("reset") {
        let Some((phase_word, extra)) = take_word(remainder) else {
            return AidvControlAction::ModelInvalid {
                reason: "phase manquante après `reset`".to_string(),
            };
        };
        if !extra.trim().is_empty() {
            return AidvControlAction::ModelInvalid {
                reason: format!("argument superflu après la phase `{phase_word}`"),
            };
        }
        return match AidvPhase::parse(phase_word) {
            Some(phase) => AidvControlAction::ModelReset { phase },
            None => AidvControlAction::ModelInvalid {
                reason: unknown_phase_reason(phase_word),
            },
        };
    }
    let Some(phase) = AidvPhase::parse(first) else {
        return AidvControlAction::ModelInvalid {
            reason: unknown_phase_reason(first),
        };
    };
    let spec = remainder.trim();
    if spec.is_empty() {
        return AidvControlAction::ModelInvalid {
            reason: format!(
                "spécification de modèle manquante pour la phase `{}`",
                phase.as_str()
            ),
        };
    }
    // Une spec tient en un seul mot : `provider/model` ou `model`, sans espace.
    if spec.split_whitespace().count() != 1 {
        return AidvControlAction::ModelInvalid {
            reason: format!(
                "spécification de modèle invalide (un seul mot sans espace attendu) : `{spec}`"
            ),
        };
    }
    if parse_model_spec(spec).is_none() {
        return AidvControlAction::ModelInvalid {
            reason: format!("spécification de modèle invalide : `{spec}`"),
        };
    }
    AidvControlAction::ModelSet {
        phase,
        spec: spec.to_string(),
    }
}

/// Ligne lisible d'une phase pour `/aidv model` : modèle résolu
/// (`provider/model` ou `model`), sinon « défaut » ; signale la provenance
/// (`override conversation`, override config, ou défaut de `[provider]`).
fn phase_model_line(
    config: &Config,
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    phase: AidvPhase,
) -> String {
    let conversation_override =
        get_phase_override(data_dir, owner, chat, repo, phase).is_some();
    let resolved = resolve_phase_model_for(config, data_dir, owner, chat, repo, phase);
    match resolved {
        Some((Some(provider), model)) => {
            let suffix = if conversation_override {
                " (override conversation)"
            } else {
                " (override config)"
            };
            format!("{provider}/{model}{suffix}")
        }
        Some((None, model)) => {
            let suffix = if conversation_override {
                " (override conversation)"
            } else {
                " (override config)"
            };
            format!("{model}{suffix}")
        }
        None => format!(
            "défaut ({}:{})",
            normalize_provider_kind(&config.provider.kind),
            config.provider.model
        ),
    }
}

/// Texte de réponse pour `/aidv`, `/aidv off` et `/aidv model ...`.
///
/// `config`, `data_dir`, `owner`, `chat` et `repo` sont exactement les clés du
/// triplet de mode (`owner|chat|repo`) utilisées par [`crate::aidv_mode::mode_reply`].
pub fn aidv_control_reply(
    config: &Config,
    data_dir: &Path,
    owner: &str,
    chat: &str,
    repo: &str,
    action: &AidvControlAction,
) -> String {
    match action {
        AidvControlAction::On => match get_mode(data_dir, owner, chat, repo) {
            AidvMode::Aidv => format!(
                "Mode AIDV déjà actif pour cette conversation (dépôt {repo}). Écris simplement ta demande — questions, contrat et plan posés dans la conversation ; réponds « oui » pour confirmer. (/aidv off pour quitter le mode.)"
            ),
            AidvMode::Code => match set_mode(data_dir, owner, chat, repo, AidvMode::Aidv) {
                Ok(()) => format!(
                    "Mode AIDV activé pour cette conversation (dépôt {repo}). Écris simplement ta demande — questions, contrat et plan posés dans la conversation ; réponds « oui » pour confirmer. (/aidv off pour quitter le mode.)"
                ),
                Err(error) => format!("erreur AIDV: {error}"),
            },
        },
        AidvControlAction::Off => match get_mode(data_dir, owner, chat, repo) {
            AidvMode::Code => "Mode AIDV déjà désactivé (travail direct).".to_string(),
            AidvMode::Aidv => match set_mode(data_dir, owner, chat, repo, AidvMode::Code) {
                Ok(()) => "Mode AIDV désactivé (retour au travail direct).".to_string(),
                Err(error) => format!("erreur AIDV: {error}"),
            },
        },
        AidvControlAction::ModelShow => {
            let mut out = format!("modèles AIDV pour cette conversation (dépôt {repo}) :");
            for phase in AidvPhase::ALL {
                out.push_str(&format!(
                    "\n{}: {}",
                    phase.as_str(),
                    phase_model_line(config, data_dir, owner, chat, repo, phase)
                ));
            }
            out
        }
        AidvControlAction::ModelSet { phase, spec } => {
            match set_phase_override(data_dir, owner, chat, repo, *phase, spec) {
                Ok(()) => format!(
                    "Modèle {} de cette conversation défini sur `{spec}` (override conversation).",
                    phase.as_str()
                ),
                Err(error) => format!("erreur AIDV: {error}"),
            }
        }
        AidvControlAction::ModelReset { phase } => {
            match get_phase_override(data_dir, owner, chat, repo, *phase) {
                None => format!(
                    "Aucun override de modèle pour la phase {} dans cette conversation.",
                    phase.as_str()
                ),
                Some(_) => match clear_phase_override(data_dir, owner, chat, repo, *phase) {
                    Ok(()) => format!(
                        "Override du modèle {} supprimé pour cette conversation (retour au modèle configuré ou par défaut).",
                        phase.as_str()
                    ),
                    Err(error) => format!("erreur AIDV: {error}"),
                },
            }
        }
        AidvControlAction::ModelInvalid { reason } => {
            format!("{reason}\n{AIDV_MODEL_USAGE}")
        }
    }
}

/// Action d'écriture du flux AIDV reconnue derrière `/aidv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AidvFlowAction {
    /// Enregistre la réponse libre à une question Ask.
    Answer {
        mission_id: String,
        question_id: String,
        answer: String,
    },
    /// Itemize la mission (contrat + tickets) puis passe en phase Do.
    Go {
        mission_id: String,
        request: String,
    },
    /// Rédige un brouillon (contrat ou plan) hors journal.
    Draft {
        mission_id: String,
        request: String,
    },
    /// Confirme le brouillon courant et écrit la gate correspondante.
    Confirm {
        mission_id: String,
        request: String,
    },
    /// Rejette le brouillon courant avec une raison éventuelle.
    Reject {
        mission_id: String,
        reason: String,
    },
    /// Exécute les tickets en phase Do (Do parallèle).
    Run {
        mission_id: String,
    },
    /// Sous-commande du flux mal formée.
    Invalid,
}

/// Extrait un premier mot et le reste trimé (gère les espaces multiples).
fn take_word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    match text.find(char::is_whitespace) {
        Some(index) => Some((&text[..index], text[index..].trim_start())),
        None => Some((text, "")),
    }
}

/// Analyse les arguments de `/aidv` pour les sous-commandes du flux.
///
/// Retourne `None` si le premier mot n'est pas une commande du flux (la
/// commande reste alors traitée en lecture seule par [`aidv_text_command`]).
/// Une commande du flux mal formée retourne `Some(AidvFlowAction::Invalid)`.
pub fn parse_aidv_flow(args: &str) -> Option<AidvFlowAction> {
    let (action, rest) = take_word(args)?;
    match action.to_ascii_lowercase().as_str() {
        "answer" => {
            let Some((mission_id, rest)) = take_word(rest) else {
                return Some(AidvFlowAction::Invalid);
            };
            let Some((question_id, answer)) = take_word(rest) else {
                return Some(AidvFlowAction::Invalid);
            };
            let answer = answer.trim();
            if mission_id.is_empty() || question_id.is_empty() || answer.is_empty() {
                Some(AidvFlowAction::Invalid)
            } else {
                Some(AidvFlowAction::Answer {
                    mission_id: mission_id.to_string(),
                    question_id: question_id.to_string(),
                    answer: answer.to_string(),
                })
            }
        }
        "go" => {
            let Some((mission_id, request)) = take_word(rest) else {
                return Some(AidvFlowAction::Invalid);
            };
            if mission_id.is_empty() {
                Some(AidvFlowAction::Invalid)
            } else {
                Some(AidvFlowAction::Go {
                    mission_id: mission_id.to_string(),
                    request: request.trim().to_string(),
                })
            }
        }
        "draft" => {
            let Some((mission_id, request)) = take_word(rest) else {
                return Some(AidvFlowAction::Invalid);
            };
            if mission_id.is_empty() {
                Some(AidvFlowAction::Invalid)
            } else {
                Some(AidvFlowAction::Draft {
                    mission_id: mission_id.to_string(),
                    request: request.trim().to_string(),
                })
            }
        }
        "confirm" => {
            let Some((mission_id, request)) = take_word(rest) else {
                return Some(AidvFlowAction::Invalid);
            };
            if mission_id.is_empty() {
                Some(AidvFlowAction::Invalid)
            } else {
                Some(AidvFlowAction::Confirm {
                    mission_id: mission_id.to_string(),
                    request: request.trim().to_string(),
                })
            }
        }
        "reject" => {
            let Some((mission_id, reason)) = take_word(rest) else {
                return Some(AidvFlowAction::Invalid);
            };
            if mission_id.is_empty() {
                Some(AidvFlowAction::Invalid)
            } else {
                Some(AidvFlowAction::Reject {
                    mission_id: mission_id.to_string(),
                    reason: reason.trim().to_string(),
                })
            }
        }
        "run" => match take_word(rest) {
            Some((mission_id, "")) if !mission_id.is_empty() => Some(AidvFlowAction::Run {
                mission_id: mission_id.to_string(),
            }),
            _ => Some(AidvFlowAction::Invalid),
        },
        _ => None,
    }
}

/// Exécute `/aidv <args>` en lecture seule sur le store `store_dir` et renvoie
/// le texte destiné au canal Telegram.
///
/// Le texte résultant est `stdout` suivi de `stderr` s'il n'est pas vide.
/// Une sous-commande absente ou invalide renvoie [`AIDV_USAGE`].
pub fn aidv_text_command(args: &str, store_dir: &Path) -> String {
    let Some(command) = parse_aidv_args(args) else {
        return AIDV_USAGE.to_string();
    };
    let outcome = execute_aidv(&command, Some(store_dir));
    let mut text = outcome.stdout;
    if !outcome.stderr.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&outcome.stderr);
    }
    if text.is_empty() {
        return AIDV_USAGE.to_string();
    }
    text
}

/// Analyse les arguments bruts de `/aidv` sans jamais paniquer.
///
/// Formes acceptées (nombre de mots strict) :
/// - `list`
/// - `show ID`
/// - `tickets ID`
/// - `verify ID SHA`
fn parse_aidv_args(args: &str) -> Option<AidvCommand> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let action = tokens.first()?.to_ascii_lowercase();
    match (action.as_str(), &tokens[1..]) {
        ("list", []) => Some(AidvCommand::List),
        ("show", [mission_id]) => Some(AidvCommand::Show {
            mission_id: (*mission_id).to_string(),
        }),
        ("tickets", [mission_id]) => Some(AidvCommand::Tickets {
            mission_id: (*mission_id).to_string(),
        }),
        ("verify", [mission_id, sha]) => Some(AidvCommand::Verify {
            mission_id: (*mission_id).to_string(),
            sha: (*sha).to_string(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_aidv_args_accepts_known_forms_only() {
        assert!(parse_aidv_args("").is_none());
        assert!(parse_aidv_args("   ").is_none());
        assert!(parse_aidv_args("bogus").is_none());
        assert!(parse_aidv_args("show").is_none());
        assert!(parse_aidv_args("show M1 extra").is_none());
        assert!(parse_aidv_args("verify M1").is_none());
        assert!(parse_aidv_args("verify M1 sha extra").is_none());
        assert!(matches!(parse_aidv_args("LIST"), Some(AidvCommand::List)));
        match parse_aidv_args("show M17") {
            Some(AidvCommand::Show { mission_id }) => assert_eq!(mission_id, "M17"),
            other => panic!("show inattendu: {other:?}"),
        }
        match parse_aidv_args("tickets M17") {
            Some(AidvCommand::Tickets { mission_id }) => assert_eq!(mission_id, "M17"),
            other => panic!("tickets inattendu: {other:?}"),
        }
        match parse_aidv_args("verify M17 abc123") {
            Some(AidvCommand::Verify { mission_id, sha }) => {
                assert_eq!(mission_id, "M17");
                assert_eq!(sha, "abc123");
            }
            other => panic!("verify inattendu: {other:?}"),
        }
    }

    #[test]
    fn parse_aidv_flow_recognizes_answer_and_go_forms() {
        assert_eq!(parse_aidv_flow(""), None);
        assert_eq!(parse_aidv_flow("list"), None);
        assert_eq!(parse_aidv_flow("show M1"), None);
        assert_eq!(parse_aidv_flow("answer"), Some(AidvFlowAction::Invalid));
        assert_eq!(
            parse_aidv_flow("answer M1 Q1"),
            Some(AidvFlowAction::Invalid)
        );
        assert_eq!(parse_aidv_flow("go"), Some(AidvFlowAction::Invalid));
        assert_eq!(
            parse_aidv_flow("answer M1 Q1 format CSV ; UTF-8"),
            Some(AidvFlowAction::Answer {
                mission_id: "M1".to_string(),
                question_id: "Q1".to_string(),
                answer: "format CSV ; UTF-8".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_flow("  answer   M1   Q2   réponse sur plusieurs mots  "),
            Some(AidvFlowAction::Answer {
                mission_id: "M1".to_string(),
                question_id: "Q2".to_string(),
                answer: "réponse sur plusieurs mots".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_flow("go M1"),
            Some(AidvFlowAction::Go {
                mission_id: "M1".to_string(),
                request: String::new(),
            })
        );
        assert_eq!(
            parse_aidv_flow("go M1 demande complète"),
            Some(AidvFlowAction::Go {
                mission_id: "M1".to_string(),
                request: "demande complète".to_string(),
            })
        );
    }

    #[test]
    fn parse_aidv_control_routes_toggle_off_and_model_forms() {
        // Bascule on / off.
        assert_eq!(parse_aidv_control(""), Some(AidvControlAction::On));
        assert_eq!(parse_aidv_control("   "), Some(AidvControlAction::On));
        assert_eq!(parse_aidv_control("off"), Some(AidvControlAction::Off));
        assert_eq!(parse_aidv_control("  OFF  "), Some(AidvControlAction::Off));
        assert_eq!(parse_aidv_control("off extra"), None);

        // /aidv model : affichage, surcharge, reset.
        assert_eq!(
            parse_aidv_control("model"),
            Some(AidvControlAction::ModelShow)
        );
        assert_eq!(
            parse_aidv_control("  model  "),
            Some(AidvControlAction::ModelShow)
        );
        assert_eq!(
            parse_aidv_control("model ask provider/model"),
            Some(AidvControlAction::ModelSet {
                phase: AidvPhase::Ask,
                spec: "provider/model".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_control("model do openai-compatible/qwen3-8b"),
            Some(AidvControlAction::ModelSet {
                phase: AidvPhase::Do,
                spec: "openai-compatible/qwen3-8b".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_control("model verify simple-model"),
            Some(AidvControlAction::ModelSet {
                phase: AidvPhase::Verify,
                spec: "simple-model".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_control("model reset do"),
            Some(AidvControlAction::ModelReset {
                phase: AidvPhase::Do
            })
        );
        assert_eq!(
            parse_aidv_control("MODEL RESET ask"),
            Some(AidvControlAction::ModelReset {
                phase: AidvPhase::Ask
            })
        );

        // Les commandes existantes ne sont pas des commandes de contrôle.
        assert_eq!(parse_aidv_control("list"), None);
        assert_eq!(parse_aidv_control("show M1"), None);
        assert_eq!(parse_aidv_control("answer M1 Q1 oui"), None);
        assert_eq!(parse_aidv_control("report M1"), None);

        // Formes invalides → motif lisible, jamais de panique.
        assert!(matches!(
            parse_aidv_control("model bogus x"),
            Some(AidvControlAction::ModelInvalid { .. })
        ));
        assert!(matches!(
            parse_aidv_control("model ask"),
            Some(AidvControlAction::ModelInvalid { .. })
        ));
        assert!(matches!(
            parse_aidv_control("model ask a b"),
            Some(AidvControlAction::ModelInvalid { .. })
        ));
        assert!(matches!(
            parse_aidv_control("model ask /model"),
            Some(AidvControlAction::ModelInvalid { .. })
        ));
        assert!(matches!(
            parse_aidv_control("model ask provider/"),
            Some(AidvControlAction::ModelInvalid { .. })
        ));
        assert!(matches!(
            parse_aidv_control("model reset"),
            Some(AidvControlAction::ModelInvalid { .. })
        ));
        assert!(matches!(
            parse_aidv_control("model reset bogus"),
            Some(AidvControlAction::ModelInvalid { .. })
        ));
        assert!(matches!(
            parse_aidv_control("model reset do extra"),
            Some(AidvControlAction::ModelInvalid { .. })
        ));
    }

    #[test]
    fn parse_aidv_flow_recognizes_gate_and_run_forms() {
        assert_eq!(parse_aidv_flow("draft"), Some(AidvFlowAction::Invalid));
        assert_eq!(parse_aidv_flow("confirm"), Some(AidvFlowAction::Invalid));
        assert_eq!(parse_aidv_flow("reject"), Some(AidvFlowAction::Invalid));
        assert_eq!(parse_aidv_flow("run"), Some(AidvFlowAction::Invalid));
        assert_eq!(parse_aidv_flow("run M1 extra"), Some(AidvFlowAction::Invalid));

        assert_eq!(
            parse_aidv_flow("draft M1"),
            Some(AidvFlowAction::Draft {
                mission_id: "M1".to_string(),
                request: String::new(),
            })
        );
        assert_eq!(
            parse_aidv_flow("draft M1 avec contexte"),
            Some(AidvFlowAction::Draft {
                mission_id: "M1".to_string(),
                request: "avec contexte".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_flow("confirm M1"),
            Some(AidvFlowAction::Confirm {
                mission_id: "M1".to_string(),
                request: String::new(),
            })
        );
        assert_eq!(
            parse_aidv_flow("confirm M1 plus de détails"),
            Some(AidvFlowAction::Confirm {
                mission_id: "M1".to_string(),
                request: "plus de détails".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_flow("reject M1"),
            Some(AidvFlowAction::Reject {
                mission_id: "M1".to_string(),
                reason: String::new(),
            })
        );
        assert_eq!(
            parse_aidv_flow("reject M1 objectif trop vague"),
            Some(AidvFlowAction::Reject {
                mission_id: "M1".to_string(),
                reason: "objectif trop vague".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_flow("run M1"),
            Some(AidvFlowAction::Run {
                mission_id: "M1".to_string(),
            })
        );
        assert_eq!(parse_aidv_flow("report M1"), None);
    }
}