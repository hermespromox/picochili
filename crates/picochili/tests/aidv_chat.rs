//! Integration tests of the natural AIDV conversation (`aidv_chat`):
//! one question at a time, intent gates, revision by free text,
//! no-gates chaining, Verify advisory and active mission pointer.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use pico_aidv::model::{
    AskAnswer, AskQuestion, Contract, Criterion, Decision, MissionState, RequiredCheck,
};
use pico_aidv_run::draft::parse_tickets;
use pico_aidv_run::MissionService;
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use tempfile::TempDir;

use picochili::aidv_chat::{
    clear_current_mission, current_mission, detect_intent, handle_text, set_current_mission,
    ChatIntent, ChatOptions, PhaseModel,
};
use picochili::aidv_flow::build_service;
use picochili::aidv_mode::AidvPhase;

const ASK_RESPONSE: &str = r#"{
  "questions": [
    {"id": "Q1", "text": "Which output format do you want?"},
    {"id": "Q2", "text": "Which filter scope?"}
  ]
}"#;

const CONTRACT_HELLO_RESPONSE: &str = r#"{
  "goal": "Create the hello.txt file",
  "decisions": [{"id": "D1", "text": "Minimal content"}],
  "exclusions": [],
  "assumptions": [],
  "criteria": [{"id": "AC-01", "text": "hello.txt exists"}],
  "required_checks": [
    {"id": "tests", "description": "hello.txt exists", "command": "test -f hello.txt"}
  ]
}"#;

const TICKETS_RESPONSE: &str = r#"{
  "tickets": [
    {"id": "T1", "title": "Implement hello.txt", "depends_on": [], "criteria_ids": ["AC-01"]}
  ]
}"#;

const CODER_HELLO_RESPONSE: &str = r#"{
  "files": [{"path": "hello.txt", "content": "hi"}]
}"#;

const VERIFY_RESPONSE: &str = r#"{
  "approve": true,
  "reviewed_criteria": ["AC-01"],
  "uncovered_criteria": [],
  "risks": [],
  "summary": "ok"
}"#;

/// Canned per-phase model: each call consumes the next response and
/// records the seen phase + the prompt.
struct FakeModel {
    responses: Mutex<VecDeque<String>>,
    calls: Mutex<Vec<(AidvPhase, String)>>,
}

