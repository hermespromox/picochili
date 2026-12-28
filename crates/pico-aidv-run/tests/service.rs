//! Tests d'intégration de la façade d'orchestration AIDV : démarrage
//! (barrière Itemize), exécution de ticket en worktree isolé, vérification
//! (table de décision) et reprise par rejeu du journal.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use pico_aidv::contract::new_contract;
use pico_aidv::graph::GraphError;
use pico_aidv::model::{
    CheckResult, Contract, Criterion, MissionMode, MissionPhase, MissionState, RequiredCheck,
    Ticket, TicketState,
};
use pico_aidv::verify::NextStep;
use pico_aidv_run::{CheckRun, MissionService, ServiceConfig, ServiceError, TicketRunOutcome};
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;
use tempfile::TempDir;

const M: &str = "M17";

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
    fs::write(repo.path().join("README.md"), "# dépôt de test\n").unwrap();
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

fn contract_with_checks(mission_id: &str, checks: &[&str]) -> Contract {
    new_contract(
        mission_id,
        "Objectif de test",
        vec![],
        vec!["hors périmètre".into()],
        vec![],
        vec![Criterion {
            id: "AC-01".into(),
            text: "critère 1".into(),
        }],
        checks
            .iter()
            .map(|id| RequiredCheck {
                id: (*id).to_string(),
                description: format!("contrôle {id}"),
                command: None,
            })
            .collect(),
    )
    .unwrap()
}

fn contract_with_two_criteria(mission_id: &str) -> Contract {
    new_contract(
        mission_id,
        "Objectif de test",
        vec![],
        vec![],
        vec![],
        vec![
            Criterion {
                id: "AC-01".into(),
                text: "critère 1".into(),
            },
            Criterion {
                id: "AC-02".into(),
                text: "critère 2".into(),
            },
        ],
        vec![RequiredCheck {
            id: "tests".into(),
            description: "contrôle tests".into(),
            command: None,
        }],
    )
    .unwrap()
}

fn ticket(mission_id: &str, id: &str, state: TicketState, criteria: &[&str]) -> Ticket {
    Ticket {
        id: id.to_string(),
        mission_id: mission_id.to_string(),
        title: format!("Travail {id}"),
        external_ref: None,
        depends_on: vec![],
        criteria_ids: criteria.iter().map(|c| c.to_string()).collect(),
        state,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }
}

fn check(check_id: &str, script: &str) -> CheckRun {
    CheckRun {
        check_id: check_id.to_string(),
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: vec![],
        criteria_ids: vec!["AC-01".into()],
    }
}

fn start_default(fx: &Fixture, svc: &MissionService) -> Contract {
    let c = contract_with_checks(M, &["tests"]);
    let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);
    svc.start_mission(M, "owner/repo", "owner", &fx.base, &c, &[t])
        .expect("start_mission");
    c
}

fn worktree_sha(path: &Path) -> String {
    GitWorkspace::new(path, GitWriteConfig::default())
        .head_sha()
        .expect("head_sha du worktree")
}

#[test]
fn start_mission_nominal() {
    let fx = fixture();
    let svc = fx.open();
    let rec = svc
        .start_mission(
            M,
            "owner/repo",
            "owner",
            &fx.base,
            &contract_with_checks(M, &["tests"]),
            &[ticket(M, "T01", TicketState::Planned, &["AC-01"])],
        )
        .expect("start_mission doit réussir");

    assert_eq!(rec.state, MissionState::Do);
    assert_eq!(rec.mode, MissionMode::Aidv);
    assert_eq!(rec.base_sha, fx.base);
    assert_eq!(rec.contract.as_ref().unwrap().revision, 1);
    assert_eq!(rec.tickets.len(), 1);
    assert_eq!(rec.tickets[0].id, "T01");
    assert_eq!(rec.tickets[0].state, TicketState::Planned);
    assert_eq!(rec.last_sequence, 5);
}

