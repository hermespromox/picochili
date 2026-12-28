//! Tests d'intégration de l'orchestration automatique AIDV : modèle injecté
//! (réponses JSON canées, aucun réseau), cycle Ask → Itemize → Do → Verify,
//! preuves au niveau mission sur le SHA intégré et chaîne de tickets.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use pico_aidv::contract::new_contract;
use pico_aidv::model::{
    AskAnswer, AskQuestion, CheckResult, Contract, Criterion, MissionState, RequiredCheck, Ticket,
    TicketState,
};
use pico_aidv::verify::NextStep;
use pico_aidv_run::auto::{checks_from_contract, ModelClient};
use pico_aidv_run::coder::{CoderContext, CoderReport, TicketCoder};
use pico_aidv_run::{MissionService, ServiceConfig, ServiceError};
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

/// Faux client modèle : réponses canées dans l'ordre + prompts capturés.
struct FakeModel {
    responses: Mutex<VecDeque<String>>,
    prompts: Mutex<Vec<String>>,
}

impl FakeModel {
    fn new(responses: &[&str]) -> Self {
        Self {
            responses: Mutex::new(responses.iter().map(|r| r.to_string()).collect()),
            prompts: Mutex::new(Vec::new()),
        }
    }

    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

impl ModelClient for FakeModel {
    fn complete(&self, prompt: &str) -> Result<String, String> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "aucune réponse canée disponible".to_string())
    }
}

/// Coder qui n'écrit rien dans le worktree.
struct CoderNoop;

impl TicketCoder for CoderNoop {
    fn implement(&self, _ctx: &CoderContext) -> Result<CoderReport, String> {
        Ok(CoderReport {
            summary: "aucune écriture".into(),
        })
    }
}

/// Coder qui écrit un fichier selon l'id du ticket (`T1` → `a.txt`, `T2` → `b.txt`).
struct CoderParTicket;

impl TicketCoder for CoderParTicket {
    fn implement(&self, ctx: &CoderContext) -> Result<CoderReport, String> {
        let file = match ctx.ticket_id.as_str() {
            "T1" => "a.txt",
            "T2" => "b.txt",
            other => return Err(format!("ticket inattendu: {other}")),
        };
        fs::write(ctx.worktree.join(file), format!("contenu {file}\n")).map_err(|e| e.to_string())?;
        Ok(CoderReport {
            summary: format!("écrit {file}"),
        })
    }
}

fn contract_with_command(mission_id: &str, command: &str) -> Contract {
    new_contract(
        mission_id,
        "Objectif de test",
        vec![],
        vec![],
        vec![],
        vec![Criterion {
            id: "AC-01".into(),
            text: "critère 1".into(),
        }],
        vec![RequiredCheck {
            id: "tests".into(),
            description: "contrôle tests".into(),
            command: Some(command.to_string()),
        }],
    )
    .unwrap()
}

fn ticket(mission_id: &str, id: &str, depends_on: &[&str]) -> Ticket {
    Ticket {
        id: id.to_string(),
        mission_id: mission_id.to_string(),
        title: format!("Travail {id}"),
        external_ref: None,
        depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
        criteria_ids: vec!["AC-01".into()],
        state: TicketState::Planned,
        attempt: 0,
        worktree: None,
        candidate_sha: None,
    }
}

fn worktree_sha(path: &Path) -> String {
    GitWorkspace::new(path, GitWriteConfig::default())
        .head_sha()
        .expect("head_sha du worktree")
}

#[test]
fn checks_from_contract_ignore_les_checks_sans_commande() {
    let contract = new_contract(
        M,
        "Objectif",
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
        vec![
            RequiredCheck {
                id: "tests".into(),
                description: "lancer les tests".into(),
                command: Some("test -f README.md".into()),
            },
            RequiredCheck {
                id: "revue".into(),
                description: "revue manuelle sans commande".into(),
                command: None,
            },
        ],
    )
    .unwrap();

    let checks = checks_from_contract(&contract);
    assert_eq!(checks.len(), 1);
    let check = &checks[0];
    assert_eq!(check.check_id, "tests");
    assert_eq!(
        check.argv,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "test -f README.md".to_string()
        ]
    );
    assert!(check.env.is_empty());
    assert_eq!(
        check.criteria_ids,
        vec!["AC-01".to_string(), "AC-02".to_string()]
    );
}

#[test]
fn auto_ask_pose_les_questions_et_persiste_en_ask() {
    let fx = fixture();
    let svc = fx.open();
    let model = FakeModel::new(&[
        r#"{"questions":[{"id":"Q1","text":"Première question ?"},{"id":"Q2","text":"Seconde question ?"}]}"#,
    ]);

    let questions = svc
        .auto_ask(
            M,
            "owner/repo",
            "owner",
            &fx.base,
            "ajouter une fonction",
            "résumé du dépôt",
            &model,
        )
        .expect("auto_ask");

    assert_eq!(
        questions,
        vec![
            AskQuestion {
                id: "Q1".into(),
                text: "Première question ?".into(),
            },
            AskQuestion {
                id: "Q2".into(),
                text: "Seconde question ?".into(),
            },
        ]
    );
    assert_eq!(model.prompts().len(), 1);
    assert!(model.prompts()[0].contains(M));

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Ask);
    assert_eq!(rec.questions, questions);
    assert!(rec.answers.is_empty());
    assert_eq!(rec.base_sha, fx.base);
}

