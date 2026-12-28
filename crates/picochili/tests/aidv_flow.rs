//! Test d'intégration du flux AIDV Telegram : `/feature` (Ask), `/aidv answer`
//! et `/aidv go` (Itemize → Do) avec un `ModelClient` cané et un vrai dépôt
//! git temporaire sur le store de missions.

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
    {"id": "Q1", "text": "Quel format de sortie veux-tu ?"},
    {"id": "Q2", "text": "Quel périmètre de filtres ?"}
  ]
}"#;

const CONTRACT_RESPONSE: &str = r#"{
  "goal": "Exporter les résultats filtrés en CSV",
  "decisions": [{"id": "D1", "text": "CSV UTF-8 avec point-virgule"}],
  "exclusions": [],
  "assumptions": [],
  "criteria": [{"id": "AC-01", "text": "Les lignes filtrées sont exportées en CSV"}],
  "required_checks": [
    {"id": "tests", "description": "La suite de tests passe", "command": "cargo test"}
  ]
}"#;

const TICKETS_RESPONSE: &str = r#"{
  "tickets": [
    {"id": "T1", "title": "Implémenter l'export CSV", "depends_on": [], "criteria_ids": ["AC-01"]}
  ]
}"#;

/// Modèle cané : chaque appel consomme la prochaine réponse de la file.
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

fn init_repo(repo: &Path) {
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Test"]);
    fs::write(repo.join("README.md"), "# dépôt de test AIDV\n").unwrap();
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

    // (1) /feature : Ask par le modèle, 2 questions enregistrées.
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
        "id de mission invalide: {mission_id}"
    );
    assert!(text.contains(&mission_id), "texte: {text}");
    assert!(text.contains("Q1"), "texte: {text}");
    assert!(text.contains("Q2"), "texte: {text}");
    assert!(text.contains("/aidv answer"), "texte: {text}");
    assert!(text.contains("/aidv go"), "texte: {text}");

    let record = service.load(&mission_id).expect("record Ask");
    assert_eq!(record.state, MissionState::Ask);
    assert_eq!(record.questions.len(), 2);
    assert_eq!(record.questions[0].id, "Q1");
    assert_eq!(record.questions[1].id, "Q2");
    assert!(record.contract.is_none());
    assert!(record.tickets.is_empty());

    // (2) /aidv answer : Q1 puis Q2, avec question inconnue refusée sans écriture.
    let first = answer_record(&service, &mission_id, "Q1", "CSV UTF-8").expect("réponse Q1");
    assert!(first.contains("Réponse enregistrée"), "{first}");
    assert!(first.contains("Q2"), "{first}");

    let second =
        answer_record(&service, &mission_id, "Q2", "Uniquement les lignes validées")
            .expect("réponse Q2");
    assert!(second.contains("Toutes les questions sont répondues"), "{second}");
    assert!(second.contains(&format!("/aidv go {mission_id}")), "{second}");

    let journal = store.path().join("missions").join(format!("{mission_id}.jsonl"));
    let before = fs::read(&journal).expect("journal présent");
    let err = answer_record(&service, &mission_id, "Q99", "inconnue")
        .expect_err("question inconnue refusée");
    assert!(err.contains("Q99"), "{err}");
    let after = fs::read(&journal).expect("journal toujours présent");
    assert_eq!(before, after, "une réponse refusée ne doit rien écrire");

    let record = service.load(&mission_id).expect("record après réponses");
    assert_eq!(record.answers.len(), 2);
    assert_eq!(record.state, MissionState::Ask);

    // (3) /aidv go : Itemize par le modèle (contrat + tickets) → Do.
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
        itemize_model.prompts()[0].contains("rédiger le contrat"),
        "prompt contrat attendu"
    );
    assert!(
        itemize_model.prompts()[1].contains("découper le contrat"),
        "prompt tickets attendu"
    );
    assert!(
        go_text.contains("Exporter les résultats filtrés en CSV"),
        "texte: {go_text}"
    );
    assert!(go_text.contains("Révision: 1"), "texte: {go_text}");
    assert!(go_text.contains("T1"), "texte: {go_text}");
    assert!(go_text.contains("Implémenter l'export CSV"), "texte: {go_text}");
    assert!(go_text.contains("AC-01"), "texte: {go_text}");
    assert!(go_text.contains("Do"), "texte: {go_text}");

    let record = service.load(&mission_id).expect("record après itemize");
    assert_eq!(record.state, MissionState::Do);
    let contract = record.contract.as_ref().expect("contrat présent");
    assert_eq!(contract.revision, 1);
    assert_eq!(contract.goal, "Exporter les résultats filtrés en CSV");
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
    .expect_err("dépôt non git refusé");
    assert!(err.contains("dépôt git introuvable"), "{err}");
}