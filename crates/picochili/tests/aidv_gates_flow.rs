//! Integration tests of the Telegram AIDV gates (`/aidv draft`, `/aidv confirm`,
//! `/aidv reject`) and parallel Do launch (`/aidv run`) with a
//! canned `ModelClient` and a real temporary git repository.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use pico_aidv::model::MissionState;
use pico_aidv_run::auto::ModelClient;
use picochili::aidv_flow::{
    answer_record, build_service, confirm_start, draft_start, feature_start, reject_start,
    run_start,
};

const ASK_RESPONSE: &str = r#"{
  "questions": [
    {"id": "Q1", "text": "Which output format do you want?"},
    {"id": "Q2", "text": "Which filter scope?"}
  ]
}"#;

const CONTRACT_RESPONSE: &str = r#"{
  "goal": "Export the filtered results to CSV",
  "decisions": [{"id": "D1", "text": "CSV UTF-8 avec point-virgule"}],
  "exclusions": [],
  "assumptions": [],
  "criteria": [{"id": "AC-01", "text": "Filtered rows are exported to CSV"}],
  "required_checks": [
    {"id": "tests", "description": "La suite de tests passe", "command": "cargo test"}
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
    {"id": "T1", "title": "Implement the CSV export", "depends_on": [], "criteria_ids": ["AC-01"]}
  ]
}"#;

const CODER_HELLO_RESPONSE: &str = r#"{
  "files": [{"path": "hello.txt", "content": "hi"}]
}"#;

/// Canned model: each call consumes the next response from the queue.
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

/// Creates an Ask mission with two asked questions (no answer).
fn create_ask_mission(service: &pico_aidv_run::MissionService, repo: &Path) -> String {
    let ask_model = FakeModel::new(&[ASK_RESPONSE]);
    let text = feature_start(
        service,
        &ask_model,
        "demo/repo",
        "alice",
        repo,
        "Ajouter un export CSV",
    )
    .expect("feature_start");
    assert!(text.contains("Q1"), "text: {text}");
    service.store().list_missions().expect("liste missions")[0].clone()
}

/// Creates an Ask mission with both answers recorded.
fn create_answered_mission(service: &pico_aidv_run::MissionService, repo: &Path) -> String {
    let mission_id = create_ask_mission(service, repo);
    answer_record(service, &mission_id, "Q1", "CSV UTF-8").expect("Q1 answer");
    answer_record(service, &mission_id, "Q2", "Only validated rows").expect("Q2 answer");
    mission_id
}

fn draft_file(store_root: &Path, mission_id: &str) -> std::path::PathBuf {
    store_root.join("drafts").join(format!("{mission_id}.json"))
}

fn reject_file(store_root: &Path, mission_id: &str) -> std::path::PathBuf {
    store_root
        .join("drafts")
        .join(format!("{mission_id}.reject"))
}