#[test]
fn auto_ask_sur_mission_existante_est_un_protocole() {
    let fx = fixture();
    let svc = fx.open();
    let model = FakeModel::new(&[r#"{"questions":[{"id":"Q1","text":"Question ?"}]}"#]);

    svc.auto_ask(
        M,
        "owner/repo",
        "owner",
        &fx.base,
        "demande",
        "résumé",
        &model,
    )
    .expect("premier auto_ask");

    let err = svc
        .auto_ask(
            M,
            "owner/repo",
            "owner",
            &fx.base,
            "demande",
            "résumé",
            &model,
        )
        .expect_err("un second auto_ask doit échouer");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );
    // Aucun appel modèle supplémentaire pour une mission existante.
    assert_eq!(model.prompts().len(), 1);
}

#[test]
fn auto_itemize_produit_contrat_et_tickets_en_do() {
    let fx = fixture();
    let svc = fx.open();

    let ask_model = FakeModel::new(&[r#"{"questions":[{"id":"Q1","text":"Quel format ?"}]}"#]);
    svc.auto_ask(
        M,
        "owner/repo",
        "owner",
        &fx.base,
        "ajouter une fonction",
        "résumé du dépôt",
        &ask_model,
    )
    .expect("auto_ask");
    svc.record_answer(
        M,
        &AskAnswer {
            question_id: "Q1".into(),
            answer: "réponse canée 42".into(),
        },
    )
    .expect("record_answer");

    let contract_response = r#"{"goal":"ajouter une fonction","decisions":[],"exclusions":[],"assumptions":[],"criteria":[{"id":"AC-01","text":"fonction présente"}],"required_checks":[{"id":"tests","description":"vérifier le fichier","command":"test -f README.md"}]}"#;
    let tickets_response = r#"{"tickets":[{"id":"T1","title":"Écrire la fonction","depends_on":[],"criteria_ids":["AC-01"]}]}"#;
    let model = FakeModel::new(&[contract_response, tickets_response]);

    let rec = svc
        .auto_itemize(M, "ajouter une fonction", "résumé du dépôt", &model)
        .expect("auto_itemize");

    assert_eq!(rec.state, MissionState::Do);
    let contract = rec.contract.as_ref().expect("contrat présent");
    assert_eq!(contract.revision, 1);
    assert_eq!(contract.goal, "ajouter une fonction");
    assert_eq!(rec.tickets.len(), 1);
    assert_eq!(rec.tickets[0].id, "T1");
    assert_eq!(rec.tickets[0].state, TicketState::Planned);

    let prompts = model.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[0].contains("réponse canée 42"),
        "le prompt contrat doit contenir les réponses : {:?}",
        prompts[0]
    );
    assert!(prompts[0].contains("résumé du dépôt"));
    assert!(prompts[1].contains("AC-01"));
}

#[test]
fn auto_run_tickets_mono_ticket_verifie_la_mission() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f README.md");
    let t = ticket(M, "T1", &[]);
    svc.start_mission(M, "owner/repo", "owner", &fx.base, &contract, &[t])
        .expect("start_mission");

    let outcome = svc
        .auto_run_tickets(M, &CoderNoop, 1)
        .expect("auto_run_tickets");

    assert_eq!(outcome.ticket_runs.len(), 1);
    let run = &outcome.ticket_runs[0];
    assert_eq!(run.ticket_id, "T1");
    assert!(run.passed);
    assert_eq!(run.attempts, 1);
    assert!(run.candidate_sha.is_some());

    assert_eq!(outcome.final_sha, Some(fx.base.clone()));
    assert_eq!(outcome.next_step, Some(NextStep::Verified));
    assert!(outcome.verified);
    assert!(outcome.report_text.contains(M));

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Verified);
    assert_eq!(rec.tickets[0].state, TicketState::Accepted);
    assert!(fx.worktree("M17-T1").is_dir());
}

