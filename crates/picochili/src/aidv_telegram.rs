//! Read-only Telegram gateway to the `picochili aidv` commands.
//!
//! This module transforms the raw text sent after `/aidv` into an
//! `AidvCommand` then calls the public API of `aidv_cli::execute_aidv`.
//! No write is made to the mission journal: only the
//! captured outputs are returned in the Telegram channel.

use std::path::Path;

use crate::aidv_cli::execute_aidv;
use crate::aidv_mode::{
    clear_phase_override, get_mode, get_phase_override, parse_model_spec,
    resolve_phase_model_for, set_mode, set_phase_override, AidvMode, AidvPhase,
};
use crate::cli::AidvCommand;
use crate::config::{normalize_provider_kind, Config};

/// Short help returned when the subcommand is absent, malformed or
/// unknown.
pub const AIDV_USAGE: &str = "usage: /aidv list | show ID | tickets ID | verify ID SHA | answer <mission> <question_id> <answer> | go <mission>";

/// Usage of the AIDV flow write subcommands (`answer`, `go`, `draft`,
/// `confirm`, `reject`, `run`), read commands and toggle commands
/// `/aidv`, `/aidv off` and `/aidv model`.
pub const AIDV_FLOW_USAGE: &str = "usage: /aidv [off] | /aidv model [<phase> <provider/model> | reset <phase>] | /aidv list | show ID | tickets ID | verify ID SHA | report ID | answer <mission> <question_id> <answer> | go <mission> [request] | draft <mission> [request] | confirm <mission> [request] | reject <mission> [reason] | run <mission>";

/// Help of the `/aidv model` command.
pub const AIDV_MODEL_USAGE: &str = "usage: /aidv model | /aidv model <ask|itemize|do|verify> <provider/model> | /aidv model reset <phase>";

/// Toggle commands `/aidv` (no argument), `/aidv off` and `/aidv model`.
///
/// They are routed **before** [`parse_aidv_flow`] and [`aidv_text_command`]
/// so they are not cannibalized by the flow or the read-only path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AidvControlAction {
    /// `/aidv`: enables AIDV mode for the conversation.
    On,
    /// `/aidv off`: back to direct work (Code mode).
    Off,
    /// `/aidv model`: displays the resolved models of the four phases.
    ModelShow,
    /// `/aidv model <phase> <spec>`: per-conversation model override.
    ModelSet {
        /// Concerned phase (`ask`, `itemize`, `do`, `verify`).
        phase: AidvPhase,
        /// Specification `provider/model` or plain `model` (no space).
        spec: String,
    },
    /// `/aidv model reset <phase>`: removes the conversation override.
    ModelReset {
        /// Phase whose override is removed.
        phase: AidvPhase,
    },
    /// Malformed `/aidv model` command, with the readable reason.
    ModelInvalid {
        /// Error reason to display before [`AIDV_MODEL_USAGE`].
        reason: String,
    },
}

/// Readable reason for an unknown phase.
fn unknown_phase_reason(phase_word: &str) -> String {
    format!("unknown phase: `{phase_word}` (phases: ask, itemize, do, verify)")
}

/// Parses the raw arguments of `/aidv` for toggle and model commands.
///
/// Returns `None` if the arguments do not relate to these commands (the caller
/// branch then continues on [`parse_aidv_flow`] then [`aidv_text_command`]).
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

