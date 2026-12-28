//! Tests d'intégration des gates de confirmation scindées du cycle Ask :
//! `record_contract` (Ask → Itemize) puis `record_tickets` (Itemize → Do),
//! avec validations avant écriture et non-régression de `close_ask`.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use pico_aidv::contract::{new_contract, ContractError};
use pico_aidv::graph::GraphError;
use pico_aidv::model::{
    AskAnswer, AskQuestion, Contract, Criterion, MissionMode, MissionState, RequiredCheck, Ticket,
    TicketState,
};
use pico_aidv::verify::NextStep;
use pico_aidv_run::{CheckRun, MissionService, ServiceConfig, ServiceError};
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;
use tempfile::TempDir;

const M: &str = "M-G";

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

/// Contrat minimal : 1 critère AC-01, 1 contrôle obligatoire « tests ».
fn contract_for(mission_id: &str) -> Contract {
    new_contract(
        mission_id,
        "Objectif de test des gates",
        vec![],
        vec!["hors périmètre".into()],
        vec![],
        vec![Criterion {
            id: "AC-01".into(),
            text: "critère 1".into(),
        }],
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

fn question(id: &str, text: &str) -> AskQuestion {
    AskQuestion {
        id: id.to_string(),
        text: text.to_string(),
    }
}

fn answer(question_id: &str, text: &str) -> AskAnswer {
    AskAnswer {
        question_id: question_id.to_string(),
        answer: text.to_string(),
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

fn worktree_sha(path: &Path) -> String {
    GitWorkspace::new(path, GitWriteConfig::default())
        .head_sha()
        .expect("head_sha du worktree")
}

#[test]
fn gates_nominal_scinde_jusqu_a_verified() {
    let fx = fixture();
    let svc = fx.open();

    let rec = svc
        .open_ask(M, "org/repo", "dev", &fx.base)
        .expect("open_ask");
    assert_eq!(rec.state, MissionState::Ask);
    assert_eq!(rec.mode, MissionMode::Aidv);

    svc.ask_question(M, &question("Q1", "Quel périmètre ?"))
        .expect("question Q1");
    svc.record_answer(M, &answer("Q1", "le périmètre minimal"))
        .expect("réponse Q1");

    let c = contract_for(M);
    let rec = svc.record_contract(M, &c).expect("record_contract");
    assert_eq!(rec.state, MissionState::Itemize);
    assert_eq!(rec.contract.as_ref().unwrap(), &c);
    assert_eq!(rec.contract.as_ref().unwrap().revision, 1);
    assert!(rec.tickets.is_empty());
    // MissionCreated + Q + A + contrat + transition Itemize.
    assert_eq!(rec.last_sequence, 5);

    let t = ticket(M, "T1", TicketState::Planned, &["AC-01"]);
    let rec = svc.record_tickets(M, &[t]).expect("record_tickets");
    assert_eq!(rec.state, MissionState::Do);
    assert_eq!(rec.tickets.len(), 1);
    assert_eq!(rec.tickets[0].id, "T1");
    assert_eq!(rec.tickets[0].state, TicketState::Planned);
    // Ticket + transition Do.
    assert_eq!(rec.last_sequence, 7);

    let wt = fx.worktree("T1");
    let outcome = svc
        .run_ticket(
            M,
            "T1",
            "aidv/M-G/T1",
            &wt,
            &fx.base,
            &[check("tests", "test -f README.md")],
        )
        .expect("run_ticket");
    assert!(outcome.passed);
    assert!(!outcome.blocked);
    assert_eq!(outcome.ticket_state, TicketState::Accepted);

    let sha = worktree_sha(&wt);
    let (evaluation, next) = svc.verify_mission(M, &sha).expect("verify_mission");
    assert_eq!(next, NextStep::Verified);
    assert!(evaluation.failed_checks.is_empty());

    let fin = svc.load(M).unwrap();
    assert_eq!(fin.state, MissionState::Verified);
    assert_eq!(fin.tickets[0].state, TicketState::Accepted);
}

#[test]
fn record_contract_hors_etat_ask_protocol_sans_ecrire() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
    let c = contract_for(M);
    svc.record_contract(M, &c).expect("premier record_contract");

    // En Itemize : refus sans écriture.
    let rec_before = svc.load(M).unwrap();
    let events_before = svc.store().load(M).unwrap();
    let err = svc
        .record_contract(M, &c)
        .expect_err("record_contract en Itemize");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );
    assert_eq!(svc.load(M).unwrap(), rec_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);

    // En Do : refus sans écriture.
    let t = ticket(M, "T1", TicketState::Planned, &["AC-01"]);
    svc.record_tickets(M, &[t]).expect("record_tickets");
    let rec_do = svc.load(M).unwrap();
    assert_eq!(rec_do.state, MissionState::Do);
    let events_do = svc.store().load(M).unwrap();
    let err = svc
        .record_contract(M, &c)
        .expect_err("record_contract en Do");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );
    assert_eq!(svc.load(M).unwrap(), rec_do);
    assert_eq!(svc.store().load(M).unwrap(), events_do);
}

#[test]
fn record_contract_invalide_erreur_journal_inchange() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();

    let rec_before = svc.load(M).unwrap();
    let events_before = svc.store().load(M).unwrap();

    // Goal vide → ContractError::EmptyGoal.
    let mut vide = contract_for(M);
    vide.goal = "   ".into();
    let err = svc
        .record_contract(M, &vide)
        .expect_err("goal vide");
    assert!(
        matches!(err, ServiceError::Contract(ContractError::EmptyGoal)),
        "erreur inattendue: {err:?}"
    );
    assert_eq!(svc.load(M).unwrap(), rec_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);

    // Critère dupliqué → ContractError::DuplicateCriterionId.
    let mut duplique = contract_for(M);
    duplique.criteria.push(duplique.criteria[0].clone());
    let err = svc
        .record_contract(M, &duplique)
        .expect_err("critère dupliqué");
    assert!(
        matches!(
            err,
            ServiceError::Contract(ContractError::DuplicateCriterionId(ref id))
                if id == "AC-01"
        ),
        "erreur inattendue: {err:?}"
    );
    assert_eq!(svc.load(M).unwrap(), rec_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
    assert_eq!(svc.load(M).unwrap().state, MissionState::Ask);
    assert!(svc.load(M).unwrap().contract.is_none());
}

#[test]
fn record_tickets_avant_contrat_protocol() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();

    let rec_before = svc.load(M).unwrap();
    let events_before = svc.store().load(M).unwrap();

    let t = ticket(M, "T1", TicketState::Planned, &["AC-01"]);
    let err = svc
        .record_tickets(M, &[t])
        .expect_err("record_tickets en Ask");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );
    assert_eq!(svc.load(M).unwrap(), rec_before);
    assert_eq!(svc.load(M).unwrap().state, MissionState::Ask);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
}

