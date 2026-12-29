//! Integration test of the Telegram AIDV flow: `/feature` (Ask), `/aidv answer`
//! and `/aidv go` (Itemize → Do) with a canned `ModelClient` and a real
//! temporary git repository on the mission store.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use pico_aidv::model::MissionState;
use pico_aidv_run::auto::ModelClient;
use picochili::aidv_flow::{answer_record, build_service, feature_start, itemize_start};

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

const TICKETS_RESPONSE: &str = r#"{
  "tickets": [
    {"id": "T1", "title": "Implement the CSV export", "depends_on": [], "criteria_ids": ["AC-01"]}
  ]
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
    fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    git(repo, &["add", "README.md", "Cargo.toml"]);
    git(repo, &["commit", "-q", "-m", "commit initial"]);
}

#[test]
fn feature_ask_answer_puis_itemize_vers_do() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());

    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    // (1) /feature: Ask by the model, 2 questions recorded.
    let ask_model = FakeModel::new(&[ASK_RESPONSE]);
    let text = feature_start(
        &service,
        &ask_model,
        "demo/repo",
        "alice",
        repo.path(),
        "Ajouter un export CSV",
    )
    .expect("feature_start");
    assert_eq!(ask_model.prompts().len(), 1);

    let missions = service.store().list_missions().expect("liste missions");
    assert_eq!(missions.len(), 1);
    let mission_id = missions[0].clone();
    assert!(
        mission_id.len() <= 64
            && mission_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "id de mission invalid: {mission_id}"
    );
    assert!(text.contains(&mission_id), "text: {text}");
    assert!(text.contains("Q1"), "text: {text}");
    assert!(text.contains("Q2"), "text: {text}");
    assert!(text.contains("/aidv answer"), "text: {text}");
    assert!(text.contains("/aidv go"), "text: {text}");

    let record = service.load(&mission_id).expect("Ask record");
    assert_eq!(record.state, MissionState::Ask);
    assert_eq!(record.questions.len(), 2);
    assert_eq!(record.questions[0].id, "Q1");
    assert_eq!(record.questions[1].id, "Q2");
    assert!(record.contract.is_none());
    assert!(record.tickets.is_empty());

    // (2) /aidv answer: Q1 then Q2, with unknown question refused without write.
    let first = answer_record(&service, &mission_id, "Q1", "CSV UTF-8").expect("Q1 answer");
    assert!(first.contains("Answer recorded"), "{first}");
    assert!(first.contains("Q2"), "{first}");

    let second =
        answer_record(&service, &mission_id, "Q2", "Only validated rows").expect("Q2 answer");
    assert!(second.contains("All questions are answered"), "{second}");
    assert!(
        second.contains(&format!("/aidv go {mission_id}")),
        "{second}"
    );

    let journal = store
        .path()
        .join("missions")
        .join(format!("{mission_id}.jsonl"));
    let before = fs::read(&journal).expect("journal present");
    let err = answer_record(&service, &mission_id, "Q99", "inconnue")
        .expect_err("unknown question refused");
    assert!(err.contains("Q99"), "{err}");
    let after = fs::read(&journal).expect("journal still present");
    assert_eq!(before, after, "a refused answer must write nothing");

    let record = service.load(&mission_id).expect("record after answers");
    assert_eq!(record.answers.len(), 2);
    assert_eq!(record.state, MissionState::Ask);

    // (3) /aidv go: Itemize by the model (contract + tickets) → Do.
    let itemize_model = FakeModel::new(&[CONTRACT_RESPONSE, TICKETS_RESPONSE]);
    let go_text = itemize_start(
        &service,
        &itemize_model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect("itemize_start");
    assert_eq!(itemize_model.prompts().len(), 2);
    assert!(
        itemize_model.prompts()[0].contains("write the mission acceptance contract"),
        "contract prompt expected"
    );
    assert!(
        itemize_model.prompts()[1].contains("split the contract into"),
        "tickets prompt expected"
    );
    assert!(
        go_text.contains("Export the filtered results to CSV"),
        "text: {go_text}"
    );
    assert!(go_text.contains("Revision: 1"), "text: {go_text}");
    assert!(go_text.contains("T1"), "text: {go_text}");
    assert!(
        go_text.contains("Implement the CSV export"),
        "text: {go_text}"
    );
    assert!(go_text.contains("AC-01"), "text: {go_text}");
    assert!(go_text.contains("Do"), "text: {go_text}");

    let record = service.load(&mission_id).expect("record after itemize");
    assert_eq!(record.state, MissionState::Do);
    let contract = record.contract.as_ref().expect("contract present");
    assert_eq!(contract.revision, 1);
    assert_eq!(contract.goal, "Export the filtered results to CSV");
    assert_eq!(record.tickets.len(), 1);
    assert_eq!(record.tickets[0].id, "T1");
}

#[test]
fn feature_sur_depot_non_git_renvoie_une_erreur_claire() {
    let not_repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let service = build_service(store.path(), not_repo.path(), wt.path()).expect("service AIDV");

    let model = FakeModel::new(&[ASK_RESPONSE]);
    let err = feature_start(
        &service,
        &model,
        "demo/repo",
        "alice",
        not_repo.path(),
        "Ajouter un export CSV",
    )
    .expect_err("non-git repository refused");
    assert!(err.contains("git repository not found"), "{err}");
}