/// Parses the part located after `/aidv model`.
fn parse_model_control(rest: &str) -> AidvControlAction {
    let rest = rest.trim();
    if rest.is_empty() {
        return AidvControlAction::ModelShow;
    }
    let Some((first, remainder)) = take_word(rest) else {
        return AidvControlAction::ModelInvalid {
            reason: "incomplete `/aidv model` command".to_string(),
        };
    };
    if first.eq_ignore_ascii_case("reset") {
        let Some((phase_word, extra)) = take_word(remainder) else {
            return AidvControlAction::ModelInvalid {
                reason: "missing phase after `reset`".to_string(),
            };
        };
        if !extra.trim().is_empty() {
            return AidvControlAction::ModelInvalid {
                reason: format!("extra argument after phase `{phase_word}`"),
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
                "missing model specification for phase `{}`",
                phase.as_str()
            ),
        };
    }
    // A spec fits in a single word: `provider/model` or `model`, without space.
    if spec.split_whitespace().count() != 1 {
        return AidvControlAction::ModelInvalid {
            reason: format!(
                "invalid model specification (single word without space expected): `{spec}`"
            ),
        };
    }
    if parse_model_spec(spec).is_none() {
        return AidvControlAction::ModelInvalid {
            reason: format!("invalid model specification: `{spec}`"),
        };
    }
    AidvControlAction::ModelSet {
        phase,
        spec: spec.to_string(),
    }
}

/// Readable line of a phase for `/aidv model`: resolved model
/// (`provider/model` or `model`), otherwise "default"; indicates the origin
/// (conversation override, config override, or `[provider]` default).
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
                " (conversation override)"
            } else {
                " (config override)"
            };
            format!("{provider}/{model}{suffix}")
        }
        Some((None, model)) => {
            let suffix = if conversation_override {
                " (conversation override)"
            } else {
                " (config override)"
            };
            format!("{model}{suffix}")
        }
        None => format!(
            "default ({}:{})",
            normalize_provider_kind(&config.provider.kind),
            config.provider.model
        ),
    }
}

/// Reply text for `/aidv`, `/aidv off` and `/aidv model ...`.
///
/// `config`, `data_dir`, `owner`, `chat` and `repo` are exactly the mode
/// triplet keys (`owner|chat|repo`) used by [`crate::aidv_mode::mode_reply`].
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
                "AIDV mode already active for this conversation (repository {repo}). Simply write your request — questions, contract and plan posed in the conversation; reply \"yes\" to confirm. (/aidv off to leave the mode.)"
            ),
            AidvMode::Code => match set_mode(data_dir, owner, chat, repo, AidvMode::Aidv) {
                Ok(()) => format!(
                    "AIDV mode enabled for this conversation (repository {repo}). Simply write your request — questions, contract and plan posed in the conversation; reply \"yes\" to confirm. (/aidv off to leave the mode.)"
                ),
                Err(error) => format!("AIDV error: {error}"),
            },
        },
        AidvControlAction::Off => match get_mode(data_dir, owner, chat, repo) {
            AidvMode::Code => "AIDV mode already disabled (direct work).".to_string(),
            AidvMode::Aidv => match set_mode(data_dir, owner, chat, repo, AidvMode::Code) {
                Ok(()) => "AIDV mode disabled (back to direct work).".to_string(),
                Err(error) => format!("AIDV error: {error}"),
            },
        },
        AidvControlAction::ModelShow => {
            let mut out = format!("AIDV models for this conversation (repository {repo}):");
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
                    "Model {} for this conversation set to `{spec}` (conversation override).",
                    phase.as_str()
                ),
                Err(error) => format!("AIDV error: {error}"),
            }
        }
        AidvControlAction::ModelReset { phase } => {
            match get_phase_override(data_dir, owner, chat, repo, *phase) {
                None => format!(
                    "No model override for phase {} in this conversation.",
                    phase.as_str()
                ),
                Some(_) => match clear_phase_override(data_dir, owner, chat, repo, *phase) {
                    Ok(()) => format!(
                        "Override for model {} removed for this conversation (back to configured or default model).",
                        phase.as_str()
                    ),
                    Err(error) => format!("AIDV error: {error}"),
                },
            }
        }
        AidvControlAction::ModelInvalid { reason } => {
            format!("{reason}\n{AIDV_MODEL_USAGE}")
        }
    }
}