impl FakeModel {
    fn new(responses: &[&str]) -> Self {
        Self {
            responses: Mutex::new(responses.iter().map(|r| r.to_string()).collect()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(AidvPhase, String)> {
        self.calls.lock().unwrap().clone()
    }

    fn phases(&self) -> Vec<AidvPhase> {
        self.calls().into_iter().map(|(phase, _)| phase).collect()
    }
}

impl PhaseModel for FakeModel {
    fn complete(&self, phase: AidvPhase, prompt: &str) -> Result<String, String> {
        self.calls.lock().unwrap().push((phase, prompt.to_string()));
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "no canned response available".to_string())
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

fn init_repo(repo: &Path) {
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Test"]);
    fs::write(repo.join("README.md"), "# AIDV test repository\n").unwrap();
    git(repo, &["add", "README.md"]);
    git(repo, &["commit", "-q", "-m", "commit initial"]);
}

struct Env {
    repo: TempDir,
    _worktree: TempDir,
    store: TempDir,
    service: MissionService,
    opts: ChatOptions,
}

impl Env {
    fn new(require_gates: bool) -> Self {
        let repo = TempDir::new().unwrap();
        let worktree = TempDir::new().unwrap();
        let store = TempDir::new().unwrap();
        init_repo(repo.path());
        let service =
            build_service(store.path(), repo.path(), worktree.path()).expect("service AIDV");
        let opts = ChatOptions {
            store_root: store.path().to_path_buf(),
            repo_root: repo.path().to_path_buf(),
            worktree_root: worktree.path().to_path_buf(),
            repo_label: "demo/repo".to_string(),
            owner: "u1".to_string(),
            chat: "c1".to_string(),
            mission_prefix: "M".to_string(),
            max_attempts: 1,
            require_gates,
            now_epoch_secs: 42,
        };
        Self {
            repo,
            _worktree: worktree,
            store,
            service,
            opts,
        }
    }

    fn draft_file(&self, mission_id: &str) -> std::path::PathBuf {
        self.store
            .path()
            .join("drafts")
            .join(format!("{mission_id}.json"))
    }
}

fn hello_contract(mission_id: &str) -> Contract {
    Contract {
        mission_id: mission_id.to_string(),
        revision: 1,
        goal: "Create the hello.txt file".to_string(),
        decisions: vec![Decision {
            id: "D1".to_string(),
            text: "Minimal content".to_string(),
        }],
        exclusions: Vec::new(),
        assumptions: Vec::new(),
        criteria: vec![Criterion {
            id: "AC-01".to_string(),
            text: "hello.txt exists".to_string(),
        }],
        required_checks: vec![RequiredCheck {
            id: "tests".to_string(),
            description: "hello.txt exists".to_string(),
            command: Some("test -f hello.txt".to_string()),
        }],
    }
}

#[test]
fn detect_intent_reconnait_confirm_reject_et_other() {
    for confirm in [
        "oui",
        "Oui !",
        "ok",
        "OK.",
        "okay",
        "d'accord",
        "D’accord",
        "confirme",
        "Confirmer",
        "vas-y",
        "Vas-y !",
        "go",
        "YES",
        "parfait",
        "c'est bon",
        "on y va",
        "confirm",
        "Confirmed.",
        "sure!",
        "sure",
        "proceed",
        "perfect",
    ] {
        assert_eq!(
            detect_intent(confirm),
            ChatIntent::Confirm,
            "text: {confirm:?}"
        );
    }

    for reject in [
        "non", "Non !", "no", "rejette", "Reject.", "rejeter", "annule", "stop", "attends", "pas",
        "reject", "Cancel!", "wait", "nope", "abort",
    ] {
        assert_eq!(
            detect_intent(reject),
            ChatIntent::Reject,
            "text: {reject:?}"
        );
    }

    for other in [
        "yes but add a criterion",
        "ok mais change le format",
        "no, something else",
        "",
        "   ",
        "bonjour",
        "can you clarify?",
        "yes but change the format",
        "no, something else",
        "please explain",
    ] {
        assert_eq!(detect_intent(other), ChatIntent::Other, "text: {other:?}");
    }
}

#[test]
fn current_mission_isole_les_chats_et_supporte_corruption() {
    let store = TempDir::new().unwrap();
    assert!(current_mission(store.path(), "u1", "c1").is_none());

    set_current_mission(store.path(), "u1", "c1", "M1").unwrap();
    set_current_mission(store.path(), "u1", "c2", "M2").unwrap();
    set_current_mission(store.path(), "u2", "c1", "M3").unwrap();
    assert_eq!(
        current_mission(store.path(), "u1", "c1").as_deref(),
        Some("M1")
    );
    assert_eq!(
        current_mission(store.path(), "u1", "c2").as_deref(),
        Some("M2")
    );
    assert_eq!(
        current_mission(store.path(), "u2", "c1").as_deref(),
        Some("M3")
    );

    clear_current_mission(store.path(), "u1", "c1").unwrap();
    assert!(current_mission(store.path(), "u1", "c1").is_none());
    assert_eq!(
        current_mission(store.path(), "u1", "c2").as_deref(),
        Some("M2")
    );
    assert_eq!(
        current_mission(store.path(), "u2", "c1").as_deref(),
        Some("M3")
    );

    // The other JSON keys are preserved during a write.
    let path = store.path().join("current.json");
    let mut value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    value["autre|cle"] = serde_json::Value::String("garde-moi".to_string());
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    set_current_mission(store.path(), "u1", "c1", "M4").unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["autre|cle"], "garde-moi");
    assert_eq!(value["u1|c1"], "M4");

    // Corrupted file: read → None (no panic), write → OK.
    fs::write(&path, b"{pas du json").unwrap();
    assert!(current_mission(store.path(), "u1", "c1").is_none());
    set_current_mission(store.path(), "u1", "c1", "M5").unwrap();
    assert_eq!(
        current_mission(store.path(), "u1", "c1").as_deref(),
        Some("M5")
    );

    // Missing file: clear is a successful no-op.
    let empty = TempDir::new().unwrap();
    clear_current_mission(empty.path(), "u1", "c1").unwrap();
    assert!(!empty.path().join("current.json").exists());
}

#[test]
fn conversation_naturelle_complete_ask_itemize_do_verify() {
    let env = Env::new(true);
    let model = FakeModel::new(&[
        ASK_RESPONSE,
        CONTRACT_HELLO_RESPONSE,
        TICKETS_RESPONSE,
        CODER_HELLO_RESPONSE,
        VERIFY_RESPONSE,
    ]);

    // (1) First request → Ask mission + Q1 only.
    let r1 =
        handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt").expect("mission opening");
    assert!(r1.contains("Mission "), "text: {r1}");
    assert!(r1.contains("opened"), "text: {r1}");
    assert!(r1.contains("Question 1/2"), "text: {r1}");
    assert!(r1.contains("Which output format"), "text: {r1}");
    assert!(
        !r1.contains("Which filter scope"),
        "Q2 must not be displayed yet: {r1}"
    );
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("current mission");
    assert!(mission_id.starts_with("M-"), "id: {mission_id}");
    assert!(mission_id.ends_with("-42"), "id: {mission_id}");
    let record = env.service.load(&mission_id).expect("Ask record");
    assert_eq!(record.state, MissionState::Ask);
    assert_eq!(record.questions.len(), 2);
    assert!(record.answers.is_empty());

    // (2) Answer to Q1 → Q2.
    let r2 =
        handle_text(&env.service, &model, &env.opts, "all filtered results").expect("Q1 answer");
    assert!(r2.contains("Question 2/2"), "text: {r2}");
    assert!(r2.contains("Which filter scope"), "text: {r2}");
    let record = env.service.load(&mission_id).expect("Ask record");
    assert_eq!(record.answers.len(), 1);
    assert_eq!(record.answers[0].question_id, "Q1");

    // (3) Answer to Q2 → all answered → contract draft.
    let r3 = handle_text(&env.service, &model, &env.opts, "avec le existing right")
        .expect("last answer");
    assert!(r3.contains("All questions are answered"), "text: {r3}");
    assert!(r3.contains("Create the hello.txt file"), "text: {r3}");
    assert!(r3.contains("AC-01"), "text: {r3}");
    assert!(r3.contains("confirm"), "text: {r3}");
    let record = env.service.load(&mission_id).expect("Ask record");
    assert_eq!(record.state, MissionState::Ask);
    assert_eq!(record.answers.len(), 2);
    assert!(record.contract.is_none(), "draft outside journal");
    let draft = fs::read_to_string(env.draft_file(&mission_id)).expect("contract draft");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).unwrap();
    assert_eq!(draft_json["kind"], "contract");
    assert_eq!(
        model.phases(),
        vec![AidvPhase::Ask, AidvPhase::Ask],
        "questions then contract"
    );
    let calls = model.calls();
    assert!(
        calls[0].1.contains("Ask between 1 and 5 questions"),
        "prompt Ask"
    );
    assert!(
        calls[1].1.contains("write the mission acceptance contract"),
        "contract prompt"
    );

    // (4) "yes" → confirm_start contract → Itemize + ticket draft.
    let r4 = handle_text(&env.service, &model, &env.opts, "oui").expect("confirm contract");
    assert!(
        r4.contains("Contract recorded (phase Itemize)"),
        "text: {r4}"
    );
    assert!(r4.contains("T1"), "text: {r4}");
    let record = env.service.load(&mission_id).expect("Itemize record");
    assert_eq!(record.state, MissionState::Itemize);
    assert!(record.contract.is_some());
    assert!(record.tickets.is_empty());
    let draft = fs::read_to_string(env.draft_file(&mission_id)).expect("ticket draft");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).unwrap();
    assert_eq!(draft_json["kind"], "tickets");
    assert_eq!(
        model.phases(),
        vec![AidvPhase::Ask, AidvPhase::Ask, AidvPhase::Itemize]
    );
    assert!(
        model.calls()[2].1.contains("split the contract into"),
        "tickets prompt"
    );

    // (5) "yes" → plan recorded (Do), run + Verify advisory → Verified.
    let r5 = handle_text(&env.service, &model, &env.opts, "oui").expect("confirm plan + run");
    assert!(r5.contains("Verified"), "text: {r5}");
    assert!(
        r5.contains("Independent advisory (phase Verify)"),
        "text: {r5}"
    );
    assert!(r5.contains("approve=true"), "text: {r5}");
    let record = env.service.load(&mission_id).expect("Verified record");
    assert_eq!(record.state, MissionState::Verified);
    assert_eq!(record.tickets.len(), 1);
    assert_eq!(record.tickets[0].id, "T1");
    assert!(!env.draft_file(&mission_id).exists(), "draft consumed");
    assert!(
        current_mission(env.store.path(), "u1", "c1").is_none(),
        "pointer cleared after delivery"
    );
    let calls = model.calls();
    assert_eq!(
        model.phases(),
        vec![
            AidvPhase::Ask,
            AidvPhase::Ask,
            AidvPhase::Itemize,
            AidvPhase::Do,
            AidvPhase::Verify
        ]
    );
    assert_eq!(calls.len(), 5);
    assert!(
        calls[4].1.contains("verification arbitrator"),
        "prompt Verify"
    );

    // (6) Next message → new mission with a different id.
    let model2 = FakeModel::new(&[ASK_RESPONSE]);
    let r6 = handle_text(
        &env.service,
        &model2,
        &env.opts,
        "Nouvelle request d'export",
    )
    .expect("new mission");
    assert!(r6.contains("Mission "), "text: {r6}");
    assert!(r6.contains("opened"), "text: {r6}");
    assert!(r6.contains("Question 1/2"), "text: {r6}");
    let second_id = current_mission(env.store.path(), "u1", "c1").expect("new mission");
    assert_ne!(second_id, mission_id);
    let record = env.service.load(&second_id).expect("new mission record");
    assert_eq!(record.state, MissionState::Ask);
    assert!(record.contract.is_none());
    assert!(record.tickets.is_empty());
}

#[test]
fn require_gates_false_enchaine_tout_en_trois_messages() {
    let env = Env::new(false);
    let model = FakeModel::new(&[
        ASK_RESPONSE,
        CONTRACT_HELLO_RESPONSE,
        TICKETS_RESPONSE,
        CODER_HELLO_RESPONSE,
        VERIFY_RESPONSE,
    ]);

    let r1 = handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt").expect("request");
    assert!(r1.contains("Question 1/2"), "text: {r1}");
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("current mission");

    let r2 =
        handle_text(&env.service, &model, &env.opts, "all filtered results").expect("Q1 answer");
    assert!(r2.contains("Question 2/2"), "text: {r2}");

    // Third message = last answer: contract → tickets → Do → Verify.
    let r3 = handle_text(&env.service, &model, &env.opts, "avec le existing right")
        .expect("no-gates chaining");
    assert!(r3.contains("All questions are answered"), "text: {r3}");
    assert!(r3.contains("Create the hello.txt file"), "text: {r3}");
    assert!(r3.contains("T1"), "text: {r3}");
    assert!(r3.contains("Verified"), "text: {r3}");
    assert!(
        r3.contains("Independent advisory (phase Verify)"),
        "text: {r3}"
    );
    let record = env.service.load(&mission_id).expect("record endal");
    assert_eq!(record.state, MissionState::Verified);
    assert!(
        current_mission(env.store.path(), "u1", "c1").is_none(),
        "pointer cleared"
    );
    assert_eq!(
        model.phases(),
        vec![
            AidvPhase::Ask,
            AidvPhase::Ask,
            AidvPhase::Itemize,
            AidvPhase::Do,
            AidvPhase::Verify
        ]
    );
}

#[test]
fn mission_itemize_sans_draft_genere_le_plan_automatiquement() {
    let env = Env::new(true);
    let ask_model = FakeModel::new(&[ASK_RESPONSE]);
    handle_text(&env.service, &ask_model, &env.opts, "Create hello.txt").expect("opening");
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("current mission");

    // Contract recorded directly in the journal, without plan draft.
    env.service
        .record_contract(&mission_id, &hello_contract(&mission_id))
        .expect("record_contract");
    let record = env.service.load(&mission_id).expect("Itemize record");
    assert_eq!(record.state, MissionState::Itemize);
    assert!(!env.draft_file(&mission_id).exists());

    let model = FakeModel::new(&[TICKETS_RESPONSE]);
    let reply = handle_text(&env.service, &model, &env.opts, "peu importe")
        .expect("plan draft automatique");
    assert!(reply.contains("T1"), "text: {reply}");
    assert!(reply.contains("proposed plan"), "text: {reply}");
    assert_eq!(model.phases(), vec![AidvPhase::Itemize]);
    assert!(model.calls()[0].1.contains("split the contract into"));
    let draft = fs::read_to_string(env.draft_file(&mission_id)).expect("ticket draft");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).unwrap();
    assert_eq!(draft_json["kind"], "tickets");
    assert_eq!(
        current_mission(env.store.path(), "u1", "c1").as_deref(),
        Some(mission_id.as_str())
    );
}

