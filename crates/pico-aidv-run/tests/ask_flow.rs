//! Integration tests of the mechanical Ask cycle (no model): opening a
//! mission in phase `Ask`, questions/answers, closing by contract + tickets
//! to `Do`, then chaining with `run_ticket` and `verify_mission`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use pico_aidv::contract::new_contract;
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

const M: &str = "M-A";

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
        .expect("launch git");
    assert!(status.success(), "git {args:?} failed");
}

fn fixture() -> Fixture {
    let repo = TempDir::new().unwrap();
    let wt = TempDir::new().unwrap();
    let store = TempDir::new().unwrap();

    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["config", "user.email", "test@example.com"]);
    git(repo.path(), &["config", "user.name", "Test"]);
    fs::write(repo.path().join("README.md"), "# test repository\n").unwrap();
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

/// Minimal contract: 1 criterion AC-01, 1 mandatory check "tests".
fn contract_for(mission_id: &str) -> Contract {
    new_contract(
        mission_id,
        "Objectif de test Ask",
        vec![],
        vec!["out of scope".into()],
        vec![],
        vec![Criterion {
            id: "AC-01".into(),
            text: "criterion 1".into(),
        }],
        vec![RequiredCheck {
            id: "tests".into(),
            description: "tests check".into(),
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

/// Opens an Ask mission then closes it with the default contract/ticket.
fn open_and_close_default(fx: &Fixture, svc: &MissionService) {
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
    let c = contract_for(M);
    let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);
    svc.close_ask(M, &c, &[t]).unwrap();
}

#[test]
fn cycle_ask_nominal_complet_jusqu_a_verified() {
    let fx = fixture();
    let svc = fx.open();

    let rec = svc
        .open_ask(M, "org/repo", "dev", &fx.base)
        .expect("open_ask");
    assert_eq!(rec.state, MissionState::Ask);
    assert_eq!(rec.mode, MissionMode::Aidv);
    assert_eq!(rec.repo, "org/repo");
    assert_eq!(rec.owner, "dev");
    assert_eq!(rec.base_sha, fx.base);
    assert!(rec.contract.is_none());
    assert!(rec.tickets.is_empty());
    assert!(rec.questions.is_empty());
    assert!(rec.answers.is_empty());
    assert_eq!(rec.last_sequence, 1);

    let q1 = question("Q1", "Which results to keep?");
    let q2 = question("Q2", "Quel droit appliquer ?");
    svc.ask_question(M, &q1).expect("question Q1");
    svc.ask_question(M, &q2).expect("question Q2");
    svc.record_answer(M, &answer("Q1", "all results"))
        .expect("Q1 answer");
    svc.record_answer(M, &answer("Q2", "existing right"))
        .expect("Q2 answer");

    let mid = svc.load(M).unwrap();
    assert_eq!(mid.state, MissionState::Ask);
    assert_eq!(mid.questions, vec![q1, q2]);
    assert_eq!(
        mid.answers,
        vec![answer("Q1", "all results"), answer("Q2", "existing right")]
    );
    assert_eq!(mid.last_sequence, 5);

    let c = contract_for(M);
    let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);
    let rec = svc.close_ask(M, &c, &[t]).expect("close_ask");
    assert_eq!(rec.state, MissionState::Do);
    assert_eq!(rec.contract.as_ref().unwrap().revision, 1);
    assert_eq!(rec.contract.as_ref().unwrap().mission_id, M);
    assert_eq!(rec.tickets.len(), 1);
    assert_eq!(rec.tickets[0].id, "T01");
    assert_eq!(rec.tickets[0].state, TicketState::Planned);
    // Contract + ticket + 2 transitions since the last Ask sequence.
    assert_eq!(rec.last_sequence, 9);

    let wt = fx.worktree("T01");
    let outcome = svc
        .run_ticket(
            M,
            "T01",
            "aidv/M-A/T01",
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
    assert_eq!(evaluation.criteria_covered, vec!["AC-01".to_string()]);
    assert!(evaluation.criteria_uncovered.is_empty());
    assert!(evaluation.failed_checks.is_empty());
    assert!(evaluation.missing_checks.is_empty());

    let fin = svc.load(M).unwrap();
    assert_eq!(fin.state, MissionState::Verified);
    assert_eq!(fin.tickets[0].state, TicketState::Accepted);
    // Ask questions/answers remain in the endal record.
    assert_eq!(fin.questions.len(), 2);
    assert_eq!(fin.answers.len(), 2);
}

#[test]
fn open_ask_refuse_un_journal_deja_non_empty() {
    let fx = fixture();
    let svc = fx.open();
    let before = svc
        .open_ask(M, "org/repo", "dev", &fx.base)
        .expect("premier open_ask");

    let err = svc
        .open_ask(M, "org/repo", "dev", &fx.base)
        .expect_err("non-empty journal");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "unexpected error: {err:?}"
    );
    assert_eq!(svc.load(M).unwrap(), before);
    assert_eq!(svc.store().load(M).unwrap().len(), 1);
}

#[test]
fn ask_question_hors_phase_ask_refuse_sans_ecrire() {
    let fx = fixture();
    let svc = fx.open();
    open_and_close_default(&fx, &svc);

    let record_before = svc.load(M).unwrap();
    assert_eq!(record_before.state, MissionState::Do);
    let events_before = svc.store().load(M).unwrap();

    let err = svc
        .ask_question(M, &question("Q3", "Question hors phase"))
        .expect_err("hors phase Ask");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "unexpected error: {err:?}"
    );

    // Journal unchanged and still cleanly replayable.
    assert_eq!(svc.load(M).unwrap(), record_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
}

#[test]
fn record_answer_pour_question_inconnue_refuse_sans_ecrire() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
    svc.ask_question(M, &question("Q1", "Question connue"))
        .unwrap();

    let record_before = svc.load(M).unwrap();
    let events_before = svc.store().load(M).unwrap();

    let err = svc
        .record_answer(M, &answer("Q99", "orphan answer"))
        .expect_err("question inconnue");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "unexpected error: {err:?}"
    );

    assert_eq!(svc.load(M).unwrap(), record_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
}

#[test]
fn close_ask_ticket_manquant_un_critere_erreur_graph_sans_ecrire() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();

    let record_before = svc.load(M).unwrap();
    let events_before = svc.store().load(M).unwrap();

    let c = contract_for(M);
    // Ticket Planned but covers no contract criterion.
    let t = ticket(M, "T01", TicketState::Planned, &[]);
    let err = svc
        .close_ask(M, &c, &[t])
        .expect_err("uncovered criterion");
    assert!(
        matches!(
            err,
            ServiceError::Graph(GraphError::UncoveredCriteria(ref ids))
                if ids == &vec!["AC-01".to_string()]
        ),
        "unexpected error: {err:?}"
    );

    let after = svc.load(M).unwrap();
    assert_eq!(after.state, MissionState::Ask);
    assert!(after.contract.is_none());
    assert!(after.tickets.is_empty());
    assert_eq!(after, record_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
}

#[test]
fn close_ask_contrat_d_une_autre_mission_protocol_sans_ecrire() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();

    let record_before = svc.load(M).unwrap();
    let events_before = svc.store().load(M).unwrap();

    let c = contract_for("M99");
    let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);
    let err = svc
        .close_ask(M, &c, &[t])
        .expect_err("contract of another mission");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "unexpected error: {err:?}"
    );

    assert_eq!(svc.load(M).unwrap(), record_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
}

