//! **Natural** AIDV conversation: after `/AIDV`, each text message from the
//! user advances the current mission without technical commands.
//!
//! State machine (derived from the journal + the `.draft.json` drafts):
//! - no active mission → the text opens a mission (Ask, model `ask`) and
//!   the questions are asked **one by one**;
//! - each message answers the pending question (`record_answer`); when
//!   all are answered, the contract is written (`draft_start`) and presented;
//! - on a draft (contract or plan): intent `Confirm` → `confirm_start`
//!   (G1 then G2), `Reject`/`Other` → `reject_start` (reason = text) then
//!   new draft;
//! - after G2 (state `Do`): `run_start` (LlmCoder + parallel Do) then
//!   verification advisory (model `verify`, consultative) and report; the mission
//!   is finished (`Verified`) → active mission pointer cleared.

use std::fs;
use std::path::{Path, PathBuf};

use pico_aidv::model::{AskAnswer, AskQuestion, MissionRecord, MissionState, TicketState};
use pico_aidv_run::advisor::{parse_verify_advisory, verify_prompt};
use pico_aidv_run::auto::ModelClient;
use pico_aidv_run::draft::{ask_questions_prompt, parse_questions, DraftContext};
use pico_aidv_run::MissionService;
use pico_store::missions::validate_mission_id;
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};

use crate::aidv_flow::{confirm_start, draft_start, reject_start, run_start};
use crate::aidv_mode::AidvPhase;

/// Per-phase model: production = turn runner per phase; tests = canned
/// responses. Allows using a different model for A, I, D, V.
///
/// `Send + Sync` is required to implement `pico_aidv_run::auto::ModelClient`
/// (itself `Send + Sync`) via the private adapter [`Bound`], notably when
/// the parallel Do shares the Coder between threads.
pub trait PhaseModel: Send + Sync {
    fn complete(&self, phase: AidvPhase, prompt: &str) -> Result<String, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatIntent {
    Confirm,
    Reject,
    Other,
}

/// Private adapter `PhaseModel` → `ModelClient`: freezes the current phase and
/// delegates the completion to the per-phase model.
struct Bound<'a> {
    models: &'a dyn PhaseModel,
    phase: AidvPhase,
}

impl ModelClient for Bound<'_> {
    fn complete(&self, prompt: &str) -> Result<String, String> {
        self.models.complete(self.phase, prompt)
    }
}

/// Removes common French accents (ASCII fallback) to compare the
/// keywords independently of the typed diacritics.
fn fold_accents(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            'à' | 'â' | 'ä' | 'á' | 'ã' | 'å' => out.push('a'),
            'ç' => out.push('c'),
            'è' | 'é' | 'ê' | 'ë' => out.push('e'),
            'î' | 'ï' | 'ì' | 'í' => out.push('i'),
            'ñ' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'ö' | 'õ' => out.push('o'),
            'ù' | 'ú' | 'û' | 'ü' => out.push('u'),
            'ý' | 'ÿ' => out.push('y'),
            'œ' => out.push_str("oe"),
            other => out.push(other),
        }
    }
    out
}

/// Normalizes free text: trim, lowercase, typographic apostrophes
/// mapped to `'`, accents folded, then leading and trailing punctuation
/// removed (with adjacent spaces).
fn normalize_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    for ch in text.trim().to_lowercase().chars() {
        match ch {
            '’' | '‘' | '‛' | '`' | '´' => normalized.push('\''),
            other => normalized.push(other),
        }
    }
    let normalized = fold_accents(&normalized);
    let mut trimmed: &str = normalized.trim();
    while let Some(ch) = trimmed.chars().next() {
        if ch.is_alphanumeric() {
            break;
        }
        trimmed = trimmed[ch.len_utf8()..].trim_start();
    }
    while let Some(ch) = trimmed.chars().last() {
        if ch.is_alphanumeric() {
            break;
        }
        trimmed = trimmed[..trimmed.len() - ch.len_utf8()].trim_end();
    }
    trimmed.to_string()
}

/// A keyword matches if the normalized text is exactly this keyword, or
/// starts with it without any additional word after (only residual
/// punctuation). A long sentence like "oui mais..." or
/// "no, rather..." stays `Other` (revision).
fn matches_keyword(text: &str, keyword: &str) -> bool {
    if text == keyword {
        return true;
    }
    match text.strip_prefix(keyword) {
        Some(rest) => !rest.chars().any(|ch| ch.is_alphanumeric()),
        None => false,
    }
}