#[test]
fn texte_en_do_non_confirm_renvoie_un_message_d_aide() {
    let env = Env::new(true);
    let mission_id = "M-do-42";
    let base_sha = GitWorkspace::new(env.repo.path(), GitWriteConfig::default())
        .head_sha()
        .expect("head sha");
    env.service
        .open_ask(mission_id, "demo/repo", "u1", &base_sha)
        .expect("open_ask");
    env.service
        .ask_question(
            mission_id,
            &AskQuestion {
                id: "Q1".to_string(),
                text: "Content?".to_string(),
            },
        )
        .expect("ask_question");
    env.service
        .record_answer(
            mission_id,
            &AskAnswer {
                question_id: "Q1".to_string(),
                answer: "minimal".to_string(),
            },
        )
        .expect("record_answer");
    let contract = hello_contract(mission_id);
    env.service
        .record_contract(mission_id, &contract)
        .expect("record_contract");
    let tickets = parse_tickets(TICKETS_RESPONSE, mission_id, &contract).expect("tickets");
    env.service
        .record_tickets(mission_id, &tickets)
        .expect("record_tickets");
    set_current_mission(env.store.path(), "u1", "c1", mission_id).expect("set current");

    let model = FakeModel::new(&[]);
    let reply = handle_text(&env.service, &model, &env.opts, "bonjour").expect("aide Do");
    assert!(reply.contains("phase Do"), "text: {reply}");
    assert!(reply.contains("yes"), "text: {reply}");
    assert!(
        reply.contains(&format!("/aidv show {mission_id}")),
        "text: {reply}"
    );
    assert!(model.calls().is_empty(), "no model call expected");
    let record = env.service.load(mission_id).expect("Do record");
    assert_eq!(record.state, MissionState::Do);
    assert_eq!(
        current_mission(env.store.path(), "u1", "c1").as_deref(),
        Some(mission_id)
    );
}

