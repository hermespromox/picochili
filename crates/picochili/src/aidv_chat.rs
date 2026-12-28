//! Conversation AIDV **naturelle** : après `/AIDV`, chaque message texte de
//! l'utilisateur fait avancer la mission courante sans commandes techniques.
//!
//! Machine à états (dérivée du journal + des brouillons `.draft.json`) :
//! - pas de mission active → le texte ouvre une mission (Ask, modèle `ask`) et
//!   les questions sont posées **une par une** ;
//! - chaque message répond à la question en attente (`record_answer`) ; quand
//!   toutes sont répondues, le contrat est rédigé (`draft_start`) et présenté ;
//! - sur un brouillon (contrat ou plan) : intention `Confirm` → `confirm_start`
//!   (G1 puis G2), `Reject`/`Other` → `reject_start` (raison = texte) puis
//!   nouveau brouillon ;
//! - après G2 (état `Do`) : `run_start` (LlmCoder + Do parallèle) puis avis de
//!   vérification (modèle `verify`, consultatif) et rapport ; la mission est
//!   terminée (`Verified`) → pointeur de mission active effacé.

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

/// Modèle par phase : production = turn runner par phase ; tests = réponses
/// canées. Permet d'utiliser un modèle différent pour A, I, D, V.
///
/// `Send + Sync` est requis pour implémenter `pico_aidv_run::auto::ModelClient`
/// (lui-même `Send + Sync`) via l'adaptateur privé [`Bound`], notamment quand
/// le Do parallèle partage le Coder entre threads.
pub trait PhaseModel: Send + Sync {
    fn complete(&self, phase: AidvPhase, prompt: &str) -> Result<String, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatIntent {
    Confirm,
    Reject,
    Other,
}

/// Adaptateur privé `PhaseModel` → `ModelClient` : fige la phase courante et
/// délègue la complétion au modèle par phase.
struct Bound<'a> {
    models: &'a dyn PhaseModel,
    phase: AidvPhase,
}

impl ModelClient for Bound<'_> {
    fn complete(&self, prompt: &str) -> Result<String, String> {
        self.models.complete(self.phase, prompt)
    }
}

/// Retire les accents français courants (repli ASCII) pour comparer les
/// mots-clés sans dépendre des diacritiques saisis.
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

/// Normalise un texte libre : trim, minuscules, apostrophes typographiques
/// ramenées à `'`, accents repliés, puis ponctuation de tête et de queue
/// retirée (avec les espaces adjacents).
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

/// Un mot-clé matche si le texte normalisé est exactement ce mot-clé, ou
/// commence par lui sans aucun mot supplémentaire après (seulement de la
/// ponctuation résiduelle). Une phrase longue comme « oui mais… » ou
/// « non, plutôt… » reste `Other` (révision).
fn matches_keyword(text: &str, keyword: &str) -> bool {
    if text == keyword {
        return true;
    }
    match text.strip_prefix(keyword) {
        Some(rest) => !rest.chars().any(|ch| ch.is_alphanumeric()),
        None => false,
    }
}

/// Intention sur texte libre : `oui`, `ok`, `d'accord`, `confirme`, `vas-y`,
/// `go`, `yes`, `parfait` (texte normalisé, ponctuation/accents ignorés en
/// début de message) → `Confirm` ; `non`, `no`, `rejette`, `annule`, `stop`,
/// `attends` → `Reject` ; sinon `Other` (considéré comme une révision).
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
    ];
    const REJECT_WORDS: &[&str] = &[
        "non", "no", "rejette", "rejeter", "annule", "stop", "attends", "pas",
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

/// Options d'une conversation AIDV (fournies par l'appelant : daemon/CLI).
#[derive(Debug, Clone)]
pub struct ChatOptions {
    /// Racine du store de missions (ex. `<data_dir>/aidv`).
    pub store_root: PathBuf,
    /// Dépôt git de travail.
    pub repo_root: PathBuf,
    /// Racine des worktrees de tickets.
    pub worktree_root: PathBuf,
    /// Libellé du dépôt (affichage).
    pub repo_label: String,
    pub owner: String,
    /// Clé de conversation (chat id Telegram ou session).
    pub chat: String,
    /// Préfixe des ids de mission générés (ex. `M`).
    pub mission_prefix: String,
    pub max_attempts: u32,
    /// `false` → enchaîne les gates sans demander de confirmation.
    pub require_gates: bool,
    /// Horodatage (secondes epoch) fourni par l'appelant (pas d'horloge dans les tests).
    pub now_epoch_secs: u64,
}

/// Chemin du pointeur de mission courante (`<store_root>/current.json`).
fn current_path(store_root: &Path) -> PathBuf {
    store_root.join("current.json")
}

/// Clé de conversation dans `current.json`.
fn current_key(owner: &str, chat: &str) -> String {
    format!("{owner}|{chat}")
}

/// Lit la table `current.json` ; absent, illisible ou non-objet → table vide
/// (aucune panique, fail-safe).
fn read_current_map(store_root: &Path) -> serde_json::Map<String, serde_json::Value> {
    match fs::read_to_string(current_path(store_root)) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        },
        Err(_) => serde_json::Map::new(),
    }
}