/// Intent on free text: `oui`, `ok`, `d'accord`, `confirme`, `vas-y`,
/// `go`, `yes`, `parfait` (normalized text, punctuation/accents ignored at
/// message start) → `Confirm`; `non`, `no`, `rejette`, `annule`, `stop`,
/// `attends` → `Reject`; otherwise `Other` (considered a revision).
/// Keywords are accepted in both French and English (e.g. `confirm`, `yes`).
pub fn detect_intent(text: &str) -> ChatIntent {
    const CONFIRM_WORDS: &[&str] = &[
        "oui",
        "ok",
        "okay",
        "d'accord",
        "confirme",
        "confirmer",
        "vas-y",
        "go",
        "yes",
        "parfait",
        "c'est bon",
        "on y va",
        "confirm",
        "confirmed",
        "sure",
        "proceed",
        "continue",
        "approve",
        "approved",
        "perfect",
    ];
    const REJECT_WORDS: &[&str] = &[
        "non", "no", "rejette", "rejeter", "annule", "stop", "attends", "pas",
        "reject", "rejected", "cancel", "wait", "abort", "nope", "revise",
    ];

    let normalized = normalize_text(text);
    if normalized.is_empty() {
        return ChatIntent::Other;
    }
    if CONFIRM_WORDS
        .iter()
        .any(|keyword| matches_keyword(&normalized, keyword))
    {
        return ChatIntent::Confirm;
    }
    if REJECT_WORDS
        .iter()
        .any(|keyword| matches_keyword(&normalized, keyword))
    {
        return ChatIntent::Reject;
    }
    ChatIntent::Other
}

/// Options of an AIDV conversation (provided by the caller: daemon/CLI).
#[derive(Debug, Clone)]
pub struct ChatOptions {
    /// Mission store root (e.g. `<data_dir>/aidv`).
    pub store_root: PathBuf,
    /// Working git repository.
    pub repo_root: PathBuf,
    /// Ticket worktrees root.
    pub worktree_root: PathBuf,
    /// Repository label (display).
    pub repo_label: String,
    pub owner: String,
    /// Conversation key (Telegram chat id or session).
    pub chat: String,
    /// Prefix of generated mission ids (e.g. `M`).
    pub mission_prefix: String,
    pub max_attempts: u32,
    /// `false` → chains the gates without asking for confirmation.
    pub require_gates: bool,
    /// Timestamp (epoch seconds) provided by the caller (no clock in tests).
    pub now_epoch_secs: u64,
}

/// Path of the current mission pointer (`<store_root>/current.json`).
fn current_path(store_root: &Path) -> PathBuf {
    store_root.join("current.json")
}

/// Conversation key in `current.json`.
fn current_key(owner: &str, chat: &str) -> String {
    format!("{owner}|{chat}")
}

/// Reads the `current.json` table; absent, unreadable or non-object → empty
/// table (no panic, fail-safe).
fn read_current_map(store_root: &Path) -> serde_json::Map<String, serde_json::Value> {
    match fs::read_to_string(current_path(store_root)) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        },
        Err(_) => serde_json::Map::new(),
    }
}