#[test]
fn run_ticket_accepte_si_le_controle_passe() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T01");

    let outcome = svc
        .run_ticket(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f README.md")],
        )
        .expect("run_ticket");

    assert!(outcome.passed);
    assert!(!outcome.blocked);
    assert_eq!(outcome.ticket_state, TicketState::Accepted);
    assert_eq!(outcome.evidence_ids.len(), 1);
    assert!(wt.is_dir(), "le worktree doit exister sur disque");

    let rec = svc.load(M).unwrap();
    let t = &rec.tickets[0];
    assert_eq!(t.state, TicketState::Accepted);
    assert_eq!(t.attempt, 1);
    assert_eq!(t.worktree.as_deref(), Some(wt.to_str().unwrap()));
    let sha = worktree_sha(&wt);
    assert_eq!(t.candidate_sha.as_deref(), Some(sha.as_str()));

    assert_eq!(rec.evidences.len(), 1);
    let ev = &rec.evidences[0];
    assert_eq!(ev.id, outcome.evidence_ids[0]);
    assert_eq!(ev.mission_id, M);
    assert_eq!(ev.ticket_id.as_deref(), Some("T01"));
    assert_eq!(ev.contract_revision, 1);
    assert_eq!(ev.sha, sha);
    assert_eq!(ev.check_id, "tests");
    assert_eq!(ev.criteria_ids, vec!["AC-01".to_string()]);
    assert_eq!(ev.result, CheckResult::Passed);
    assert_eq!(ev.artifact_ref, format!("log://{}", ev.id));
    assert!(ev.timestamp.starts_with("unix:"));
}

#[test]
fn verify_mission_verifie_et_persiste() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T01");
    svc.run_ticket(
        M,
        "T01",
        "aidv/M17/T01",
        &wt,
        &fx.base,
        &[check("tests", "test -f README.md")],
    )
    .unwrap();
    let sha = worktree_sha(&wt);

    let (evaluation, next) = svc.verify_mission(M, &sha).expect("verify_mission");
    assert_eq!(next, NextStep::Verified);
    assert_eq!(evaluation.criteria_covered, vec!["AC-01".to_string()]);
    assert!(evaluation.criteria_uncovered.is_empty());
    assert!(evaluation.failed_checks.is_empty());
    assert!(evaluation.missing_checks.is_empty());

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Verified);
    // Rejeu/persistance : un rechargement complet donne le même enregistrement.
    let rec2 = svc.store().replay(M).unwrap();
    assert_eq!(rec, rec2);
}

#[test]
fn echec_controle_retourne_en_do_et_ticket_relancable() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);

    let wt1 = fx.worktree("T01");
    let outcome1: TicketRunOutcome = svc
        .run_ticket(
            M,
            "T01",
            "aidv/M17/T01",
            &wt1,
            &fx.base,
            &[check("tests", "exit 3")],
        )
        .unwrap();
    assert!(!outcome1.passed);
    assert!(!outcome1.blocked);
    assert_eq!(outcome1.ticket_state, TicketState::Ready);

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.tickets[0].attempt, 1);
    assert_eq!(rec.tickets[0].state, TicketState::Ready);
    assert_eq!(rec.evidences.len(), 1);
    assert_eq!(
        rec.evidences[0].result,
        CheckResult::Failed {
            expected: "exit 0".into(),
            observed: "exit Some(3)".into(),
        }
    );

    let sha = worktree_sha(&wt1);
    let (_, next) = svc.verify_mission(M, &sha).unwrap();
    assert!(matches!(next, NextStep::ReturnToDo { .. }));
    assert_eq!(svc.load(M).unwrap().state, MissionState::Do);

    // Relance du ticket : nouvel attempt, nouveau worktree.
    let wt2 = fx.worktree("T01-b");
    let outcome2 = svc
        .run_ticket(
            M,
            "T01",
            "aidv/M17/T01b",
            &wt2,
            &fx.base,
            &[check("tests", "test -f README.md")],
        )
        .unwrap();
    assert!(outcome2.passed);
    assert_eq!(outcome2.ticket_state, TicketState::Accepted);

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.tickets[0].attempt, 2);
    assert_eq!(rec.tickets[0].state, TicketState::Accepted);
    assert_eq!(rec.evidences.len(), 2);
}