/// Écriture atomique de la table `current.json` (crée le dossier parent).
fn write_current_map(
    store_root: &Path,
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let path = current_path(store_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "création du répertoire {} impossible: {error}",
                parent.display()
            )
        })?;
    }
    let bytes = serde_json::to_vec_pretty(map)
        .map_err(|error| format!("encodage de current.json impossible: {error}"))?;
    pico_store::fsutil::atomic_write(&path, &bytes).map_err(|error| {
        format!(
            "écriture atomique de {} impossible: {error}",
            path.display()
        )
    })
}

/// Mission active pour `(owner, chat)` : `None` si aucune / mission terminée.
/// Stockée dans `<store_root>/current.json` (clé `owner|chat` → mission_id).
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

/// Chemin du brouillon d'une mission (`<store_root>/drafts/<id>.json`), même
/// convention que `aidv_flow`.
fn draft_file(store_root: &Path, mission_id: &str) -> PathBuf {
    store_root
        .join("drafts")
        .join(format!("{mission_id}.json"))
}

/// Type du brouillon présent pour une mission : `None` si aucun fichier,
/// sinon `Some(kind)` (`"contract"` ou `"tickets"`). Fichier illisible ou
/// JSON invalide → erreur lisible.
fn draft_kind(store_root: &Path, mission_id: &str) -> Result<Option<String>, String> {
    let path = draft_file(store_root, mission_id);
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|error| {
        format!(
            "lecture du brouillon {} impossible: {error}",
            path.display()
        )
    })?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("brouillon illisible pour {mission_id}: {error}"))?;
    let kind = value
        .get("kind")
        .and_then(|kind| kind.as_str())
        .unwrap_or("")
        .to_string();
    Ok(Some(kind))
}

/// Slug court (a-z, 0-9, tirets, ≤ 24 caractères) tiré de la demande ;
/// repli `mission` si aucun caractère exploitable.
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

/// Identifiant de mission `{prefix}-{slug}-{epoch}` validé `[A-Za-z0-9_-]{1,64}`.
fn new_mission_id(opts: &ChatOptions, text: &str) -> Result<String, String> {
    let slug = slug_from_request(text);
    let mission_id = format!("{}-{}-{}", opts.mission_prefix, slug, opts.now_epoch_secs);
    validate_mission_id(&mission_id)
        .map_err(|error| format!("identifiant de mission invalide: {error}"))?;
    Ok(mission_id)
}

/// Résumé simple du dépôt : entrées de premier niveau (≤ 30, non récursif,
/// `.git` exclu) + présence de README / Cargo.toml.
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
        "(vide)".to_string()
    } else {
        entries.join(", ")
    };
    let readme = ["README.md", "README", "README.txt"]
        .iter()
        .any(|name| repo_root.join(name).exists());
    let cargo = repo_root.join("Cargo.toml").exists();
    format!(
        "Entrées racine (max 30): {listing}\nREADME: {}\nCargo.toml: {}",
        if readme { "présent" } else { "absent" },
        if cargo { "présent" } else { "absent" }
    )
}

/// Première question sans réponse dans l'ordre du journal.
fn first_unanswered<'a>(record: &'a MissionRecord) -> Option<&'a AskQuestion> {
    record.questions.iter().find(|question| {
        !record
            .answers
            .iter()
            .any(|answer| answer.question_id == question.id)
    })
}

/// Ouvre une nouvelle mission à partir du texte libre, pose les questions Ask
/// et renvoie la première question seulement.
fn open_new_mission(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    text: &str,
) -> Result<String, String> {
    let mission_id = new_mission_id(opts, text)?;
    let base_sha = GitWorkspace::new(&opts.repo_root, GitWriteConfig::default())
        .head_sha()
        .map_err(|error| format!("AIDV nécessite un dépôt git valide : {error}"))?;

    service
        .open_ask(&mission_id, &opts.repo_label, &opts.owner, &base_sha)
        .map_err(|error| format!("ouverture de la mission {mission_id} impossible: {error}"))?;

    let ctx = DraftContext {
        mission_id: mission_id.clone(),
        repo: opts.repo_label.clone(),
        request: text.to_string(),
        repo_summary: repo_summary(&opts.repo_root),
    };
    let prompt = ask_questions_prompt(&ctx);
    let response = models
        .complete(AidvPhase::Ask, &prompt)
        .map_err(|error| format!("appel modèle Ask échoué: {error}"))?;
    let questions = parse_questions(&response)
        .map_err(|error| format!("réponse Ask invalide: {error}"))?;

    for question in &questions {
        service
            .ask_question(&mission_id, question)
            .map_err(|error| {
                format!(
                    "enregistrement de la question {} impossible: {error}",
                    question.id
                )
            })?;
    }

    set_current_mission(&opts.store_root, &opts.owner, &opts.chat, &mission_id)?;

    let mut out = format!("Mission {mission_id} ouverte.");
    if let Some(first) = questions.first() {
        out.push_str(&format!(
            "\nQuestion 1/{} : {}\nRéponds simplement à cette question.",
            questions.len(),
            first.text
        ));
    }
    Ok(out)
}