/// Atomic write of the `current.json` table (creates the parent directory).
fn write_current_map(
    store_root: &Path,
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let path = current_path(store_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let bytes = serde_json::to_vec_pretty(map)
        .map_err(|error| format!("cannot encode current.json: {error}"))?;
    pico_store::fsutil::atomic_write(&path, &bytes).map_err(|error| {
        format!(
            "cannot atomically write {}: {error}",
            path.display()
        )
    })
}

/// Active mission for `(owner, chat)`: `None` if none / mission finished.
/// Stored in `<store_root>/current.json` (key `owner|chat` → mission_id).
pub fn current_mission(store_root: &Path, owner: &str, chat: &str) -> Option<String> {
    let map = read_current_map(store_root);
    let value = map.get(&current_key(owner, chat))?;
    let mission_id = value.as_str()?;
    if mission_id.is_empty() {
        None
    } else {
        Some(mission_id.to_string())
    }
}

pub fn set_current_mission(
    store_root: &Path,
    owner: &str,
    chat: &str,
    mission_id: &str,
) -> Result<(), String> {
    let mut map = read_current_map(store_root);
    map.insert(
        current_key(owner, chat),
        serde_json::Value::String(mission_id.to_string()),
    );
    write_current_map(store_root, &map)
}

pub fn clear_current_mission(store_root: &Path, owner: &str, chat: &str) -> Result<(), String> {
    let path = current_path(store_root);
    if !path.exists() {
        return Ok(());
    }
    let mut map = read_current_map(store_root);
    map.remove(&current_key(owner, chat));
    write_current_map(store_root, &map)
}

/// Path of a mission draft (`<store_root>/drafts/<id>.json`), same
/// convention as `aidv_flow`.
fn draft_file(store_root: &Path, mission_id: &str) -> PathBuf {
    store_root
        .join("drafts")
        .join(format!("{mission_id}.json"))
}

/// Type of the draft present for a mission: `None` if no file,
/// otherwise `Some(kind)` (`"contract"` or `"tickets"`). Unreadable file or
/// invalid JSON → readable error.
fn draft_kind(store_root: &Path, mission_id: &str) -> Result<Option<String>, String> {
    let path = draft_file(store_root, mission_id);
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|error| {
        format!(
            "cannot read draft {}: {error}",
            path.display()
        )
    })?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("unreadable draft for {mission_id}: {error}"))?;
    let kind = value
        .get("kind")
        .and_then(|kind| kind.as_str())
        .unwrap_or("")
        .to_string();
    Ok(Some(kind))
}

/// Short slug (a-z, 0-9, dashes, ≤ 24 characters) drawn from the request;
/// fallback `mission` if no usable character.
fn slug_from_request(request: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in request.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 24 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("mission");
    }
    slug
}

/// Mission identifier `{prefix}-{slug}-{epoch}` validated `[A-Za-z0-9_-]{1,64}`.
fn new_mission_id(opts: &ChatOptions, text: &str) -> Result<String, String> {
    let slug = slug_from_request(text);
    let mission_id = format!("{}-{}-{}", opts.mission_prefix, slug, opts.now_epoch_secs);
    validate_mission_id(&mission_id)
        .map_err(|error| format!("invalid mission identifier: {error}"))?;
    Ok(mission_id)
}

/// Simple repository summary: top-level entries (≤ 30, non-recursive,
/// `.git` excluded) + presence of README / Cargo.toml.
fn repo_summary(repo_root: &Path) -> String {
    let mut entries: Vec<String> = Vec::new();
    if let Ok(read_dir) = fs::read_dir(repo_root) {
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".git" {
                continue;
            }
            entries.push(name);
        }
    }
    entries.sort();
    entries.truncate(30);
    let listing = if entries.is_empty() {
        "(empty)".to_string()
    } else {
        entries.join(", ")
    };
    let readme = ["README.md", "README", "README.txt"]
        .iter()
        .any(|name| repo_root.join(name).exists());
    let cargo = repo_root.join("Cargo.toml").exists();
    format!(
        "Root entries (max 30): {listing}\nREADME: {}\nCargo.toml: {}",
        if readme { "present" } else { "absent" },
        if cargo { "present" } else { "absent" }
    )
}

/// First unanswered question in journal order.
fn first_unanswered<'a>(record: &'a MissionRecord) -> Option<&'a AskQuestion> {
    record.questions.iter().find(|question| {
        !record
            .answers
            .iter()
            .any(|answer| answer.question_id == question.id)
    })
}

/// Opens a new mission from the free text, asks the Ask questions
/// and returns only the first question.
fn open_new_mission(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    text: &str,
) -> Result<String, String> {
    let mission_id = new_mission_id(opts, text)?;
    let base_sha = GitWorkspace::new(&opts.repo_root, GitWriteConfig::default())
        .head_sha()
        .map_err(|error| format!("AIDV requires a valid git repository: {error}"))?;

    service
        .open_ask(&mission_id, &opts.repo_label, &opts.owner, &base_sha)
        .map_err(|error| format!("cannot open mission {mission_id}: {error}"))?;

    let ctx = DraftContext {
        mission_id: mission_id.clone(),
        repo: opts.repo_label.clone(),
        request: text.to_string(),
        repo_summary: repo_summary(&opts.repo_root),
    };
    let prompt = ask_questions_prompt(&ctx);
    let response = models
        .complete(AidvPhase::Ask, &prompt)
        .map_err(|error| format!("Ask model call failed: {error}"))?;
    let questions = parse_questions(&response)
        .map_err(|error| format!("invalid Ask response: {error}"))?;

    for question in &questions {
        service
            .ask_question(&mission_id, question)
            .map_err(|error| {
                format!(
                    "cannot record question {}: {error}",
                    question.id
                )
            })?;
    }

    set_current_mission(&opts.store_root, &opts.owner, &opts.chat, &mission_id)?;

    let mut out = format!("Mission {mission_id} opened.");
    if let Some(first) = questions.first() {
        out.push_str(&format!(
            "\nQuestion 1/{}: {}\nSimply answer this question.",
            questions.len(),
            first.text
        ));
    }
    Ok(out)
}