#[test]
fn cycle_gated_complet_ask_itemize_do() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    let mission_id = create_answered_mission(&service, repo.path());

    // (1) /aidv draft in phase Ask: contract draft outside the journal.
    let draft_model = FakeModel::new(&[CONTRACT_RESPONSE]);
    let draft_text = draft_start(
        &service,
        store.path(),
        &draft_model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect("draft_start contract");
    assert_eq!(draft_model.prompts().len(), 1);
    assert!(
        draft_model.prompts()[0].contains("write the mission acceptance contract"),
        "contract prompt expected"
    );
    assert!(
        draft_text.contains("Export the filtered results to CSV"),
        "text: {draft_text}"
    );
    assert!(draft_text.contains("D1"), "text: {draft_text}");
    assert!(draft_text.contains("AC-01"), "text: {draft_text}");
    assert!(
        draft_text.contains("Mandatory checks"),
        "text: {draft_text}"
    );
    assert!(draft_text.contains("confirm"), "text: {draft_text}");

    let record = service.load(&mission_id).expect("Ask record");
    assert_eq!(
        record.state,
        MissionState::Ask,
        "draft does not change the state"
    );
    assert!(
        record.contract.is_none(),
        "draft does not write the contract"
    );
    let draft = fs::read_to_string(draft_file(store.path(), &mission_id)).expect("draft");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).expect("draft JSON");
    assert_eq!(draft_json["kind"], "contract");

    // (2) /aidv confirm: contract recorded → Itemize + plan draft.
    let confirm_model = FakeModel::new(&[TICKETS_RESPONSE]);
    let confirm_text = confirm_start(
        &service,
        store.path(),
        &confirm_model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect("confirm_start contract");
    assert_eq!(confirm_model.prompts().len(), 1);
    assert!(
        confirm_model.prompts()[0].contains("split the contract into"),
        "tickets prompt expected"
    );
    assert!(
        confirm_text.contains("Contract recorded (phase Itemize)"),
        "text: {confirm_text}"
    );
    assert!(confirm_text.contains("T1"), "text: {confirm_text}");
    assert!(
        confirm_text.contains(&format!("/aidv confirm {mission_id}")),
        "text: {confirm_text}"
    );

    let record = service.load(&mission_id).expect("Itemize record");
    assert_eq!(record.state, MissionState::Itemize);
    assert_eq!(
        record.contract.as_ref().map(|c| c.goal.as_str()),
        Some("Export the filtered results to CSV")
    );
    assert!(record.tickets.is_empty());
    let draft = fs::read_to_string(draft_file(store.path(), &mission_id)).expect("plan draft");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).expect("draft JSON");
    assert_eq!(draft_json["kind"], "tickets");

    // (3) /aidv confirm of the plan: tickets recorded → Do.
    let no_model = FakeModel::new(&[]);
    let plan_text = confirm_start(&service, store.path(), &no_model, &mission_id, "")
        .expect("confirm_start tickets");
    assert!(
        plan_text.contains("Plan recorded (phase Do)"),
        "text: {plan_text}"
    );
    assert!(
        plan_text.contains(&format!("/aidv run {mission_id}")),
        "text: {plan_text}"
    );

    let record = service.load(&mission_id).expect("Do record");
    assert_eq!(record.state, MissionState::Do);
    assert_eq!(record.tickets.len(), 1);
    assert_eq!(record.tickets[0].id, "T1");
    assert!(
        !draft_file(store.path(), &mission_id).exists(),
        "draft removed"
    );

    // (4) draft_start on mission in Do → readable error.
    let late_err = draft_start(
        &service,
        store.path(),
        &FakeModel::new(&[]),
        &mission_id,
        "",
    )
    .expect_err("draft refused in Do");
    assert!(late_err.contains("plan already recorded"), "{late_err}");
    assert!(
        late_err.contains(&format!("/aidv run {mission_id}")),
        "{late_err}"
    );
}

#[test]
fn draft_sans_reponses_renvoie_une_erreur_claire() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    let mission_id = create_ask_mission(&service, repo.path());
    let model = FakeModel::new(&[]);
    let err = draft_start(
        &service,
        store.path(),
        &model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect_err("draft without answers refused");
    assert!(err.contains("answer the mission"), "{err}");
    assert!(model.prompts().is_empty(), "no model call expected");
    assert!(!draft_file(store.path(), &mission_id).exists());
}

#[test]
fn confirm_sans_draft_renvoie_une_erreur_claire() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    let mission_id = create_answered_mission(&service, repo.path());
    let err = confirm_start(
        &service,
        store.path(),
        &FakeModel::new(&[]),
        &mission_id,
        "",
    )
    .expect_err("confirm without draft refused");
    assert!(err.contains("no draft"), "{err}");
    assert!(err.contains(&format!("/aidv draft {mission_id}")), "{err}");
    let record = service.load(&mission_id).expect("Ask record");
    assert_eq!(record.state, MissionState::Ask);
}

