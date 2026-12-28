//! Test d'intégration de bout en bout : une mission réelle est créée,
//! exécutée et vérifiée par `pico_aidv_run::MissionService`, puis relue par
//! les commandes CLI `picochili aidv` (list / show / tickets / verify) sur le
//! même store. C'est la preuve que la CLI lit les missions produites par
//! l'orchestration et non seulement des fixtures.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    Criterion, Decision, RequiredCheck, Ticket, TicketState,
};
use pico_aidv::verify::NextStep;
use pico_aidv_run::{CheckRun, MissionService, ServiceConfig};
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;
use picochili::aidv_cli::execute_aidv;
use picochili::cli::AidvCommand;
use tempfile::TempDir;

const MISSION_ID: &str = "E2E-1";
const TICKET_ID: &str = "T01";

/// Repo git temporaire + racine de worktrees + store de missions, tous isolés.
struct Fixture {
    _repo: TempDir,
    _wt: TempDir,
    _store: TempDir,
    worktree_root: PathBuf,
    store_root: PathBuf,
    base: String,
    config: ServiceConfig,
}

impl Fixture {
    fn open(&self) -> MissionService {
        MissionService::open(&self.store_root, self.config.clone()).expect("open service")
    }

    fn worktree(&self, name: &str) -> PathBuf {
        self.worktree_root.join(name)
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .expect("lancer git");
    assert!(status.success(), "git {args:?} a échoué");
}

fn fixture() -> Fixture {
    let repo = TempDir::new().unwrap();
    let wt = TempDir::new().unwrap();
    let store = TempDir::new().unwrap();

    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["config", "user.email", "test@example.com"]);
    git(repo.path(), &["config", "user.name", "Test"]);
    fs::write(repo.path().join("README.md"), "# dépôt de test e2e\n").unwrap();
    git(repo.path(), &["add", "README.md"]);
    git(repo.path(), &["commit", "-q", "-m", "commit initial"]);

    let git_cfg = GitWriteConfig::default();
    let base = GitWorkspace::new(repo.path(), git_cfg.clone())
        .head_sha()
        .expect("SHA de base");

    let config = ServiceConfig {
        repo_root: repo.path().to_path_buf(),
        worktree_root: wt.path().to_path_buf(),
        git: git_cfg,
        sandbox: SandboxConfig {
            timeout_secs: 20,
            max_output_bytes: 4096,
        },
    };

    Fixture {
        worktree_root: wt.path().to_path_buf(),
        store_root: store.path().to_path_buf(),
        base,
        config,
        _repo: repo,
        _wt: wt,
        _store: store,
    }
}

/// Contrat v1 : un critère AC-01 et un contrôle obligatoire `tests`.
fn contract() -> pico_aidv::model::Contract {
    new_contract(
        MISSION_ID,
        "Objectif de test e2e CLI + orchestration",
        vec![Decision {
            id: "D1".to_string(),
            text: "décision de test".to_string(),
        }],
        vec![],
        vec![],
        vec![Criterion {
            id: "AC-01".to_string(),
            text: "critère 1".to_string(),
        }],
        vec![RequiredCheck {
            id: "tests".to_string(),
            description: "contrôle tests".to_string(),
            command: None,
        }],
    )
    .expect("contrat valide")
}

/// Ticket T01 à l'état Planned couvrant AC-01.
fn ticket() -> Ticket {
    Ticket {
        id: TICKET_ID.to_string(),
        mission_id: MISSION_ID.to_string(),
        title: "Travail T01".to_string(),
        external_ref: None,
        depends_on: vec![],
        criteria_ids: vec!["AC-01".to_string()],
        state: TicketState::Planned,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }
}

/// Contrôle exécutable : vérifie que README.md existe dans le worktree.
fn check(check_id: &str) -> CheckRun {
    CheckRun {
        check_id: check_id.to_string(),
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "test -f README.md".into(),
        ],
        env: vec![],
        criteria_ids: vec!["AC-01".into()],
    }
}