/// Consultative verification advisory after a successful run (`Verified`).
/// `None` if no usable candidate SHA (contract or evidences absent).
/// A failure / invalid response of the `verify` model never fails the
/// flow: it is mentioned in the text.
fn verify_advisory_text(models: &dyn PhaseModel, record: &MissionRecord) -> Option<String> {
    let contract = record.contract.as_ref()?;
    let sha = record
        .tickets
        .iter()
        .rev()
        .filter(|ticket| ticket.state == TicketState::Accepted)
        .find_map(|ticket| ticket.candidate_sha.clone())
        .or_else(|| record.evidences.last().map(|evidence| evidence.sha.clone()))?;

    let prompt = verify_prompt(contract, &record.evidences, "(diff not provided)", &sha);
    match models.complete(AidvPhase::Verify, &prompt) {
        Ok(response) => match parse_verify_advisory(&response) {
            Ok(advisory) => Some(format!(
                "Independent advisory (phase Verify): approve={}, engine decision=Verified, risks=[{}]",
                advisory.approve,
                advisory.risks.join(", ")
            )),
            Err(error) => Some(format!("(Verify advisory unavailable: {error})")),
        },
        Err(error) => Some(format!("(Verify advisory unavailable: {error})")),
    }
}

/// After `run_start`: adds the Verify advisory if the mission is `Verified` then
/// clears the active mission pointer (mission delivered).
fn finalize_run(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    mission_id: &str,
    run_text: String,
) -> Result<String, String> {
    let record = service
        .load(mission_id)
        .map_err(|error| format!("cannot reload mission {mission_id}: {error}"))?;
    let mut out = run_text;
    if record.state == MissionState::Verified {
        if let Some(advisory) = verify_advisory_text(models, &record) {
            out.push('\n');
            out.push_str(&advisory);
        }
        clear_current_mission(&opts.store_root, &opts.owner, &opts.chat)?;
    }
    Ok(out)
}

/// Chains without gates after contract confirmation: ticket confirmation
/// (phase Do) then execution + Verify advisory.
fn chain_after_contract_confirm(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    mission_id: &str,
    confirm_contract_text: String,
) -> Result<String, String> {
    let confirm_tickets_text = confirm_start(
        service,
        &opts.store_root,
        &Bound {
            models,
            phase: AidvPhase::Do,
        },
        mission_id,
        "",
    )?;
    let run_text = run_start(
        service,
        &Bound {
            models,
            phase: AidvPhase::Do,
        },
        mission_id,
        opts.max_attempts,
    )?;
    let run_text = finalize_run(service, models, opts, mission_id, run_text)?;
    Ok(format!(
        "{confirm_contract_text}\n\n{confirm_tickets_text}\n\n{run_text}"
    ))
}

/// Chains confirmed plan (`tickets`) + execution + advisory (no-gates mode).
fn confirm_tickets_and_run(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    mission_id: &str,
    prefix: &str,
) -> Result<String, String> {
    let confirm_tickets_text = confirm_start(
        service,
        &opts.store_root,
        &Bound {
            models,
            phase: AidvPhase::Do,
        },
        mission_id,
        "",
    )?;
    let run_text = run_start(
        service,
        &Bound {
            models,
            phase: AidvPhase::Do,
        },
        mission_id,
        opts.max_attempts,
    )?;
    let run_text = finalize_run(service, models, opts, mission_id, run_text)?;
    Ok(format!("{prefix}\n\n{confirm_tickets_text}\n\n{run_text}"))
}

