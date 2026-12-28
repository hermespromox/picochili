//! Consultation des missions AIDV (`picochili aidv ...`) : `list`, `show`,
//! `tickets`, `verify` et `report` (lecture seule), plus `chat` (un tour de
//! conversation AIDV naturelle via `aidv_chat_cli::run_aidv_chat`).
//!
//! Ce module lit le journal des missions (`pico-store::missions`) et rejoue
//! les preuves avec le moteur `pico-aidv` (`evaluate_mission` + `decide`).
//! Aucune commande de consultation n'écrit dans le journal et aucune ne
//! déclenche de transition d'état : `verify` constate une décision, il ne
//! l'applique pas. Seul `chat` fait avancer la mission courante (questions,
//! brouillons, exécution) en résolvant la configuration courante.
//!
//! Codes de sortie :
//! - `0` succès (et décision `Verified` pour `verify`) ;
//! - `2` usage (identifiant de mission invalide, message vide, config
//!   illisible) ;
//! - `3` (`ExitCode::Policy`) décision de vérification différente de
//!   `Verified`, ou vérification impossible faute de contrat ;
//! - `6` (`ExitCode::StorageRecovery`) store/journal illisible, mission
//!   introuvable ou échec de la conversation `chat`.
//!
//! `run_aidv_command` retourne directement le code `i32`, ce qui permet aux
//! tests de l'appeler sans passer par le binaire.

use std::path::{Path, PathBuf};

use pico_aidv::model::MissionRecord;
use pico_aidv::model::Ticket;
use pico_aidv::verify::{decide, evaluate_mission, Evaluation, NextStep};
use pico_store::missions::{validate_mission_id, MissionStore};
use pico_store::StoreError;

use crate::cli::AidvCommand;
use crate::exit::ExitCode;

/// Résultat textuel d'une sous-commande `aidv` (sortie + code de sortie).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AidvOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Répertoire racine par défaut du store des missions : `<data_dir>/aidv`.
///
/// Reprend la convention de `paths` : configuration par défaut si elle est
/// lisible, sinon `paths::default_data_dir()` (surchargeable via
/// `PICOCHILI_DATA_DIR`).
pub fn default_store_dir() -> PathBuf {
    let config_path = crate::paths::resolve_config_path(None);
    let data_dir = if config_path.exists() {
        match crate::config::Config::load(&config_path) {
            Ok(config) => config.data_dir,
            Err(_) => crate::paths::default_data_dir(),
        }
    } else {
        crate::paths::default_data_dir()
    };
    data_dir.join("aidv")
}

/// Exécute une sous-commande `aidv` et retourne ses sorties et son code de
/// sortie, sans écrire sur stdout/stderr (utilisable directement en test).
pub fn execute_aidv(command: &AidvCommand, store_dir: Option<&Path>) -> AidvOutcome {
    let default_dir;
    let dir = match store_dir {
        Some(dir) => dir,
        None => {
            default_dir = default_store_dir();
            &default_dir
        }
    };
    match command {
        AidvCommand::List => list(dir),
        AidvCommand::Show { mission_id } => show(dir, mission_id),
        AidvCommand::Tickets { mission_id } => tickets(dir, mission_id),
        AidvCommand::Verify { mission_id, sha } => verify(dir, mission_id, sha),
        AidvCommand::Report { mission_id, sha } => report(dir, mission_id, sha.as_deref()),
        AidvCommand::Chat { text } => execute_aidv_chat(&text.join(" ")),
    }
}

/// Un tour de conversation AIDV naturelle (`picochili aidv chat <texte>`) :
/// résout la configuration et les chemins courants (comme les autres
/// commandes CLI : `resolve_config_path`, `Config::load`,
/// `RuntimePaths::from_config`), puis délègue à
/// `aidv_chat_cli::run_aidv_chat`.
///
/// Le message vide ou une config illisible renvoient le code usage `2` ; un
/// échec de conversation (modèle, dépôt, store) le code storage `6`.
pub fn execute_aidv_chat(text: &str) -> AidvOutcome {
    let text = text.trim();
    if text.is_empty() {
        return failure(
            ExitCode::UsageConfig,
            "aidv: message vide (usage: picochili aidv chat <texte>)",
        );
    }
    let config_path = crate::paths::resolve_config_path(None);
    let config = match crate::config::Config::load(&config_path) {
        Ok(config) => config,
        Err(error) => return failure(ExitCode::UsageConfig, format!("aidv: {error}")),
    };
    let paths = crate::paths::RuntimePaths::from_config(&config);
    let data_dir = config.data_dir.clone();
    match crate::aidv_chat_cli::run_aidv_chat(&config, &paths, &data_dir, text) {
        Ok(reply) => ok_outcome(reply),
        Err(message) => failure(ExitCode::StorageRecovery, format!("aidv: {message}")),
    }
}