#[test]
fn reopening_du_service_rejoue_le_cycle_ask() {
    let fx = fixture();
    let rec_before = {
        let svc = fx.open();
        svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
        svc.ask_question(M, &question("Q1", "First question?"))
            .unwrap();
        svc.ask_question(M, &question("Q2", "Second question?"))
            .unwrap();
        svc.record_answer(M, &answer("Q1", "first answer"))
            .unwrap();
        svc.record_answer(M, &answer("Q2", "second answer"))
            .unwrap();
        let c = contract_for(M);
        let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);
        svc.close_ask(M, &c, &[t]).expect("close_ask")
    };

    // New service instance on the same store (resume).
    let reopened = MissionService::open(&fx.store_root, fx.config.clone()).unwrap();
    let rec_after = reopened.load(M).unwrap();
    assert_eq!(rec_before, rec_after);
    assert_eq!(rec_after.state, MissionState::Do);
    assert_eq!(rec_after.questions.len(), 2);
    assert_eq!(rec_after.questions[0].id, "Q1");
    assert_eq!(rec_after.questions[1].text, "Second question?");
    assert_eq!(rec_after.answers.len(), 2);
    assert_eq!(rec_after.answers[0].answer, "first answer");
    assert_eq!(rec_after.answers[1].answer, "second answer");
    assert_eq!(rec_after.contract.as_ref().unwrap().revision, 1);
    assert_eq!(rec_after.tickets.len(), 1);
    assert_eq!(rec_after.tickets[0].id, "T01");
}

#[test]
fn evenements_ask_invalides_refuses_sans_ecrire() {
    let fx = fixture();
    let svc = fx.open();
    svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
    svc.ask_question(M, &question("Q1", "Question valide"))
        .unwrap();

    // Question with an already used id.
    let events_before = svc.store().load(M).unwrap();
    let err = svc
        .ask_question(M, &question("Q1", "Doublon d'identifiant"))
        .expect_err("id en double");
    assert!(matches!(err, ServiceError::Protocol(_)), "{err:?}");
    assert_eq!(svc.store().load(M).unwrap(), events_before);

    // Question with empty text (after trim).
    let err = svc
        .ask_question(M, &question("Q2", "   "))
        .expect_err("empty text");
    assert!(matches!(err, ServiceError::Protocol(_)), "{err:?}");
    assert_eq!(svc.store().load(M).unwrap(), events_before);

    // Empty answer.
    let err = svc
        .record_answer(M, &answer("Q1", "  "))
        .expect_err("empty answer");
    assert!(matches!(err, ServiceError::Protocol(_)), "{err:?}");
    assert_eq!(svc.store().load(M).unwrap(), events_before);

    // Valid answer then second answer to the same question.
    svc.record_answer(M, &answer("Q1", "valid answer"))
        .unwrap();
    let events_after_answer = svc.store().load(M).unwrap();
    let err = svc
        .record_answer(M, &answer("Q1", "second answer"))
        .expect_err("duplicate answer");
    assert!(matches!(err, ServiceError::Protocol(_)), "{err:?}");
    assert_eq!(svc.store().load(M).unwrap(), events_after_answer);

    // The journal stays consistent and replayable.
    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Ask);
    assert_eq!(rec.questions.len(), 1);
    assert_eq!(rec.answers.len(), 1);
}