/// Ask phase: questions one by one, then contract draft and gate G1.
fn handle_ask(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    mission_id: &str,
    record: MissionRecord,
    text: &str,
) -> Result<String, String> {
    match draft_kind(&opts.store_root, mission_id)?.as_deref() {
        Some("contract") => {
            if !opts.require_gates {
                let confirm_text = confirm_start(
                    service,
                    &opts.store_root,
                    &Bound {
                        models,
                        phase: AidvPhase::Itemize,
                    },
                    mission_id,
                    "",
                )?;
                return chain_after_contract_confirm(
                    service,
                    models,
                    opts,
                    mission_id,
                    confirm_text,
                );
            }
            match detect_intent(text) {
                ChatIntent::Confirm => confirm_start(
                    service,
                    &opts.store_root,
                    &Bound {
                        models,
                        phase: AidvPhase::Itemize,
                    },
                    mission_id,
                    "",
                ),
                ChatIntent::Reject => {
                    reject_start(&opts.store_root, mission_id, "")?;
                    let draft = draft_start(
                        service,
                        &opts.store_root,
                        &Bound {
                            models,
                            phase: AidvPhase::Ask,
                        },
                        mission_id,
                        "",
                    )?;
                    Ok(format!("Draft rejected.\n\n{draft}"))
                }
                ChatIntent::Other => {
                    let reason = text.trim();
                    reject_start(&opts.store_root, mission_id, reason)?;
                    let draft = draft_start(
                        service,
                        &opts.store_root,
                        &Bound {
                            models,
                            phase: AidvPhase::Ask,
                        },
                        mission_id,
                        "",
                    )?;
                    Ok(format!("Revision requested: {reason}\n\n{draft}"))
                }
            }
        }
        Some(other) => Err(format!(
            "unexpected draft type ({other}) for mission {mission_id} in phase Ask"
        )),
        None => {
            let pending = first_unanswered(&record).map(|question| question.id.clone());
            if let Some(pending_id) = pending {
                service
                    .record_answer(
                        mission_id,
                        &AskAnswer {
                            question_id: pending_id,
                            answer: text.to_string(),
                        },
                    )
                    .map_err(|error| format!("cannot record answer: {error}"))?;

                let record = service
                    .load(mission_id)
                    .map_err(|error| format!("cannot reload mission {mission_id}: {error}"))?;
                let total = record.questions.len();
                if let Some(next) = first_unanswered(&record) {
                    let position = record
                        .questions
                        .iter()
                        .position(|question| question.id == next.id)
                        .map(|index| index + 1)
                        .unwrap_or(1);
                    return Ok(format!(
                        "Answer noted. Question {position}/{total}: {}",
                        next.text
                    ));
                }

                let draft = draft_start(
                    service,
                    &opts.store_root,
                    &Bound {
                        models,
                        phase: AidvPhase::Ask,
                    },
                    mission_id,
                    "",
                )?;
                let out = format!("All questions are answered.\n\n{draft}");
                if opts.require_gates {
                    return Ok(out);
                }
                let confirm_text = confirm_start(
                    service,
                    &opts.store_root,
                    &Bound {
                        models,
                        phase: AidvPhase::Itemize,
                    },
                    mission_id,
                    "",
                )?;
                chain_after_contract_confirm(
                    service,
                    models,
                    opts,
                    mission_id,
                    format!("{out}\n\n{confirm_text}"),
                )
            } else {
                let draft = draft_start(
                    service,
                    &opts.store_root,
                    &Bound {
                        models,
                        phase: AidvPhase::Ask,
                    },
                    mission_id,
                    "",
                )?;
                if opts.require_gates {
                    return Ok(draft);
                }
                let confirm_text = confirm_start(
                    service,
                    &opts.store_root,
                    &Bound {
                        models,
                        phase: AidvPhase::Itemize,
                    },
                    mission_id,
                    "",
                )?;
                chain_after_contract_confirm(
                    service,
                    models,
                    opts,
                    mission_id,
                    format!("{draft}\n\n{confirm_text}"),
                )
            }
        }
    }
}

