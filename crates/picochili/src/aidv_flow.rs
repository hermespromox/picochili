//! Flux AIDV branché sur Telegram : `/feature`, `/aidv answer`, `/aidv go`,
//! gates `/aidv draft|confirm|reject` et exécution `/aidv run`.
//!
//! Le modèle réel passe par `ReadOnlyTurnRunner` (sync) via l'adaptateur
//! [`TurnRunnerModel`] qui implémente `pico_aidv_run::auto::ModelClient`.
//! Les brouillons de contrat/plan vivent hors du journal dans
//! `<store_root>/drafts/<mission_id>.json` ; seule la confirmation écrit les
//! événements (`record_contract` / `record_tickets`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use pico_aidv::model::{AskAnswer, Contract, MissionState, Ticket};
use pico_aidv_run::auto::ModelClient;
use pico_aidv_run::draft::{
    ask_questions_prompt, contract_prompt, parse_contract, parse_questions, parse_tickets,
    tickets_prompt, DraftContext,
};
use pico_aidv_run::llmcoder::LlmCoder;
use pico_aidv_run::{MissionService, ServiceConfig};
use pico_store::missions::validate_mission_id;
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;

use crate::turn_runner::ReadOnlyTurnRunner;

/// Nombre maximal de tentatives par ticket pour `/aidv run`.
pub const AIDV_MAX_ATTEMPTS: u32 = 2;

/// Dossier des brouillons hors journal (`<store_root>/drafts`).
fn drafts_dir(store_root: &Path) -> PathBuf {
    store_root.join("drafts")
}

/// Fichier brouillon d'une mission : `{kind:"contract"|"tickets", ...}`.
fn draft_path(store_root: &Path, mission_id: &str) -> PathBuf {
    drafts_dir(store_root).join(format!("{mission_id}.json"))
}

/// Fichier contenant la dernière raison de rejet d'un brouillon.
fn reject_path(store_root: &Path, mission_id: &str) -> PathBuf {
    drafts_dir(store_root).join(format!("{mission_id}.reject"))
}

/// Écriture atomique d'un fichier JSON (crée le dossier parent au besoin).
fn write_json_atomic(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "création du répertoire {} impossible: {error}",
                parent.display()
            )
        })?;
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("encodage JSON impossible: {error}"))?;
    pico_store::fsutil::atomic_write(path, &bytes).map_err(|error| {
        format!(
            "écriture atomique de {} impossible: {error}",
            path.display()
        )
    })
}

/// Écriture atomique d'un fichier texte (créé le dossier parent au besoin).
fn write_text_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "création du répertoire {} impossible: {error}",
                parent.display()
            )
        })?;
    }
    pico_store::fsutil::atomic_write(path, text.as_bytes()).map_err(|error| {
        format!(
            "écriture atomique de {} impossible: {error}",
            path.display()
        )
    })
}

/// Lit le brouillon JSON d'une mission. Absent → erreur invitant à `/aidv draft`.
fn read_draft(store_root: &Path, mission_id: &str) -> Result<serde_json::Value, String> {
    let path = draft_path(store_root, mission_id);
    let text = fs::read_to_string(&path)
        .map_err(|_| format!("aucun brouillon : /aidv draft {mission_id}"))?;
    serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|error| format!("brouillon illisible pour {mission_id}: {error}"))
}

/// Rend un brouillon de contrat : objectif, décisions, critères AC-xx,
/// contrôles obligatoires (sans la ligne de gate).
fn render_contract_body(contract: &Contract) -> String {
    let mut out = format!("Objectif: {}\n", contract.goal);
    if contract.decisions.is_empty() {
        out.push_str("Décisions: aucune\n");
    } else {
        out.push_str("Décisions:\n");
        for decision in &contract.decisions {
            out.push_str(&format!("- {}: {}\n", decision.id, decision.text));
        }
    }
    if !contract.exclusions.is_empty() {
        out.push_str("Exclusions:\n");
        for exclusion in &contract.exclusions {
            out.push_str(&format!("- {exclusion}\n"));
        }
    }
    if !contract.assumptions.is_empty() {
        out.push_str("Hypothèses:\n");
        for assumption in &contract.assumptions {
            out.push_str(&format!("- {assumption}\n"));
        }
    }
    out.push_str("Critères d'acceptation:\n");
    for criterion in &contract.criteria {
        out.push_str(&format!("- {}: {}\n", criterion.id, criterion.text));
    }
    out.push_str("Contrôles obligatoires:\n");
    for check in &contract.required_checks {
        let command = check.command.as_deref().unwrap_or("(aucune)");
        out.push_str(&format!(
            "- {}: {} (commande: {})\n",
            check.id, check.description, command
        ));
    }
    out
}