#[test]
fn revision_par_texte_long_rejette_le_draft_et_relance_le_modele() {
    let env = Env::new(true);
    let model = FakeModel::new(&[
        ASK_RESPONSE,
        CONTRACT_HELLO_RESPONSE,
        CONTRACT_HELLO_RESPONSE,
    ]);
    handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt").expect("opening");
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("current mission");
    handle_text(&env.service, &model, &env.opts, "a file").expect("Q1 answer");
    let draft_reply = handle_text(&env.service, &model, &env.opts, "minimal").expect("Q2 answer");
    assert!(
        draft_reply.contains("Create the hello.txt file"),
        "{draft_reply}"
    );
    assert!(env.draft_file(&mission_id).exists());

    let revision = "yes but add a criterion";
    let reply = handle_text(&env.service, &model, &env.opts, revision).expect("revision");
    assert!(
        reply.contains(&format!("Revision requested: {revision}")),
        "text: {reply}"
    );
    assert!(reply.contains("Create the hello.txt file"), "text: {reply}");
    let calls = model.calls();
    assert_eq!(calls.len(), 3);
    assert!(
        calls[2]
            .1
            .contains(&format!("Revision requested by the user: {revision}")),
        "prompt: {}",
        calls[2].1
    );
    let record = env.service.load(&mission_id).expect("Ask record");
    assert_eq!(record.state, MissionState::Ask);
    assert!(env.draft_file(&mission_id).exists(), "new draft");
}

#[test]
fn erreur_modele_renvoie_une_erreur_lisible_sans_paniquer() {
    let env = Env::new(true);
    let model = FakeModel::new(&[]);
    let error = handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt")
        .expect_err("empty response queue");
    assert!(!error.is_empty(), "erreur lisible expected");
    assert!(
        current_mission(env.store.path(), "u1", "c1").is_none(),
        "no pointer set without complete mission"
    );

    // Model error in the middle of an active mission: pointer preserved.
    let env = Env::new(true);
    let model = FakeModel::new(&[ASK_RESPONSE]);
    handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt").expect("opening");
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("current mission");
    handle_text(&env.service, &model, &env.opts, "a file").expect("Q1 answer");
    let error = handle_text(&env.service, &model, &env.opts, "minimal")
        .expect_err("empty queue for the contract");
    assert!(!error.is_empty(), "erreur lisible expected");
    assert_eq!(
        current_mission(env.store.path(), "u1", "c1").as_deref(),
        Some(mission_id.as_str()),
        "pointer kept during active mission"
    );
    let record = env.service.load(&mission_id).expect("Ask record");
    assert_eq!(record.state, MissionState::Ask);
    assert_eq!(record.answers.len(), 2, "answers already recorded");
}