/// Itemize phase: confirmed plan draft → Do + run, rejected → new plan.
fn handle_itemize(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    mission_id: &str,
    text: &str,
) -> Result<String, String> {
    match draft_kind(&opts.store_root, mission_id)?.as_deref() {
        Some("tickets") => {
            if !opts.require_gates {
                return confirm_tickets_and_run(service, models, opts, mission_id, "");
            }
            match detect_intent(text) {
                ChatIntent::Confirm => {
                    let confirm_tickets_text = confirm_start(
                        service,
                        &opts.store_root,
                        &Bound {
                            models,
                            phase: AidvPhase::Do,
                        },
                        mission_id,
                        "",
                    )?;
                    let run_text = run_start(
                        service,
                        &Bound {
                            models,
                            phase: AidvPhase::Do,
                        },
                        mission_id,
                        opts.max_attempts,
                    )?;
                    let run_text = finalize_run(service, models, opts, mission_id, run_text)?;
                    Ok(format!("{confirm_tickets_text}\n\n{run_text}"))
                }
                ChatIntent::Reject => {
                    reject_start(&opts.store_root, mission_id, "")?;
                    let draft = draft_start(
                        service,
                        &opts.store_root,
                        &Bound {
                            models,
                            phase: AidvPhase::Itemize,
                        },
                        mission_id,
                        "",
                    )?;
                    Ok(format!("Draft rejected.\n\n{draft}"))
                }
                ChatIntent::Other => {
                    let reason = text.trim();
                    reject_start(&opts.store_root, mission_id, reason)?;
                    let draft = draft_start(
                        service,
                        &opts.store_root,
                        &Bound {
                            models,
                            phase: AidvPhase::Itemize,
                        },
                        mission_id,
                        "",
                    )?;
                    Ok(format!("Revision requested: {reason}\n\n{draft}"))
                }
            }
        }
        Some(other) => Err(format!(
            "unexpected draft type ({other}) for mission {mission_id} in phase Itemize"
        )),
        None => {
            let draft = draft_start(
                service,
                &opts.store_root,
                &Bound {
                    models,
                    phase: AidvPhase::Itemize,
                },
                mission_id,
                "",
            )?;
            if opts.require_gates {
                return Ok(draft);
            }
            confirm_tickets_and_run(service, models, opts, mission_id, &draft)
        }
    }
}

/// Do phase: `Confirm` (or no-gates mode) launches / relaunches execution,
/// otherwise help message.
fn handle_do(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    mission_id: &str,
    text: &str,
) -> Result<String, String> {
    if detect_intent(text) == ChatIntent::Confirm || !opts.require_gates {
        let run_text = run_start(
            service,
            &Bound {
                models,
                phase: AidvPhase::Do,
            },
            mission_id,
            opts.max_attempts,
        )?;
        return finalize_run(service, models, opts, mission_id, run_text);
    }
    Ok(format!(
        "Mission {mission_id} is in phase Do: reply \"yes\" to launch (or relaunch) execution; /aidv show {mission_id} for the state."
    ))
}

/// Handles a free-form text message and returns the reply to display.
/// See the detailed behavior in the module doc and `docs/aidv-mode-design.md`.
pub fn handle_text(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    text: &str,
) -> Result<String, String> {
    let mut active: Option<(String, MissionRecord)> = None;

    if let Some(mission_id) = current_mission(&opts.store_root, &opts.owner, &opts.chat) {
        match service.load(&mission_id) {
            Ok(record) => match record.state {
                MissionState::Verified
                | MissionState::Blocked { .. }
                | MissionState::Cancelled(_) => {
                    clear_current_mission(&opts.store_root, &opts.owner, &opts.chat)?;
                }
                _ => active = Some((mission_id, record)),
            },
            Err(_) => {
                // Mission not found or unreadable: the pointer is stale.
                clear_current_mission(&opts.store_root, &opts.owner, &opts.chat)?;
            }
        }
    }

    let Some((mission_id, record)) = active else {
        return open_new_mission(service, models, opts, text);
    };

    match &record.state {
        MissionState::Ask => handle_ask(service, models, opts, &mission_id, record, text),
        MissionState::Itemize => handle_itemize(service, models, opts, &mission_id, text),
        MissionState::Do => handle_do(service, models, opts, &mission_id, text),
        MissionState::Verify => Ok(format!(
            "Mission {mission_id} is in phase Verify: /aidv show {mission_id} for the state."
        )),
        MissionState::Paused(_) => Ok(format!(
            "Mission {mission_id} is paused: /aidv show {mission_id} for the state."
        )),
        MissionState::Verified | MissionState::Blocked { .. } | MissionState::Cancelled(_) => {
            // Handled above (pointer cleared + new mission).
            open_new_mission(service, models, opts, text)
        }
    }
}