/// Rend un plan de tickets (sans la ligne de gate).
fn render_tickets_body(mission_id: &str, tickets: &[Ticket]) -> String {
    let mut out = format!("Mission AIDV {mission_id} — plan proposé (non enregistré)\n");
    out.push_str("Tickets:\n");
    for ticket in tickets {
        let depends_on = if ticket.depends_on.is_empty() {
            "aucune".to_string()
        } else {
            ticket.depends_on.join(", ")
        };
        let criteria = if ticket.criteria_ids.is_empty() {
            "aucun".to_string()
        } else {
            ticket.criteria_ids.join(", ")
        };
        out.push_str(&format!(
            "- {}: {}\n  dépend de: {}\n  critères: {}\n",
            ticket.id, ticket.title, depends_on, criteria
        ));
    }
    out
}

/// Construit le contexte de brouillon (repo du record, résumé non fourni) et
/// la demande enrichie de la dernière raison de rejet éventuelle.
fn draft_context(
    store_root: &Path,
    mission_id: &str,
    record: &pico_aidv::model::MissionRecord,
    request: &str,
) -> (DraftContext, Option<PathBuf>) {
    let reject_file = reject_path(store_root, mission_id);
    let reject_reason = fs::read_to_string(&reject_file)
        .ok()
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty());
    let mut request_text = if request.trim().is_empty() {
        "(non fournie)".to_string()
    } else {
        request.trim().to_string()
    };
    let pending_reject = if let Some(reason) = reject_reason {
        request_text.push_str(&format!(
            "\n\nRévision demandée par l'utilisateur : {reason}"
        ));
        Some(reject_file)
    } else {
        None
    };
    let ctx = DraftContext {
        mission_id: mission_id.to_string(),
        repo: record.repo.clone(),
        request: request_text,
        repo_summary: "(non fourni)".to_string(),
    };
    (ctx, pending_reject)
}

/// Supprime le fichier de rejet après prise en compte.
fn remove_reject_file(path: Option<PathBuf>) {
    if let Some(path) = path {
        let _ = fs::remove_file(path);
    }
}

/// Adaptateur synchrone : un tour modèle en lecture seule par complétion.
pub struct TurnRunnerModel {
    runner: Arc<dyn ReadOnlyTurnRunner>,
}

impl TurnRunnerModel {
    pub fn new(runner: Arc<dyn ReadOnlyTurnRunner>) -> Self {
        Self { runner }
    }
}

impl ModelClient for TurnRunnerModel {
    fn complete(&self, prompt: &str) -> Result<String, String> {
        self.runner.run(prompt)
    }
}