/// AIDV flow write action recognized after `/aidv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AidvFlowAction {
    /// Records the free answer to an Ask question.
    Answer {
        mission_id: String,
        question_id: String,
        answer: String,
    },
    /// Itemizes the mission (contract + tickets) then moves to phase Do.
    Go {
        mission_id: String,
        request: String,
    },
    /// Writes a draft (contract or plan) outside the journal.
    Draft {
        mission_id: String,
        request: String,
    },
    /// Confirms the current draft and writes the corresponding gate.
    Confirm {
        mission_id: String,
        request: String,
    },
    /// Rejects the current draft with an eventual reason.
    Reject {
        mission_id: String,
        reason: String,
    },
    /// Executes the tickets in phase Do (parallel Do).
    Run {
        mission_id: String,
    },
    /// Malformed flow subcommand.
    Invalid,
}

/// Extracts a first word and the trimmed rest (handles multiple spaces).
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

/// Parses the arguments of `/aidv` for the flow subcommands.
///
/// Returns `None` if the first word is not a flow command (the command is
/// then still handled read-only by [`aidv_text_command`]).
/// A malformed flow command returns `Some(AidvFlowAction::Invalid)`.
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

/// Executes `/aidv <args>` read-only on the `store_dir` store and returns
/// the text destined for the Telegram channel.
///
/// The resulting text is `stdout` followed by `stderr` if not empty.
/// An absent or invalid subcommand returns [`AIDV_USAGE`].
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

/// Parses the raw arguments of `/aidv` without ever panicking.
///
/// Accepted forms (strict word count):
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
            other => panic!("unexpected show: {other:?}"),
        }
        match parse_aidv_args("tickets M17") {
            Some(AidvCommand::Tickets { mission_id }) => assert_eq!(mission_id, "M17"),
            other => panic!("unexpected tickets: {other:?}"),
        }
        match parse_aidv_args("verify M17 abc123") {
            Some(AidvCommand::Verify { mission_id, sha }) => {
                assert_eq!(mission_id, "M17");
                assert_eq!(sha, "abc123");
            }
            other => panic!("unexpected verify: {other:?}"),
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
            parse_aidv_flow("answer M1 Q1 CSV format; UTF-8"),
            Some(AidvFlowAction::Answer {
                mission_id: "M1".to_string(),
                question_id: "Q1".to_string(),
                answer: "CSV format; UTF-8".to_string(),
            })
        );
        assert_eq!(
            parse_aidv_flow("  answer   M1   Q2   multi word answer  "),
            Some(AidvFlowAction::Answer {
                mission_id: "M1".to_string(),
                question_id: "Q2".to_string(),
                answer: "multi word answer".to_string(),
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
            parse_aidv_flow("go M1 full request"),
            Some(AidvFlowAction::Go {
                mission_id: "M1".to_string(),
                request: "full request".to_string(),
            })
        );
    }

    #[test]
    fn parse_aidv_control_routes_toggle_off_and_model_forms() {
        // On / off toggle.
        assert_eq!(parse_aidv_control(""), Some(AidvControlAction::On));
        assert_eq!(parse_aidv_control("   "), Some(AidvControlAction::On));
        assert_eq!(parse_aidv_control("off"), Some(AidvControlAction::Off));
        assert_eq!(parse_aidv_control("  OFF  "), Some(AidvControlAction::Off));
        assert_eq!(parse_aidv_control("off extra"), None);

        // /aidv model: display, override, reset.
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

        // Existing commands are not control commands.
        assert_eq!(parse_aidv_control("list"), None);
        assert_eq!(parse_aidv_control("show M1"), None);
        assert_eq!(parse_aidv_control("answer M1 Q1 yes"), None);
        assert_eq!(parse_aidv_control("report M1"), None);

        // Invalid forms → readable reason, never a panic.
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
            parse_aidv_flow("draft M1 with context"),
            Some(AidvFlowAction::Draft {
                mission_id: "M1".to_string(),
                request: "with context".to_string(),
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
            parse_aidv_flow("confirm M1 more details"),
            Some(AidvFlowAction::Confirm {
                mission_id: "M1".to_string(),
                request: "more details".to_string(),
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
            parse_aidv_flow("reject M1 too vague goal"),
            Some(AidvFlowAction::Reject {
                mission_id: "M1".to_string(),
                reason: "too vague goal".to_string(),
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