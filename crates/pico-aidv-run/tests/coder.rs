//! Tests d'intégration de la boucle **Coder** : un faux Coder écrit dans le
//! worktree, la façade commite, exécute les contrôles sous isolation,
//! journalise les preuves et renvoie le feedback des contrôles en échec.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    CheckResult, Contract, Criterion, RequiredCheck, Ticket, TicketState,
};
use pico_aidv_run::coder::{CoderContext, CoderReport, TicketCoder};
use pico_aidv_run::{CheckRun, MissionService, ServiceConfig, ServiceError};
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

fn ticket(mission_id: &str, id: &str) -> Ticket {
    Ticket {
        id: id.to_string(),
        mission_id: mission_id.to_string(),
        title: format!("Travail {id}"),
        external_ref: None,
        depends_on: vec![],
        criteria_ids: vec!["AC-01".to_string()],
        state: TicketState::Planned,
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

fn start_default(fx: &Fixture, svc: &MissionService) {
    let c = contract_with_checks(M, &["tests"]);
    let t = ticket(M, "T01");
    svc.start_mission(M, "owner/repo", "owner", &fx.base, &c, &[t])
        .expect("start_mission");
}

fn worktree_sha(path: &Path) -> String {
    GitWorkspace::new(path, GitWriteConfig::default())
        .head_sha()
        .expect("head_sha du worktree")
}

/// Enregistre les appels (numéro de tentative, feedback) pour assertions.
#[derive(Default)]
struct Journal {
    calls: Mutex<Vec<(u32, Option<String>)>>,
}

impl Journal {
    fn record(&self, ctx: &CoderContext) {
        self.calls
            .lock()
            .unwrap()
            .push((ctx.attempt, ctx.feedback.clone()));
    }

    fn calls(&self) -> Vec<(u32, Option<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

/// Écrit `src/newfile.txt` avec le contenu fourni puis retourne Ok.
struct CoderOk {
    content: &'static str,
    journal: Journal,
}

impl TicketCoder for CoderOk {
    fn implement(&self, ctx: &CoderContext) -> Result<CoderReport, String> {
        self.journal.record(ctx);
        let dir = ctx.worktree.join("src");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        fs::write(dir.join("newfile.txt"), self.content).map_err(|e| e.to_string())?;
        Ok(CoderReport {
            summary: "fichier écrit".into(),
        })
    }
}

/// Tente 1 : écrit "bad" ; tentative 2 : écrit "good".
struct CoderRetry {
    journal: Journal,
}

impl TicketCoder for CoderRetry {
    fn implement(&self, ctx: &CoderContext) -> Result<CoderReport, String> {
        self.journal.record(ctx);
        let dir = ctx.worktree.join("src");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let content = if ctx.attempt == 1 { "bad\n" } else { "good\n" };
        fs::write(dir.join("newfile.txt"), content).map_err(|e| e.to_string())?;
        Ok(CoderReport {
            summary: format!("tentative {}", ctx.attempt),
        })
    }
}

/// Coder qui échoue toujours.
struct CoderErr;

impl TicketCoder for CoderErr {
    fn implement(&self, _ctx: &CoderContext) -> Result<CoderReport, String> {
        Err("boom".into())
    }
}

#[test]
fn coder_ok_commit_et_accepte() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T01");

    let coder = CoderOk {
        content: "good\n",
        journal: Journal::default(),
    };
    let outcome = svc
        .run_ticket_with_coder(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f src/newfile.txt")],
            &coder,
            // max_attempts
            1,
        )
        .expect("run_ticket_with_coder");

    assert!(outcome.passed);
    assert!(!outcome.blocked);
    assert_eq!(outcome.ticket_state, TicketState::Accepted);
    assert_eq!(outcome.evidence_ids.len(), 1);
    assert_eq!(coder.journal.calls(), vec![(1, None)]);

    // Le worktree contient un commit de plus que la base.
    let sha = worktree_sha(&wt);
    assert_ne!(sha, fx.base);
    let rec = svc.load(M).unwrap();
    let t = &rec.tickets[0];
    assert_eq!(t.state, TicketState::Accepted);
    assert_eq!(t.attempt, 1);
    assert_eq!(t.worktree.as_deref(), Some(wt.to_str().unwrap()));
    assert_eq!(t.candidate_sha.as_deref(), Some(sha.as_str()));

    // Une preuve Passed dont le sha est le head du worktree.
    assert_eq!(rec.evidences.len(), 1);
    let ev = &rec.evidences[0];
    assert_eq!(ev.id, outcome.evidence_ids[0]);
    assert_eq!(ev.result, CheckResult::Passed);
    assert_eq!(ev.sha, sha);
    assert_eq!(ev.check_id, "tests");
    assert_eq!(ev.contract_revision, 1);
    assert_eq!(ev.ticket_id.as_deref(), Some("T01"));
}

#[test]
fn coder_retry_recoit_le_feedback_et_finit_accepte() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T01");

    let coder = CoderRetry {
        journal: Journal::default(),
    };
    let outcome = svc
        .run_ticket_with_coder(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check(
                "tests",
                "test -f src/newfile.txt && grep -q good src/newfile.txt",
            )],
            &coder,
            3,
        )
        .expect("run_ticket_with_coder");

    assert!(outcome.passed);
    assert!(!outcome.blocked);
    assert_eq!(outcome.ticket_state, TicketState::Accepted);
    assert_eq!(outcome.evidence_ids.len(), 2);

    let calls = coder.journal.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, 1);
    assert_eq!(calls[0].1, None);
    assert_eq!(calls[1].0, 2);
    let feedback = calls[1].1.as_ref().expect("feedback à la tentative 2");
    assert!(
        feedback.contains("tests:"),
        "feedback attendu avec check_id, trouvé {feedback:?}"
    );

    let rec = svc.load(M).unwrap();
    let t = &rec.tickets[0];
    assert_eq!(t.state, TicketState::Accepted);
    assert_eq!(t.attempt, 2);
    assert_eq!(rec.evidences.len(), 2);
    assert!(matches!(
        rec.evidences[0].result,
        CheckResult::Failed { .. }
    ));
    assert_eq!(rec.evidences[1].result, CheckResult::Passed);
}