#[test]
fn record_tickets_critere_non_couvert_graph_error_sans_ecrire() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
    let c = contract_for(M);
    svc.record_contract(M, &c).expect("record_contract");

    let rec_before = svc.load(M).unwrap();
    assert_eq!(rec_before.state, MissionState::Itemize);
    let events_before = svc.store().load(M).unwrap();

    // Ticket Planned mais ne couvre aucun critère du contrat.
    let t = ticket(M, "T1", TicketState::Planned, &[]);
    let err = svc
        .record_tickets(M, &[t])
        .expect_err("critère non couvert");
    assert!(
        matches!(
            err,
            ServiceError::Graph(GraphError::UncoveredCriteria(ref ids))
                if ids == &vec!["AC-01".to_string()]
        ),
        "erreur inattendue: {err:?}"
    );

    let after = svc.load(M).unwrap();
    assert_eq!(after.state, MissionState::Itemize);
    assert!(after.tickets.is_empty());
    assert_eq!(after, rec_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
}

#[test]
fn record_tickets_ready_refuse_et_itemize_preserve() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
    let c = contract_for(M);
    svc.record_contract(M, &c).expect("record_contract");

    let rec_before = svc.load(M).unwrap();
    let events_before = svc.store().load(M).unwrap();

    let t = ticket(M, "T1", TicketState::Ready, &["AC-01"]);
    let err = svc
        .record_tickets(M, &[t])
        .expect_err("ticket Ready");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );
    let after = svc.load(M).unwrap();
    assert_eq!(after.state, MissionState::Itemize);
    assert!(after.tickets.is_empty());
    assert_eq!(after, rec_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
}

#[test]
fn reouverture_du_service_meme_record() {
    let fx = fixture();
    let rec_before = {
        let svc = fx.open();
        svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
        let c = contract_for(M);
        svc.record_contract(M, &c).expect("record_contract");
        let t = ticket(M, "T1", TicketState::Planned, &["AC-01"]);
        svc.record_tickets(M, &[t]).expect("record_tickets")
    };
    assert_eq!(rec_before.state, MissionState::Do);

    let reopened = MissionService::open(&fx.store_root, fx.config.clone()).unwrap();
    let rec_after = reopened.load(M).unwrap();
    assert_eq!(rec_before, rec_after);
    assert_eq!(rec_after.state, MissionState::Do);
    assert_eq!(rec_after.contract.as_ref().unwrap().revision, 1);
    assert_eq!(rec_after.tickets.len(), 1);
    assert_eq!(rec_after.tickets[0].id, "T1");
}

#[test]
fn close_ask_inchange_vers_do() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
    let c = contract_for(M);
    let t = ticket(M, "T1", TicketState::Planned, &["AC-01"]);
    let rec = svc.close_ask(M, &c, &[t]).expect("close_ask");
    assert_eq!(rec.state, MissionState::Do);
    assert_eq!(rec.contract.as_ref().unwrap(), &c);
    assert_eq!(rec.tickets.len(), 1);
    assert_eq!(rec.tickets[0].id, "T1");
    assert_eq!(rec.tickets[0].state, TicketState::Planned);
}