#[test]
fn auto_run_tickets_chaine_t1_puis_t2_sur_le_sha_accepte() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f a.txt");
    let t1 = ticket(M, "T1", &[]);
    let t2 = ticket(M, "T2", &["T1"]);
    svc.start_mission(M, "owner/repo", "owner", &fx.base, &contract, &[t1, t2])
        .expect("start_mission");

    let outcome = svc
        .auto_run_tickets(M, &CoderParTicket, 1)
        .expect("auto_run_tickets");

    assert_eq!(outcome.ticket_runs.len(), 2);
    assert_eq!(outcome.ticket_runs[0].ticket_id, "T1");
    assert!(outcome.ticket_runs[0].passed);
    assert_eq!(outcome.ticket_runs[0].attempts, 1);
    assert_eq!(outcome.ticket_runs[1].ticket_id, "T2");
    assert!(outcome.ticket_runs[1].passed);
    assert_eq!(outcome.ticket_runs[1].attempts, 1);

    let wt1 = fx.worktree("M17-T1");
    let wt2 = fx.worktree("M17-T2");
    let sha1 = worktree_sha(&wt1);
    let sha2 = worktree_sha(&wt2);
    assert_ne!(sha1, sha2);
    // T2 est bien parti du SHA de T1 : a.txt est présent dans son worktree.
    assert!(
        wt2.join("a.txt").is_file(),
        "le worktree de T2 doit contenir a.txt hérité de T1"
    );
    assert!(wt2.join("b.txt").is_file());

    assert_eq!(outcome.ticket_runs[0].candidate_sha, Some(sha1));
    assert_eq!(outcome.ticket_runs[1].candidate_sha, Some(sha2.clone()));
    assert_eq!(outcome.final_sha, Some(sha2));
    assert_eq!(outcome.next_step, Some(NextStep::Verified));
    assert!(outcome.verified);

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Verified);
    assert!(rec
        .tickets
        .iter()
        .all(|t| t.state == TicketState::Accepted));
}

#[test]
fn auto_run_tickets_echec_arrete_et_ne_verifie_pas() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f missing.txt");
    let t = ticket(M, "T1", &[]);
    svc.start_mission(M, "owner/repo", "owner", &fx.base, &contract, &[t])
        .expect("start_mission");

    let outcome = svc
        .auto_run_tickets(M, &CoderNoop, 2)
        .expect("auto_run_tickets");

    assert_eq!(outcome.ticket_runs.len(), 1);
    let run = &outcome.ticket_runs[0];
    assert_eq!(run.ticket_id, "T1");
    assert!(!run.passed);
    assert_eq!(run.attempts, 2);

    assert!(outcome.final_sha.is_none());
    assert!(outcome.next_step.is_none());
    assert!(!outcome.verified);
    assert!(outcome.report_text.contains(M));

    let rec = svc.load(M).unwrap();
    assert_eq!(rec.state, MissionState::Do);
    assert_eq!(rec.tickets[0].state, TicketState::Ready);
    assert_eq!(rec.tickets[0].attempt, 2);
    assert!(
        rec.evidences.iter().all(|ev| ev.ticket_id.is_some()),
        "aucune preuve mission-level ne doit être journalisée en cas d'échec"
    );
    assert_eq!(rec.evidences.len(), 2);
    for ev in &rec.evidences {
        assert!(matches!(ev.result, CheckResult::Failed { .. }));
    }
}

#[test]
fn auto_run_tickets_sans_contrat_est_un_protocole() {
    let fx = fixture();
    let svc = fx.open();
    // Mission sans contrat (reste en phase Ask).
    svc.open_ask(M, "owner/repo", "owner", &fx.base)
        .expect("open_ask");

    let err = svc
        .auto_run_tickets(M, &CoderNoop, 1)
        .expect_err("doit échouer sans contrat");
    assert!(
        matches!(err, ServiceError::Protocol(_)),
        "erreur inattendue: {err:?}"
    );
}

#[test]
fn preuve_mission_level_journalisee_au_sha_integre() {
    let fx = fixture();
    let svc = fx.open();
    let contract = contract_with_command(M, "test -f README.md");
    let t = ticket(M, "T1", &[]);
    svc.start_mission(M, "owner/repo", "owner", &fx.base, &contract, &[t])
        .expect("start_mission");

    let outcome = svc
        .auto_run_tickets(M, &CoderNoop, 1)
        .expect("auto_run_tickets");
    let final_sha = outcome.final_sha.clone().expect("SHA final");

    // Rechargement complet depuis le journal (rejeu).
    let rec = svc.load(M).unwrap();
    let missions_ev: Vec<_> = rec
        .evidences
        .iter()
        .filter(|ev| ev.ticket_id.is_none())
        .collect();
    assert_eq!(
        missions_ev.len(),
        checks_from_contract(&contract).len(),
        "une preuve mission-level par contrôle"
    );
    let ev = missions_ev[0];
    assert_eq!(ev.mission_id, M);
    assert_eq!(ev.sha, final_sha);
    assert_eq!(ev.result, CheckResult::Passed);
    assert_eq!(ev.check_id, "tests");
    assert_eq!(ev.criteria_ids, vec!["AC-01".to_string()]);
    assert_eq!(ev.contract_revision, 1);
    assert_eq!(ev.artifact_ref, format!("log://{}", ev.id));
    assert!(ev.timestamp.starts_with("unix:"));

    // Les preuves doivent être distinctes de celles du ticket.
    assert!(rec
        .evidences
        .iter()
        .any(|e| e.ticket_id.as_deref() == Some("T1")));
    assert_ne!(
        ev.id,
        rec.evidences
            .iter()
            .find(|e| e.ticket_id.is_some())
            .unwrap()
            .id
    );
}