#[test]
fn coder_epuisement_borneles_tentatives() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T01");

    let coder = CoderOk {
        content: "bad\n",
        journal: Journal::default(),
    };
    let outcome = svc
        .run_ticket_with_coder(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check(
                "tests",
                "test -f src/newfile.txt && grep -q good src/newfile.txt",
            )],
            &coder,
            2,
        )
        .expect("run_ticket_with_coder");

    assert!(!outcome.passed);
    assert!(!outcome.blocked);
    assert_eq!(outcome.ticket_state, TicketState::Ready);
    assert_eq!(outcome.evidence_ids.len(), 2);
    assert_eq!(coder.journal.calls().len(), 2);

    let rec = svc.load(M).unwrap();
    let t = &rec.tickets[0];
    assert_eq!(t.state, TicketState::Ready);
    assert_eq!(t.attempt, 2);
    assert_eq!(rec.evidences.len(), 2);
    for ev in &rec.evidences {
        assert!(matches!(ev.result, CheckResult::Failed { .. }));
    }
}

#[test]
fn coder_erreur_bloque_le_ticket_sans_preuve() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T01");

    let outcome = svc
        .run_ticket_with_coder(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f README.md")],
            &CoderErr,
            3,
        )
        .expect("run_ticket_with_coder");

    assert!(!outcome.passed);
    assert!(outcome.blocked);
    assert!(outcome.evidence_ids.is_empty());
    match &outcome.ticket_state {
        TicketState::Blocked { reason } => {
            assert!(reason.contains("boom"), "raison inattendue: {reason:?}")
        }
        other => panic!("état attendu Blocked, trouvé {other:?}"),
    }

    let rec = svc.load(M).unwrap();
    assert!(rec.evidences.is_empty());
    assert!(matches!(
        &rec.tickets[0].state,
        TicketState::Blocked { reason } if reason.contains("boom")
    ));
}

#[test]
fn max_attempts_zero_est_un_erreur_protocole() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T01");
    let coder = CoderOk {
        content: "good\n",
        journal: Journal::default(),
    };

    let err = svc
        .run_ticket_with_coder(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f README.md")],
            &coder,
            0,
        )
        .expect_err("max_attempts=0 doit échouer");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );
    assert!(coder.journal.calls().is_empty());
    assert!(!wt.exists(), "aucun worktree ne doit être créé");
}

#[test]
fn ticket_deja_accepte_refuse_en_protocole() {
    let fx = fixture();
    let svc = fx.open();
    start_default(&fx, &svc);
    let wt = fx.worktree("T01");

    let coder = CoderOk {
        content: "good\n",
        journal: Journal::default(),
    };
    let first = svc
        .run_ticket_with_coder(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f src/newfile.txt")],
            &coder,
            1,
        )
        .expect("premier run");
    assert_eq!(first.ticket_state, TicketState::Accepted);

    let err = svc
        .run_ticket_with_coder(
            M,
            "T01",
            "aidv/M17/T01",
            &wt,
            &fx.base,
            &[check("tests", "test -f src/newfile.txt")],
            &coder,
            1,
        )
        .expect_err("ticket Accepted doit être refusé");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );
    assert_eq!(coder.journal.calls().len(), 1);
}