#[test]
fn reject_supprime_le_draft_puis_draft_utilise_la_reason() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    let mission_id = create_answered_mission(&service, repo.path());
    let first_model = FakeModel::new(&[CONTRACT_RESPONSE]);
    draft_start(
        &service,
        store.path(),
        &first_model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect("initial draft");
    assert!(draft_file(store.path(), &mission_id).exists());

    let reject_text =
        reject_start(store.path(), &mission_id, "too vague goal").expect("reject_start");
    assert!(reject_text.contains("Draft rejected"), "{reject_text}");
    assert!(
        !draft_file(store.path(), &mission_id).exists(),
        "draft removed"
    );
    assert!(
        reject_file(store.path(), &mission_id).exists(),
        "reason recorded"
    );

    let err = confirm_start(
        &service,
        store.path(),
        &FakeModel::new(&[]),
        &mission_id,
        "",
    )
    .expect_err("confirm after reject refused");
    assert!(err.contains("no draft"), "{err}");

    // New draft: the rejection reason is injected into the request.
    let second_model = FakeModel::new(&[CONTRACT_RESPONSE]);
    let draft_text = draft_start(
        &service,
        store.path(),
        &second_model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect("draft after reject");
    assert!(draft_text.contains("confirm"), "{draft_text}");
    assert!(
        second_model.prompts()[0].contains("Revision requested by the user: too vague goal"),
        "prompt: {}",
        second_model.prompts()[0]
    );
    assert!(draft_file(store.path(), &mission_id).exists(), "new draft");
    assert!(
        !reject_file(store.path(), &mission_id).exists(),
        "reason consumed then removed"
    );

    // reject without draft → error.
    reject_start(store.path(), &mission_id, "already rejected").expect("reject with present draft");
    let err =
        reject_start(store.path(), &mission_id, "").expect_err("reject without draft refused");
    assert!(err.contains("no draft"), "{err}");
}

#[test]
fn run_start_bout_en_bout_verifie_la_mission() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    // A single sequential fake: Ask → contract → tickets → coder.
    let model = FakeModel::new(&[
        ASK_RESPONSE,
        CONTRACT_HELLO_RESPONSE,
        TICKETS_RESPONSE,
        CODER_HELLO_RESPONSE,
    ]);
    let text = feature_start(
        &service,
        &model,
        "demo/repo",
        "alice",
        repo.path(),
        "Create hello.txt",
    )
    .expect("feature_start");
    assert!(text.contains("Q1"), "{text}");
    let mission_id = service.store().list_missions().expect("liste missions")[0].clone();
    answer_record(&service, &mission_id, "Q1", "Minimal content").expect("Q1 answer");
    answer_record(&service, &mission_id, "Q2", "Single file").expect("Q2 answer");

    draft_start(
        &service,
        store.path(),
        &model,
        &mission_id,
        "Create hello.txt",
    )
    .expect("contract draft");
    confirm_start(&service, store.path(), &model, &mission_id, "").expect("confirm contract");
    confirm_start(&service, store.path(), &model, &mission_id, "").expect("confirm plan");

    let record = service.load(&mission_id).expect("Do record");
    assert_eq!(record.state, MissionState::Do);

    let run_text = run_start(&service, &model, &mission_id, 1).expect("run_start");
    assert!(
        run_text.contains("Verified") || run_text.contains("verified"),
        "text: {run_text}"
    );
    assert!(run_text.contains("wave 1"), "text: {run_text}");
    assert!(run_text.contains("Final SHA"), "text: {run_text}");
    assert!(run_text.contains("accepted [T1]"), "text: {run_text}");
    assert_eq!(model.prompts().len(), 4, "only the coder prompt extra");

    let record = service.load(&mission_id).expect("record endal");
    assert_eq!(record.state, MissionState::Verified);
}

#[test]
fn run_start_sur_mission_en_ask_renvoie_une_erreur_lisible() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    let mission_id = create_ask_mission(&service, repo.path());
    let err =
        run_start(&service, &FakeModel::new(&[]), &mission_id, 1).expect_err("run refused in Ask");
    assert!(err.contains("Do"), "{err}");
    assert!(err.contains("Ask"), "{err}");
    let record = service.load(&mission_id).expect("Ask record");
    assert_eq!(record.state, MissionState::Ask);
}