#[test]
fn controle_obligatoire_manquant_bloque_la_mission() {
    let fx = fixture();
    let svc = fx.open();
    let c = contract_with_checks(M, &["tests", "lint"]);
    let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);
    svc.start_mission(M, "owner/repo", "owner", &fx.base, &c, &[t])
        .unwrap();

    let wt = fx.worktree("T01");
    let outcome = svc
        .run_ticket(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f README.md")],
        )
        .unwrap();
    assert!(outcome.passed);
    assert_eq!(outcome.ticket_state, TicketState::Accepted);
    let sha = worktree_sha(&wt);

    let (evaluation, next) = svc.verify_mission(M, &sha).unwrap();
    assert_eq!(evaluation.missing_checks, vec!["lint".to_string()]);
    match &next {
        NextStep::Blocked { reason } => assert!(!reason.is_empty()),
        other => panic!("attendu Blocked, trouvé {other:?}"),
    }
    match svc.load(M).unwrap().state {
        MissionState::Blocked { phase, reason } => {
            assert_eq!(phase, MissionPhase::Verify);
            assert!(!reason.is_empty());
        }
        other => panic!("état attendu Blocked(Verify), trouvé {other:?}"),
    }
}

#[test]
fn barriere_itemize_refuse_un_critere_non_couvert_sans_ecrire() {
    let fx = fixture();
    let svc = fx.open();
    let c = contract_with_two_criteria(M);
    let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);

    let err = svc
        .start_mission(M, "owner/repo", "owner", &fx.base, &c, &[t])
        .expect_err("doit échouer avant écriture");
    assert!(
        matches!(err, ServiceError::Graph(GraphError::UncoveredCriteria(ref ids)) if ids == &vec!["AC-02".to_string()]),
        "erreur inattendue: {err:?}"
    );
    assert!(svc.store().load(M).unwrap().is_empty());
}

#[test]
fn start_mission_refuse_un_contrat_d_une_autre_mission() {
    let fx = fixture();
    let svc = fx.open();
    let c = contract_with_checks("M99", &["tests"]);
    let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);

    let err = svc
        .start_mission(M, "owner/repo", "owner", &fx.base, &c, &[t])
        .expect_err("doit échouer");
    assert!(matches!(err, ServiceError::Protocol(_)), "erreur inattendue: {err:?}");
    assert!(svc.store().load(M).unwrap().is_empty());
}

#[test]
fn run_ticket_mission_inexistante_erreur_store() {
    let fx = fixture();
    let svc = fx.open();
    let wt = fx.worktree("T01");

    let err = svc
        .run_ticket(
            "INCONNUE",
            "T01",
            "aidv/INCONNUE/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f README.md")],
        )
        .expect_err("doit échouer");
    assert!(matches!(err, ServiceError::Store(_)), "erreur inattendue: {err:?}");
}

#[test]
fn run_ticket_ticket_introuvable_erreur_protocole() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T99");

    let err = svc
        .run_ticket(
            M,
            "T99",
            "aidv/M17/T99",
            &wt,
            &fx.base,
            &[check("tests", "test -f README.md")],
        )
        .expect_err("doit échouer");
    assert!(matches!(err, ServiceError::Protocol(_)), "erreur inattendue: {err:?}");
    assert!(!wt.exists(), "aucun worktree ne doit être créé");
}

#[test]
fn reouverture_du_service_rejoue_le_meme_etat() {
    let fx = fixture();
    let wt = fx.worktree("T01");
    let rec_before = {
        let svc = fx.open();
        start_default(&fx, &svc);
        svc.run_ticket(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f README.md")],
        )
        .unwrap();
        let sha = worktree_sha(&wt);
        svc.verify_mission(M, &sha).unwrap();
        svc.load(M).unwrap()
    };

    // Nouvelle instance de service sur le même store (reprise).
    let reopened = MissionService::open(&fx.store_root, fx.config.clone()).unwrap();
    let rec_after = reopened.load(M).unwrap();
    assert_eq!(rec_before, rec_after);
    assert_eq!(rec_after.state, MissionState::Verified);
}