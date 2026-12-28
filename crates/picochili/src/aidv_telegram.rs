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
pub const AIDV_USAGE: &str = "usage: /aidv list | show ID | tickets ID | verify ID SHA";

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
}