/// Ouvre le store AIDV et prépare le service avec la configuration par défaut
/// de git et le sandbox borné (120 s, 1 Mio de sortie).
pub fn build_service(
    store_root: &Path,
    repo_root: &Path,
    worktree_root: &Path,
) -> Result<MissionService, String> {
    let config = ServiceConfig {
        repo_root: repo_root.to_path_buf(),
        worktree_root: worktree_root.to_path_buf(),
        git: GitWriteConfig::default(),
        sandbox: SandboxConfig {
            timeout_secs: 120,
            max_output_bytes: 1_048_576,
        },
    };
    MissionService::open(store_root, config).map_err(|error| {
        format!(
            "ouverture du store AIDV impossible ({}): {error}",
            store_root.display()
        )
    })
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Identifiant de mission valide (`[A-Za-z0-9_-]{1,64}`) : slug court de la
/// demande suivi d'un suffixe epoch en secondes.
pub fn mission_id_from_request(request: &str) -> String {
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
        if slug.len() >= 32 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("mission");
    }
    let suffix = format!("-{}", now_unix_secs());
    let max_slug = 64usize.saturating_sub(suffix.len());
    if slug.len() > max_slug {
        slug.truncate(max_slug);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    if slug.is_empty() {
        slug.push('m');
    }
    format!("{slug}{suffix}")
}

/// Résumé simple du dépôt : entrées de premier niveau (≤ 30, triées) et
/// présence de `README*` / `Cargo.toml`.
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

/// `/feature <demande>` : crée la mission, fait poser les questions Ask par
/// le modèle et renvoie l'id de mission + les questions + les instructions
/// `/aidv answer` / `/aidv go`.
pub fn feature_start(
    service: &MissionService,
    model: &dyn ModelClient,
    repo_label: &str,
    owner: &str,
    repo_root: &Path,
    request: &str,
) -> Result<String, String> {
    let request = request.trim();
    if request.is_empty() {
        return Err("demande vide : usage /feature <demande>".to_string());
    }

    // SHA de base : exige un dépôt git avec au moins un commit.
    let base_sha = GitWorkspace::new(repo_root, GitWriteConfig::default())
        .head_sha()
        .map_err(|error| {
            format!(
                "dépôt git introuvable ou sans commit dans {}: {error}",
                repo_root.display()
            )
        })?;

    let mission_id = mission_id_from_request(request);
    validate_mission_id(&mission_id)
        .map_err(|error| format!("identifiant de mission invalide: {error}"))?;

    service
        .open_ask(&mission_id, repo_label, owner, &base_sha)
        .map_err(|error| format!("ouverture de la mission {mission_id} impossible: {error}"))?;

    let ctx = DraftContext {
        mission_id: mission_id.clone(),
        repo: repo_label.to_string(),
        request: request.to_string(),
        repo_summary: repo_summary(repo_root),
    };
    let prompt = ask_questions_prompt(&ctx);
    let response = model
        .complete(&prompt)
        .map_err(|error| format!("appel modèle Ask échoué: {error}"))?;
    let questions =
        parse_questions(&response).map_err(|error| format!("réponse Ask invalide: {error}"))?;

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

    let mut out = format!(
        "Mission AIDV créée: {mission_id}\nÉtat: Ask\n\nQuestions:\n"
    );
    for question in &questions {
        out.push_str(&format!("{}. {}\n", question.id, question.text));
    }
    out.push_str(&format!(
        "\nRépondre: /aidv answer {mission_id} <Q-id> <réponse>\nPuis: /aidv go {mission_id}\n"
    ));
    Ok(out)
}

/// `/aidv answer <mission> <question_id> <texte>` : enregistre la réponse
/// (aucune écriture si refus) puis indique les questions restantes.
pub fn answer_record(
    service: &MissionService,
    mission_id: &str,
    question_id: &str,
    answer: &str,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    let question_id = question_id.trim();
    let answer = answer.trim();
    if mission_id.is_empty() || question_id.is_empty() || answer.is_empty() {
        return Err("usage: /aidv answer <mission> <question_id> <réponse>".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("identifiant de mission invalide: {error}"))?;

    service
        .record_answer(
            mission_id,
            &AskAnswer {
                question_id: question_id.to_string(),
                answer: answer.to_string(),
            },
        )
        .map_err(|error| {
            format!(
                "réponse refusée pour la mission {mission_id} / question {question_id}: {error}"
            )
        })?;

    let record = service
        .load(mission_id)
        .map_err(|error| format!("relecture de la mission {mission_id} impossible: {error}"))?;
    let remaining: Vec<String> = record
        .questions
        .iter()
        .filter(|question| {
            !record
                .answers
                .iter()
                .any(|existing| existing.question_id == question.id)
        })
        .map(|question| question.id.clone())
        .collect();

    let mut out = format!(
        "Réponse enregistrée pour la mission {mission_id} (question {question_id})."
    );
    if remaining.is_empty() {
        out.push_str(&format!(
            "\nToutes les questions sont répondues — /aidv go {mission_id}"
        ));
    } else {
        out.push_str(&format!("\nQuestions restantes: {}", remaining.join(", ")));
    }
    Ok(out)
}

/// `/aidv go <mission> [reste]` : Itemize par le modèle (contrat + tickets)
/// puis `close_ask` → phase `Do`. Aucun ticket n'est exécuté ici.
pub fn itemize_start(
    service: &MissionService,
    model: &dyn ModelClient,
    mission_id: &str,
    request: &str,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv go <mission> [demande]".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("identifiant de mission invalide: {error}"))?;

    let record = service
        .load(mission_id)
        .map_err(|error| format!("mission introuvable ou illisible ({mission_id}): {error}"))?;
    if record.state != MissionState::Ask {
        return Err(format!(
            "la mission {mission_id} n'est pas en phase Ask (état {:?}); /aidv go exige une mission en Ask",
            record.state
        ));
    }

    let request = if request.trim().is_empty() {
        "(non fournie)"
    } else {
        request.trim()
    };
    let ctx = DraftContext {
        mission_id: mission_id.to_string(),
        repo: record.repo.clone(),
        request: request.to_string(),
        repo_summary: "(non fourni)".to_string(),
    };

    let contract_response = model
        .complete(&contract_prompt(&ctx, &record.questions, &record.answers))
        .map_err(|error| format!("appel modèle contrat échoué: {error}"))?;
    let contract = parse_contract(&contract_response, mission_id)
        .map_err(|error| format!("réponse contrat invalide: {error}"))?;

    let tickets_response = model
        .complete(&tickets_prompt(&ctx, &contract))
        .map_err(|error| format!("appel modèle tickets échoué: {error}"))?;
    let tickets = parse_tickets(&tickets_response, mission_id, &contract)
        .map_err(|error| format!("réponse tickets invalide: {error}"))?;

    let record2 = service
        .close_ask(mission_id, &contract, &tickets)
        .map_err(|error| format!("clôture Ask impossible: {error}"))?;

    let mut out = format!(
        "Mission AIDV {mission_id} — itemize terminé\nObjectif: {}\nRévision: {}\n\nTickets:",
        contract.goal, contract.revision
    );
    for ticket in &record2.tickets {
        let depends_on = if ticket.depends_on.is_empty() {
            "aucune".to_string()
        } else {
            ticket.depends_on.join(", ")
        };
        let criteria = if ticket.criteria_ids.is_empty() {
            "aucun".to_string()
        } else {
            ticket.criteria_ids.join(", ")
        };
        out.push_str(&format!(
            "\n- {}: {}\n  dépend de: {}\n  critères: {}",
            ticket.id, ticket.title, depends_on, criteria
        ));
    }
    out.push_str(&format!("\n\nÉtat: {:?}", record2.state));
    Ok(out)
}

/// `/aidv draft <mission> [demande]` : génère un brouillon hors journal.
///
/// - `Ask` sans contrat : exige au moins une réponse, rédige le contrat
///   (`contract_prompt` → `complete` → `parse_contract`) et l'écrit dans
///   `<store_root>/drafts/<id>.json` (`kind: "contract"`) avec la gate G1 ;
/// - `Itemize` sans tickets : découpe le contrat en tickets
///   (`tickets_prompt` → `complete` → `parse_tickets`) et l'écrit
///   (`kind: "tickets"`) avec la gate G2 ;
/// - états ultérieurs : erreur indiquant l'étape déjà franchie.
pub fn draft_start(
    service: &MissionService,
    store_root: &Path,
    model: &dyn ModelClient,
    mission_id: &str,
    request: &str,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv draft <mission> [demande]".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("identifiant de mission invalide: {error}"))?;

    let record = service
        .load(mission_id)
        .map_err(|error| format!("mission introuvable ou illisible ({mission_id}): {error}"))?;

    match &record.state {
        MissionState::Ask => {
            if record.answers.is_empty() {
                return Err(format!(
                    "réponds d'abord aux questions de la mission {mission_id} : /aidv answer {mission_id} <Q-id> <réponse>"
                ));
            }
            let (ctx, pending_reject) = draft_context(store_root, mission_id, &record, request);
            let response = model
                .complete(&contract_prompt(&ctx, &record.questions, &record.answers))
                .map_err(|error| format!("appel modèle contrat échoué: {error}"))?;
            let contract = parse_contract(&response, mission_id)
                .map_err(|error| format!("réponse contrat invalide: {error}"))?;

            let value = serde_json::json!({"kind": "contract", "contract": contract});
            write_json_atomic(&draft_path(store_root, mission_id), &value)?;
            remove_reject_file(pending_reject);

            let mut out = format!(
                "Mission AIDV {mission_id} — brouillon de contrat (non enregistré)\n"
            );
            out.push_str(&render_contract_body(&contract));
            out.push_str(&format!(
                "GATE Ask→Itemize : /aidv confirm {mission_id} pour enregistrer · /aidv reject {mission_id} <raison> pour réviser"
            ));
            Ok(out)
        }
        MissionState::Itemize => {
            if !record.tickets.is_empty() {
                return Err(format!(
                    "plan déjà enregistré pour la mission {mission_id} : /aidv run {mission_id}"
                ));
            }
            let contract = record.contract.as_ref().ok_or_else(|| {
                format!("mission {mission_id} en phase Itemize sans contrat enregistré")
            })?;
            let (ctx, pending_reject) = draft_context(store_root, mission_id, &record, request);
            let response = model
                .complete(&tickets_prompt(&ctx, contract))
                .map_err(|error| format!("appel modèle tickets échoué: {error}"))?;
            let tickets = parse_tickets(&response, mission_id, contract)
                .map_err(|error| format!("réponse tickets invalide: {error}"))?;

            let value = serde_json::json!({"kind": "tickets", "tickets": tickets});
            write_json_atomic(&draft_path(store_root, mission_id), &value)?;
            remove_reject_file(pending_reject);

            let mut out = render_tickets_body(mission_id, &tickets);
            out.push_str(&format!("GATE Itemize→Do : /aidv confirm {mission_id}"));
            Ok(out)
        }
        MissionState::Do => Err(format!(
            "plan déjà enregistré pour la mission {mission_id} : /aidv run {mission_id}"
        )),
        MissionState::Verified => Err(format!(
            "mission {mission_id} déjà vérifiée : étape franchie (/aidv show {mission_id})"
        )),
        other => Err(format!(
            "étape déjà franchie pour la mission {mission_id} (état {:?}) : /aidv show {mission_id}",
            other
        )),
    }
}

/// `/aidv confirm <mission> [demande]` : enregistre le brouillon au journal.
///
/// - `kind: "contract"` : `record_contract` (Ask → Itemize), supprime le
///   brouillon, prépare immédiatement le brouillon de plan et affiche la gate
///   G2 ;
/// - `kind: "tickets"` : `record_tickets` (Itemize → Do), supprime le
///   brouillon et invite à `/aidv run <id>`.
pub fn confirm_start(
    service: &MissionService,
    store_root: &Path,
    model: &dyn ModelClient,
    mission_id: &str,
    request: &str,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv confirm <mission> [demande]".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("identifiant de mission invalide: {error}"))?;

    let draft = read_draft(store_root, mission_id)?;
    let kind = draft
        .get("kind")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let draft_file = draft_path(store_root, mission_id);
    let reject_file = reject_path(store_root, mission_id);

    match kind {
        "contract" => {
            let contract_value = draft
                .get("contract")
                .ok_or_else(|| format!("brouillon de contrat incomplet pour {mission_id}"))?;
            let contract: Contract = serde_json::from_value(contract_value.clone())
                .map_err(|error| format!("brouillon de contrat invalide: {error}"))?;
            service
                .record_contract(mission_id, &contract)
                .map_err(|error| format!("enregistrement du contrat impossible: {error}"))?;
            let _ = fs::remove_file(&draft_file);
            let _ = fs::remove_file(&reject_file);

            // Enchaîne immédiatement sur le brouillon de plan (Itemize).
            let record = service
                .load(mission_id)
                .map_err(|error| format!("relecture de la mission {mission_id} impossible: {error}"))?;
            let contract_ref = record.contract.as_ref().unwrap_or(&contract);
            let (ctx, pending_reject) = draft_context(store_root, mission_id, &record, request);
            let response = model
                .complete(&tickets_prompt(&ctx, contract_ref))
                .map_err(|error| {
                    format!(
                        "contrat enregistré (phase Itemize) mais appel modèle tickets échoué: {error}"
                    )
                })?;
            let tickets = parse_tickets(&response, mission_id, contract_ref).map_err(|error| {
                format!("contrat enregistré (phase Itemize) mais réponse tickets invalide: {error}")
            })?;
            let value = serde_json::json!({"kind": "tickets", "tickets": tickets});
            write_json_atomic(&draft_file, &value)?;
            remove_reject_file(pending_reject);

            let mut out = String::from("Contrat enregistré (phase Itemize).\n\n");
            out.push_str(&render_tickets_body(mission_id, &tickets));
            out.push_str(&format!(
                "GATE Itemize→Do : /aidv confirm {mission_id} pour démarrer le Do"
            ));
            Ok(out)
        }
        "tickets" => {
            let tickets_value = draft
                .get("tickets")
                .ok_or_else(|| format!("brouillon de plan incomplet pour {mission_id}"))?;
            let tickets: Vec<Ticket> = serde_json::from_value(tickets_value.clone())
                .map_err(|error| format!("brouillon de plan invalide: {error}"))?;
            service
                .record_tickets(mission_id, &tickets)
                .map_err(|error| format!("enregistrement des tickets impossible: {error}"))?;
            let _ = fs::remove_file(&draft_file);
            let _ = fs::remove_file(&reject_file);
            Ok(format!(
                "Plan enregistré (phase Do). Lancer l'exécution : /aidv run {mission_id}"
            ))
        }
        other => Err(format!(
            "type de brouillon inconnu ({other}) pour la mission {mission_id}"
        )),
    }
}

/// `/aidv reject <mission> [raison]` : supprime le brouillon et enregistre la
/// raison de rejet pour que le prochain `/aidv draft` la fournisse au modèle.
pub fn reject_start(store_root: &Path, mission_id: &str, reason: &str) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv reject <mission> [raison]".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("identifiant de mission invalide: {error}"))?;

    let path = draft_path(store_root, mission_id);
    if !path.exists() {
        return Err(format!(
            "aucun brouillon à rejeter pour la mission {mission_id} : /aidv draft {mission_id}"
        ));
    }
    fs::remove_file(&path)
        .map_err(|error| format!("suppression du brouillon impossible: {error}"))?;

    let reason = reason.trim();
    let reject_file = reject_path(store_root, mission_id);
    if reason.is_empty() {
        let _ = fs::remove_file(&reject_file);
        Ok(format!(
            "Brouillon rejeté. Regénérer : /aidv draft {mission_id}"
        ))
    } else {
        write_text_atomic(&reject_file, reason)?;
        Ok(format!(
            "Brouillon rejeté (raison: {reason}). Regénérer : /aidv draft {mission_id}"
        ))
    }
}

/// `/aidv run <mission>` : exécute le Do parallèle par vagues avec `LlmCoder`
/// (modèle de phase Do fourni par l'appelant via `model`).
pub fn run_start(
    service: &MissionService,
    model: &dyn ModelClient,
    mission_id: &str,
    max_attempts: u32,
) -> Result<String, String> {
    let mission_id = mission_id.trim();
    if mission_id.is_empty() {
        return Err("usage: /aidv run <mission>".to_string());
    }
    validate_mission_id(mission_id)
        .map_err(|error| format!("identifiant de mission invalide: {error}"))?;

    let coder = LlmCoder::new(model);
    let outcome = service
        .auto_run_tickets_parallel(mission_id, &coder, max_attempts)
        .map_err(|error| format!("{error}"))?;

    let mut out = format!("Mission AIDV {mission_id} — Do parallèle\n");
    for (index, wave) in outcome.waves.iter().enumerate() {
        out.push_str(&format!(
            "vague {} : acceptés [{}] échecs [{}] bloqués [{}]\n",
            index + 1,
            wave.accepted.join(", "),
            wave.failed.join(", "),
            wave.blocked.join(", ")
        ));
    }
    out.push_str(&format!(
        "SHA final : {}\n",
        outcome.final_sha.as_deref().unwrap_or("-")
    ));
    let decision = if outcome.verified {
        "Verified".to_string()
    } else if let Some(step) = &outcome.next_step {
        format!("{step:?}")
    } else {
        "non vérifiée (tickets non tous acceptés)".to_string()
    };
    out.push_str(&format!("décision : {decision}\n"));
    out.push_str(&outcome.report_text);
    Ok(out)
}