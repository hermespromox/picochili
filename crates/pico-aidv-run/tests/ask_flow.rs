//! Tests d'intégration du cycle Ask mécanique (sans modèle) : ouverture de
//! mission en phase `Ask`, questions/réponses, clôture par contrat + tickets
//! vers `Do`, puis enchaînement avec `run_ticket` et `verify_mission`.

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
        "Objectif de test Ask",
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

/// Ouvre une mission Ask puis la clôt avec le contrat/ticket par défaut.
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

    let q1 = question("Q1", "Quels résultats conserver ?");
    let q2 = question("Q2", "Quel droit appliquer ?");
    svc.ask_question(M, &q1).expect("question Q1");
    svc.ask_question(M, &q2).expect("question Q2");
    svc.record_answer(M, &answer("Q1", "tous les résultats"))
        .expect("réponse Q1");
    svc.record_answer(M, &answer("Q2", "droit existant"))
        .expect("réponse Q2");

    let mid = svc.load(M).unwrap();
    assert_eq!(mid.state, MissionState::Ask);
    assert_eq!(mid.questions, vec![q1, q2]);
    assert_eq!(
        mid.answers,
        vec![answer("Q1", "tous les résultats"), answer("Q2", "droit existant")]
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
    // Contrat + ticket + 2 transitions depuis la dernière séquence Ask.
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
    // Les questions/réponses de l'Ask restent dans le record final.
    assert_eq!(fin.questions.len(), 2);
    assert_eq!(fin.answers.len(), 2);
}

#[test]
fn open_ask_refuse_un_journal_deja_non_vide() {
    let fx = fixture();
    let svc = fx.open();
    let before = svc
        .open_ask(M, "org/repo", "dev", &fx.base)
        .expect("premier open_ask");

    let err = svc
        .open_ask(M, "org/repo", "dev", &fx.base)
        .expect_err("journal non vide");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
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
        "erreur inattendue: {err:?}"
    );

    // Journal inchangé et toujours rejouable proprement.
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
        .record_answer(M, &answer("Q99", "réponse orpheline"))
        .expect_err("question inconnue");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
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
    // Ticket Planned mais ne couvre aucun critère du contrat.
    let t = ticket(M, "T01", TicketState::Planned, &[]);
    let err = svc
        .close_ask(M, &c, &[t])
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
        .expect_err("contrat d'une autre mission");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );

    assert_eq!(svc.load(M).unwrap(), record_before);
    assert_eq!(svc.store().load(M).unwrap(), events_before);
}

#[test]
fn reouverture_du_service_rejoue_le_cycle_ask() {
    let fx = fixture();
    let rec_before = {
        let svc = fx.open();
        svc.open_ask(M, "org/repo", "dev", &fx.base).unwrap();
        svc.ask_question(M, &question("Q1", "Première question ?"))
            .unwrap();
        svc.ask_question(M, &question("Q2", "Seconde question ?"))
            .unwrap();
        svc.record_answer(M, &answer("Q1", "première réponse"))
            .unwrap();
        svc.record_answer(M, &answer("Q2", "seconde réponse"))
            .unwrap();
        let c = contract_for(M);
        let t = ticket(M, "T01", TicketState::Planned, &["AC-01"]);
        svc.close_ask(M, &c, &[t]).expect("close_ask")
    };

    // Nouvelle instance de service sur le même store (reprise).
    let reopened = MissionService::open(&fx.store_root, fx.config.clone()).unwrap();
    let rec_after = reopened.load(M).unwrap();
    assert_eq!(rec_before, rec_after);
    assert_eq!(rec_after.state, MissionState::Do);
    assert_eq!(rec_after.questions.len(), 2);
    assert_eq!(rec_after.questions[0].id, "Q1");
    assert_eq!(rec_after.questions[1].text, "Seconde question ?");
    assert_eq!(rec_after.answers.len(), 2);
    assert_eq!(rec_after.answers[0].answer, "première réponse");
    assert_eq!(rec_after.answers[1].answer, "seconde réponse");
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

    // Question avec id déjà pris.
    let events_before = svc.store().load(M).unwrap();
    let err = svc
        .ask_question(M, &question("Q1", "Doublon d'identifiant"))
        .expect_err("id en double");
    assert!(matches!(err, ServiceError::Protocol(_)), "{err:?}");
    assert_eq!(svc.store().load(M).unwrap(), events_before);

    // Question au texte vide (après trim).
    let err = svc
        .ask_question(M, &question("Q2", "   "))
        .expect_err("texte vide");
    assert!(matches!(err, ServiceError::Protocol(_)), "{err:?}");
    assert_eq!(svc.store().load(M).unwrap(), events_before);

    // Réponse vide.
    let err = svc
        .record_answer(M, &answer("Q1", "  "))
        .expect_err("réponse vide");
    assert!(matches!(err, ServiceError::Protocol(_)), "{err:?}");
    assert_eq!(svc.store().load(M).unwrap(), events_before);

    // Réponse valide puis seconde réponse à la même question.
    svc.record_answer(M, &answer("Q1", "réponse valide"))
        .unwrap();
    let events_after_answer = svc.store().load(M).unwrap();
    let err = svc
        .record_answer(M, &answer("Q1", "seconde réponse"))
        .expect_err("réponse en double");
    assert!(matches!(err, ServiceError::Protocol(_)), "{err:?}");
    assert_eq!(svc.store().load(M).unwrap(), events_after_answer);

    // Le journal reste cohérent et rejouable.
    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Ask);
    assert_eq!(rec.questions.len(), 1);
    assert_eq!(rec.answers.len(), 1);
}