/// Exécute une sous-commande `aidv`, imprime ses sorties et retourne le code
/// de sortie du processus.
pub fn run_aidv_command(command: &AidvCommand, store_dir: Option<&Path>) -> i32 {
    let outcome = execute_aidv(command, store_dir);
    if !outcome.stdout.is_empty() {
        println!("{}", outcome.stdout);
    }
    if !outcome.stderr.is_empty() {
        eprintln!("{}", outcome.stderr);
    }
    outcome.exit_code
}

fn ok_outcome(stdout: String) -> AidvOutcome {
    AidvOutcome {
        exit_code: ExitCode::Ok.as_i32(),
        stdout,
        stderr: String::new(),
    }
}

fn failure(exit: ExitCode, message: impl Into<String>) -> AidvOutcome {
    AidvOutcome {
        exit_code: exit.as_i32(),
        stdout: String::new(),
        stderr: message.into(),
    }
}

fn store_failure(error: StoreError) -> AidvOutcome {
    match error {
        StoreError::InvalidInput(message) => {
            failure(ExitCode::UsageConfig, format!("aidv: {message}"))
        }
        other => failure(ExitCode::StorageRecovery, format!("aidv: {other}")),
    }
}

/// Ouvre le store uniquement s'il existe déjà (répertoire `missions` présent),
/// sans créer de répertoires : les commandes `aidv` restent en lecture seule.
fn open_existing_store(store_dir: &Path) -> Result<Option<MissionStore>, StoreError> {
    if !store_dir.join("missions").is_dir() {
        return Ok(None);
    }
    MissionStore::open(store_dir).map(Some)
}

fn mission_not_found(mission_id: &str) -> AidvOutcome {
    failure(
        ExitCode::StorageRecovery,
        format!("aidv: mission introuvable: {mission_id}"),
    )
}

/// Charge et rejoue une mission. Mission inexistante, identifiant invalide ou
/// journal corrompu produisent un message clair (jamais de panic).
fn load_mission(store_dir: &Path, mission_id: &str) -> Result<MissionRecord, AidvOutcome> {
    if let Err(error) = validate_mission_id(mission_id) {
        return Err(store_failure(error));
    }
    let store = match open_existing_store(store_dir) {
        Ok(Some(store)) => store,
        Ok(None) => return Err(mission_not_found(mission_id)),
        Err(error) => return Err(store_failure(error)),
    };
    let path = match store.mission_path(mission_id) {
        Ok(path) => path,
        Err(error) => return Err(store_failure(error)),
    };
    if !path.is_file() {
        return Err(mission_not_found(mission_id));
    }
    store.replay(mission_id).map_err(|error| {
        failure(
            ExitCode::StorageRecovery,
            format!("aidv: journal illisible pour la mission {mission_id}: {error}"),
        )
    })
}

fn list(store_dir: &Path) -> AidvOutcome {
    let store = match open_existing_store(store_dir) {
        Ok(Some(store)) => store,
        Ok(None) => return ok_outcome(format_list(&[])),
        Err(error) => return store_failure(error),
    };
    match store.list_missions() {
        Ok(missions) => ok_outcome(format_list(&missions)),
        Err(error) => store_failure(error),
    }
}

/// Une ligne par mission, ou « aucune mission » si le store est vide.
fn format_list(missions: &[String]) -> String {
    if missions.is_empty() {
        "aucune mission".to_string()
    } else {
        missions.join("\n")
    }
}

fn show(store_dir: &Path, mission_id: &str) -> AidvOutcome {
    match load_mission(store_dir, mission_id) {
        Ok(record) => ok_outcome(format_show(&record)),
        Err(outcome) => outcome,
    }
}

