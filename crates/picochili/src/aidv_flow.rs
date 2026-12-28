//! Flux AIDV branché sur Telegram : `/feature`, `/aidv answer` et `/aidv go`.
//!
//! Le modèle réel passe par `ReadOnlyTurnRunner` (sync) via l'adaptateur
//! [`TurnRunnerModel`] qui implémente `pico_aidv_run::auto::ModelClient`.
//! Ce module ne lance jamais de ticket : il s'arrête après la clôture de
//! l'Ask (`close_ask` → phase `Do`).

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use pico_aidv::model::{AskAnswer, MissionState};
use pico_aidv_run::auto::ModelClient;
use pico_aidv_run::draft::{
    ask_questions_prompt, contract_prompt, parse_contract, parse_questions, parse_tickets,
    tickets_prompt, DraftContext,
};
use pico_aidv_run::{MissionService, ServiceConfig};
use pico_store::missions::validate_mission_id;
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;

use crate::turn_runner::ReadOnlyTurnRunner;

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