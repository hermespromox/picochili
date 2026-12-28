//! Passerelle Telegram en lecture seule vers les commandes `picochili aidv`.
//!
//! Ce module transforme le texte brut envoyé après `/aidv` en une
//! `AidvCommand` puis appelle l'API publique de `aidv_cli::execute_aidv`.
//! Aucune écriture dans le journal des missions n'est effectuée : seules les
//! sorties capturées sont renvoyées dans le canal Telegram.

use std::path::Path;

use crate::aidv_cli::execute_aidv;
use crate::cli::AidvCommand;

/// Aide courte renvoyée quand la sous-commande est absente, mal formée ou
/// inconnue.
pub const AIDV_USAGE: &str = "usage: /aidv list | show ID | tickets ID | verify ID SHA | answer <mission> <question_id> <réponse> | go <mission>";

/// Usage des sous-commandes d'écriture du flux AIDV (`answer`, `go`, `draft`,
/// `confirm`, `reject`, `run`) et des commandes de lecture.
pub const AIDV_FLOW_USAGE: &str = "usage: /aidv list | show ID | tickets ID | verify ID SHA | report ID | answer <mission> <question_id> <réponse> | go <mission> [demande] | draft <mission> [demande] | confirm <mission> [demande] | reject <mission> [raison] | run <mission>";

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