/// Avis de vérification consultatif après un run réussi (`Verified`).
/// `None` si aucun SHA candidat exploitable (contrat ou preuves absents).
/// Une panne / réponse invalide du modèle `verify` ne fait jamais échouer le
/// flux : elle est mentionnée dans le texte.
fn verify_advisory_text(models: &dyn PhaseModel, record: &MissionRecord) -> Option<String> {
    let contract = record.contract.as_ref()?;
    let sha = record
        .tickets
        .iter()
        .rev()
        .filter(|ticket| ticket.state == TicketState::Accepted)
        .find_map(|ticket| ticket.candidate_sha.clone())
        .or_else(|| record.evidences.last().map(|evidence| evidence.sha.clone()))?;

    let prompt = verify_prompt(contract, &record.evidences, "(diff non fourni)", &sha);
    match models.complete(AidvPhase::Verify, &prompt) {
        Ok(response) => match parse_verify_advisory(&response) {
            Ok(advisory) => Some(format!(
                "Avis indépendant (phase Verify) : approve={}, décision moteur=Verified, risques=[{}]",
                advisory.approve,
                advisory.risks.join(", ")
            )),
            Err(error) => Some(format!("(avis Verify indisponible : {error})")),
        },
        Err(error) => Some(format!("(avis Verify indisponible : {error})")),
    }
}

/// Après `run_start` : ajoute l'avis Verify si la mission est `Verified` puis
/// efface le pointeur de mission active (mission livrée).
fn finalize_run(
    service: &MissionService,
    models: &dyn PhaseModel,
    opts: &ChatOptions,
    mission_id: &str,
    run_text: String,
) -> Result<String, String> {
    let record = service
        .load(mission_id)
        .map_err(|error| format!("relecture de la mission {mission_id} impossible: {error}"))?;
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

/// Enchaîne sans gates après la confirmation du contrat : confirmation des
/// tickets (phase Do) puis exécution + avis Verify.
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

/// Enchaîne plan (`tickets`) confirmé + exécution + avis (mode sans gates).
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

/// Phase Ask : questions une par une, puis brouillon de contrat et gate G1.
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
                    Ok(format!("Brouillon rejeté.\n\n{draft}"))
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
                    Ok(format!("Révision demandée : {reason}\n\n{draft}"))
                }
            }
        }
        Some(other) => Err(format!(
            "type de brouillon inattendu ({other}) pour la mission {mission_id} en phase Ask"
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
                    .map_err(|error| format!("enregistrement de la réponse impossible: {error}"))?;

                let record = service
                    .load(mission_id)
                    .map_err(|error| format!("relecture de la mission {mission_id} impossible: {error}"))?;
                let total = record.questions.len();
                if let Some(next) = first_unanswered(&record) {
                    let position = record
                        .questions
                        .iter()
                        .position(|question| question.id == next.id)
                        .map(|index| index + 1)
                        .unwrap_or(1);
                    return Ok(format!(
                        "Réponse notée. Question {position}/{total} : {}",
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
                let out = format!("Toutes les questions ont une réponse.\n\n{draft}");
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

/// Phase Itemize : brouillon de plan confirmé → Do + run, rejeté → nouveau plan.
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
                    Ok(format!("Brouillon rejeté.\n\n{draft}"))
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
                    Ok(format!("Révision demandée : {reason}\n\n{draft}"))
                }
            }
        }
        Some(other) => Err(format!(
            "type de brouillon inattendu ({other}) pour la mission {mission_id} en phase Itemize"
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

/// Phase Do : `Confirm` (ou mode sans gates) lance / relance l'exécution,
/// sinon message d'aide.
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
        "La mission {mission_id} est en phase Do : réponds « oui » pour lancer (ou relancer) l'exécution ; /aidv show {mission_id} pour l'état."
    ))
}

/// Traite un message texte libre et renvoie la réponse à afficher.
/// Voir le comportement détaillé dans le doc du module et `docs/aidv-mode-design.md`.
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
                // Mission introuvable ou illisible : le pointeur est obsolète.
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
            "La mission {mission_id} est en phase Verify : /aidv show {mission_id} pour l'état."
        )),
        MissionState::Paused(_) => Ok(format!(
            "La mission {mission_id} est en pause : /aidv show {mission_id} pour l'état."
        )),
        MissionState::Verified | MissionState::Blocked { .. } | MissionState::Cancelled(_) => {
            // Traités plus haut (pointeur effacé + nouvelle mission).
            open_new_mission(service, models, opts, text)
        }
    }
}