/// Résumé lisible d'une mission rejouée.
fn format_show(record: &MissionRecord) -> String {
    let revision = match &record.contract {
        Some(contract) => contract.revision.to_string(),
        None => "aucune".to_string(),
    };
    [
        format!("id: {}", record.id),
        format!("état: {:?}", record.state),
        format!("phase: {:?}", record.state.phase()),
        format!("révision contrat: {revision}"),
        format!("tickets: {}", record.tickets.len()),
        format!("preuves: {}", record.evidences.len()),
    ]
    .join("\n")
}

fn tickets(store_dir: &Path, mission_id: &str) -> AidvOutcome {
    match load_mission(store_dir, mission_id) {
        Ok(record) => ok_outcome(format_tickets(&record.tickets)),
        Err(outcome) => outcome,
    }
}

/// Un bloc par ticket (id, état, dépendances, critères, tentative).
fn format_tickets(tickets: &[Ticket]) -> String {
    if tickets.is_empty() {
        return "aucun ticket".to_string();
    }
    tickets
        .iter()
        .map(format_ticket)
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_ticket(ticket: &Ticket) -> String {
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
    format!(
        "ticket: {}\n  état: {:?}\n  dépendances: {}\n  critères: {}\n  tentative: {}",
        ticket.id, ticket.state, depends_on, criteria, ticket.attempt
    )
}

/// Rapport texte déterministe d'une mission (lecture seule) : construit par
/// `pico_aidv_run::report::build_report` puis rendu par `render_text`.
fn report(store_dir: &Path, mission_id: &str, sha: Option<&str>) -> AidvOutcome {
    let record = match load_mission(store_dir, mission_id) {
        Ok(record) => record,
        Err(outcome) => return outcome,
    };
    let mission_report = pico_aidv_run::report::build_report(&record, sha);
    ok_outcome(pico_aidv_run::report::render_text(&mission_report))
}

fn verify(store_dir: &Path, mission_id: &str, sha: &str) -> AidvOutcome {
    let record = match load_mission(store_dir, mission_id) {
        Ok(record) => record,
        Err(outcome) => return outcome,
    };
    let contract = match &record.contract {
        Some(contract) => contract,
        None => {
            return failure(
                ExitCode::Policy,
                format!("aidv: la mission {mission_id} n'a pas de contrat: vérification impossible"),
            )
        }
    };
    let evaluation = evaluate_mission(contract, &record.evidences, sha);
    let decision = decide(&evaluation);
    let stdout = format_verify(&evaluation, &decision);
    if decision == NextStep::Verified {
        ok_outcome(stdout)
    } else {
        // Décision non concluante : rapport sur stdout, code distinct de 0.
        AidvOutcome {
            exit_code: ExitCode::Policy.as_i32(),
            stdout,
            stderr: String::new(),
        }
    }
}

fn format_list_items(items: &[String]) -> String {
    if items.is_empty() {
        "aucun".to_string()
    } else {
        items.join(", ")
    }
}

fn format_decision(decision: &NextStep) -> String {
    match decision {
        NextStep::Verified => "Verified".to_string(),
        NextStep::ReturnToDo { reason } => format!("ReturnToDo (raison: {reason})"),
        NextStep::ReturnToItemize { reason } => format!("ReturnToItemize (raison: {reason})"),
        NextStep::ReturnToAsk { reason } => format!("ReturnToAsk (raison: {reason})"),
        NextStep::Blocked { reason } => format!("Blocked (raison: {reason})"),
    }
}

/// Rapport de vérification : listes d'évaluation puis décision déterministe.
/// Le mot `Verified` n'apparaît que lorsque la décision est `Verified`.
fn format_verify(evaluation: &Evaluation, decision: &NextStep) -> String {
    [
        format!("candidat: {}", evaluation.candidate_sha),
        format!("révision contrat: {}", evaluation.contract_revision),
        format!(
            "criteria_covered: {}",
            format_list_items(&evaluation.criteria_covered)
        ),
        format!(
            "criteria_uncovered: {}",
            format_list_items(&evaluation.criteria_uncovered)
        ),
        format!(
            "failed_checks: {}",
            format_list_items(&evaluation.failed_checks)
        ),
        format!(
            "missing_checks: {}",
            format_list_items(&evaluation.missing_checks)
        ),
        format!(
            "not_run_checks: {}",
            format_list_items(&evaluation.not_run_checks)
        ),
        format!("decision: {}", format_decision(decision)),
    ]
    .join("\n")
}