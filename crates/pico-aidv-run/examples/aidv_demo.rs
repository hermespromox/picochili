//! Démonstration exécutable AIDV de bout en bout.
//!
//! Tout se passe dans des répertoires temporaires (dépôt git, worktrees,
//! store) : le dépôt réel de travail n'est jamais touché. Le déroulé couvre :
//! 1. la barrière Itemize (`start_mission`),
//! 2. l'exécution d'un ticket dans sa sandbox (`run_ticket`),
//! 3. la table de décision (`verify_mission`),
//! 4. l'état final de la mission.
//!
//! Code de sortie : 0 si la mission finit `Verified`, 1 sinon (ou en cas
//! d'erreur, avec diagnostic sur stderr).

use std::fs;
use std::path::Path;
use std::process::Command;

use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    Criterion, MissionState, RequiredCheck, Ticket, TicketState,
};
use pico_aidv_run::{CheckRun, MissionService, ServiceConfig};
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;
use tempfile::TempDir;

const MISSION: &str = "DEMO-1";

/// Lance `git` dans `dir` et échoue si la commande ne réussit pas.
fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Demo")
        .env("GIT_AUTHOR_EMAIL", "demo@example.com")
        .env("GIT_COMMITTER_NAME", "Demo")
        .env("GIT_COMMITTER_EMAIL", "demo@example.com")
        .output()
        .map_err(|e| format!("impossible de lancer git {args:?} : {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} a échoué : {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Prépare un petit dépôt git dans `repo` avec un commit initial.
fn init_repo(repo: &Path) -> Result<(), String> {
    git(repo, &["init", "-q", "-b", "main"])?;
    git(repo, &["config", "user.email", "demo@example.com"])?;
    git(repo, &["config", "user.name", "Demo"])?;
    fs::write(repo.join("README.md"), "# démo AIDV\n")
        .map_err(|e| format!("écriture de README.md : {e}"))?;
    git(repo, &["add", "-A"])?;
    git(repo, &["commit", "-q", "-m", "init"])?;
    Ok(())
}

/// Déroule la démonstration complète ; retourne `true` si la mission finit
/// `Verified`.
fn run() -> Result<bool, String> {
    // (1) Trois répertoires temporaires, supprimés automatiquement à la sortie.
    let repo_dir = TempDir::new().map_err(|e| format!("tempdir dépôt : {e}"))?;
    let wt_dir = TempDir::new().map_err(|e| format!("tempdir worktrees : {e}"))?;
    let store_dir = TempDir::new().map_err(|e| format!("tempdir store : {e}"))?;

    let repo = repo_dir.path().to_path_buf();
    let wt_root = wt_dir.path().to_path_buf();
    let store_root = store_dir.path().to_path_buf();

    init_repo(&repo)?;
    println!("Dépôt temporaire initialisé : {}", repo.display());

    // (2) SHA de base = HEAD du dépôt temporaire.
    let git_cfg = GitWriteConfig::default();
    let base = GitWorkspace::new(&repo, git_cfg.clone())
        .head_sha()
        .map_err(|e| format!("lecture du HEAD : {e}"))?;
    println!("SHA de base : {base}");

    // (3) Contrat (1 critère AC-01, 1 contrôle obligatoire « tests ») et ticket T01.
    let contract = new_contract(
        MISSION,
        "Démontrer un cycle AIDV complet de bout en bout",
        vec![],
        vec!["aucune modification hors du worktree temporaire".into()],
        vec![],
        vec![Criterion {
            id: "AC-01".into(),
            text: "README.md est présent dans le worktree".into(),
        }],
        vec![RequiredCheck {
            id: "tests".into(),
            description: "vérifie la présence de README.md".into(),
            command: None,
        }],
    )
    .map_err(|e| format!("contrat invalide : {e}"))?;

    let tickets = vec![Ticket {
        id: "T01".into(),
        mission_id: MISSION.into(),
        title: "Vérifier la présence de README.md".into(),
        external_ref: None,
        depends_on: vec![],
        criteria_ids: vec!["AC-01".into()],
        state: TicketState::Planned,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }];

    // (4) Ouverture du service et démarrage de la mission (barrière Itemize).
    let config = ServiceConfig {
        repo_root: repo.clone(),
        worktree_root: wt_root.clone(),
        git: git_cfg.clone(),
        sandbox: SandboxConfig {
            timeout_secs: 20,
            max_output_bytes: 4096,
        },
    };
    let service = MissionService::open(&store_root, config)
        .map_err(|e| format!("ouverture du service : {e}"))?;

    let record = service
        .start_mission(MISSION, "demo/repo", "demo", &base, &contract, &tickets)
        .map_err(|e| format!("start_mission : {e}"))?;
    println!(
        "1. Barrière Itemize franchie : état = {:?}, révision du contrat = {}, tickets = {}",
        record.state,
        record.contract.as_ref().map(|c| c.revision).unwrap_or(0),
        record.tickets.len()
    );

    // (5) Exécution du ticket T01 dans un worktree isolé sous sandbox bwrap.
    let wt_path = wt_root.join("T01");
    let checks = vec![CheckRun {
        check_id: "tests".into(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "test -f README.md".into(),
        ],
        env: vec![],
        criteria_ids: vec!["AC-01".into()],
    }];
    let outcome = service
        .run_ticket(MISSION, "T01", "aidv-t01", &wt_path, &base, &checks)
        .map_err(|e| format!("run_ticket : {e}"))?;
    println!(
        "2. Ticket T01 exécuté dans la sandbox : état = {:?}, passed = {}, blocked = {}, preuves = {:?}",
        outcome.ticket_state, outcome.passed, outcome.blocked, outcome.evidence_ids
    );

    // (6) Vérification : SHA candidat relu depuis l'enregistrement persisté.
    let record = service
        .load(MISSION)
        .map_err(|e| format!("rechargement de la mission : {e}"))?;
    let candidate_sha = record
        .tickets
        .first()
        .and_then(|t| t.candidate_sha.clone())
        .or_else(|| record.evidences.last().map(|ev| ev.sha.clone()))
        .ok_or_else(|| "aucun SHA candidat ni preuve dans l'enregistrement".to_string())?;

    let (evaluation, next_step) = service
        .verify_mission(MISSION, &candidate_sha)
        .map_err(|e| format!("verify_mission : {e}"))?;
    println!(
        "3. Décision : {:?} — critères couverts = {:?}, critères non couverts = {:?}, contrôles manquants = {:?}, contrôles en échec = {:?}",
        next_step,
        evaluation.criteria_covered,
        evaluation.criteria_uncovered,
        evaluation.missing_checks,
        evaluation.failed_checks
    );

    // (7) État final.
    let final_record = service
        .load(MISSION)
        .map_err(|e| format!("rechargement final : {e}"))?;
    println!("4. État final : {:?}", final_record.state);

    Ok(final_record.state == MissionState::Verified)
}

fn main() {
    match run() {
        Ok(true) => std::process::exit(0),
        Ok(false) => {
            eprintln!("La mission ne s'est pas terminée en état Verified");
            std::process::exit(1);
        }
        Err(err) => {
            eprintln!("Erreur AIDV : {err}");
            std::process::exit(1);
        }
    }
}