#[test]
fn mission_orchestree_puis_relue_par_la_cli_sur_le_meme_store() {
    let fx = fixture();

    // (2) Orchestration : démarrage, exécution du ticket, vérification.
    let svc = fx.open();
    let c = contract();
    let t = ticket();
    let started = svc
        .start_mission(MISSION_ID, "owner/repo", "owner", &fx.base, &c, &[t])
        .expect("start_mission");
    assert_eq!(started.contract.as_ref().unwrap().revision, 1);

    let wt = fx.worktree("aidv-t01");
    let outcome = svc
        .run_ticket(
            MISSION_ID,
            TICKET_ID,
            "aidv/E2E-1/T01",
            &wt,
            &fx.base,
            &[check("tests")],
        )
        .expect("run_ticket");
    assert!(outcome.passed, "le contrôle tests doit passer");
    assert_eq!(outcome.ticket_state, TicketState::Accepted);

    // SHA candidat lu depuis le record persisté, pas recalculé à la main.
    let revealed = svc.load(MISSION_ID).expect("load mission");
    let candidate_sha = revealed
        .tickets
        .iter()
        .find(|ticket| ticket.id == TICKET_ID)
        .and_then(|ticket| ticket.candidate_sha.clone())
        .expect("candidate_sha du ticket T01");
    assert!(!candidate_sha.is_empty());

    // (3) Vérification par le moteur : décision Verified et état persisté.
    let (evaluation, next) = svc
        .verify_mission(MISSION_ID, &candidate_sha)
        .expect("verify_mission");
    assert_eq!(next, NextStep::Verified, "décision attendue Verified");
    assert_eq!(evaluation.criteria_covered, vec!["AC-01".to_string()]);
    assert!(evaluation.failed_checks.is_empty());

    // (4) La CLI lit le même store, dans une instance service indépendante
    // (aucun état en mémoire partagé).
    drop(svc);
    let store_dir = fx.store_root.as_path();

    // list → code 0, contient l'identifiant de mission.
    let list = execute_aidv(&AidvCommand::List, Some(store_dir));
    assert_eq!(list.exit_code, 0, "list: {}", list.stderr);
    assert!(list.stderr.is_empty(), "{}", list.stderr);
    assert!(
        list.stdout.lines().any(|line| line == MISSION_ID),
        "sortie list: {}",
        list.stdout
    );

    // show E2E-1 → code 0, montre l'état Verified.
    let show = execute_aidv(
        &AidvCommand::Show {
            mission_id: MISSION_ID.to_string(),
        },
        Some(store_dir),
    );
    assert_eq!(show.exit_code, 0, "show: {}", show.stderr);
    assert!(show.stderr.is_empty(), "{}", show.stderr);
    assert!(
        show.stdout.contains(MISSION_ID),
        "sortie show: {}",
        show.stdout
    );
    assert!(
        show.stdout.contains("Verified"),
        "sortie show: {}",
        show.stdout
    );

    // tickets E2E-1 → code 0, contient le ticket T01 accepté.
    let tickets = execute_aidv(
        &AidvCommand::Tickets {
            mission_id: MISSION_ID.to_string(),
        },
        Some(store_dir),
    );
    assert_eq!(tickets.exit_code, 0, "tickets: {}", tickets.stderr);
    assert!(tickets.stderr.is_empty(), "{}", tickets.stderr);
    assert!(
        tickets.stdout.contains(TICKET_ID),
        "sortie tickets: {}",
        tickets.stdout
    );
    assert!(
        tickets.stdout.contains("Accepted"),
        "sortie tickets: {}",
        tickets.stdout
    );
    assert!(
        tickets.stdout.contains("AC-01"),
        "sortie tickets: {}",
        tickets.stdout
    );

    // verify E2E-1 <sha réel> → code 0 et décision Verified.
    let verify_ok = execute_aidv(
        &AidvCommand::Verify {
            mission_id: MISSION_ID.to_string(),
            sha: candidate_sha.clone(),
        },
        Some(store_dir),
    );
    assert_eq!(verify_ok.exit_code, 0, "verify: {}", verify_ok.stderr);
    assert!(verify_ok.stderr.is_empty(), "{}", verify_ok.stderr);
    assert!(
        verify_ok.stdout.contains("decision: Verified"),
        "sortie verify: {}",
        verify_ok.stdout
    );
    assert!(
        verify_ok.stdout.contains("criteria_covered: AC-01"),
        "sortie verify: {}",
        verify_ok.stdout
    );

    // verify E2E-1 deadbeefdeadbeef → code non nul, décision non Verified.
    let verify_ko = execute_aidv(
        &AidvCommand::Verify {
            mission_id: MISSION_ID.to_string(),
            sha: "deadbeefdeadbeef".to_string(),
        },
        Some(store_dir),
    );
    assert_ne!(verify_ko.exit_code, 0);
    assert!(
        !verify_ko.stdout.contains("Verified"),
        "sortie verify: {}",
        verify_ko.stdout
    );

    // report E2E-1 → code 0, rapport texte non vide sur la mission vérifiée.
    let report = execute_aidv(
        &AidvCommand::Report {
            mission_id: MISSION_ID.to_string(),
            sha: None,
        },
        Some(store_dir),
    );
    assert_eq!(report.exit_code, 0, "report: {}", report.stderr);
    assert!(report.stderr.is_empty(), "{}", report.stderr);
    assert!(!report.stdout.trim().is_empty(), "rapport vide");
    assert!(
        report.stdout.contains(MISSION_ID),
        "sortie report: {}",
        report.stdout
    );
    assert!(
        report.stdout.contains(TICKET_ID),
        "sortie report: {}",
        report.stdout
    );
    assert!(
        report.stdout.contains("Décision: Verified"),
        "sortie report: {}",
        report.stdout
    );
}