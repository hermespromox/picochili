//! Tests d'intégration des gates AIDV Telegram (`/aidv draft`, `/aidv confirm`,
//! `/aidv reject`) et du lancement du Do parallèle (`/aidv run`) avec un
//! `ModelClient` cané et un vrai dépôt git temporaire.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use pico_aidv::model::MissionState;
use pico_aidv_run::auto::ModelClient;
use picochili::aidv_flow::{
    answer_record, build_service, confirm_start, draft_start, feature_start, reject_start, run_start,
};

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

const CONTRACT_HELLO_RESPONSE: &str = r#"{
  "goal": "Créer le fichier hello.txt",
  "decisions": [{"id": "D1", "text": "Contenu minimal"}],
  "exclusions": [],
  "assumptions": [],
  "criteria": [{"id": "AC-01", "text": "hello.txt existe"}],
  "required_checks": [
    {"id": "tests", "description": "hello.txt existe", "command": "test -f hello.txt"}
  ]
}"#;

const TICKETS_RESPONSE: &str = r#"{
  "tickets": [
    {"id": "T1", "title": "Implémenter l'export CSV", "depends_on": [], "criteria_ids": ["AC-01"]}
  ]
}"#;

const CODER_HELLO_RESPONSE: &str = r#"{
  "files": [{"path": "hello.txt", "content": "hi"}]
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
    git(repo, &["add", "README.md"]);
    git(repo, &["commit", "-q", "-m", "commit initial"]);
}

/// Crée une mission Ask avec deux questions posées (aucune réponse).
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
    assert!(text.contains("Q1"), "texte: {text}");
    service.store().list_missions().expect("liste missions")[0].clone()
}

/// Crée une mission Ask avec les deux réponses enregistrées.
fn create_answered_mission(service: &pico_aidv_run::MissionService, repo: &Path) -> String {
    let mission_id = create_ask_mission(service, repo);
    answer_record(service, &mission_id, "Q1", "CSV UTF-8").expect("réponse Q1");
    answer_record(service, &mission_id, "Q2", "Uniquement les lignes validées")
        .expect("réponse Q2");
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

    // (1) /aidv draft en phase Ask : brouillon de contrat hors journal.
    let draft_model = FakeModel::new(&[CONTRACT_RESPONSE]);
    let draft_text = draft_start(
        &service,
        store.path(),
        &draft_model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect("draft_start contrat");
    assert_eq!(draft_model.prompts().len(), 1);
    assert!(
        draft_model.prompts()[0].contains("rédiger le contrat"),
        "prompt contrat attendu"
    );
    assert!(
        draft_text.contains("Exporter les résultats filtrés en CSV"),
        "texte: {draft_text}"
    );
    assert!(draft_text.contains("D1"), "texte: {draft_text}");
    assert!(draft_text.contains("AC-01"), "texte: {draft_text}");
    assert!(draft_text.contains("Contrôles"), "texte: {draft_text}");
    assert!(draft_text.contains("confirm"), "texte: {draft_text}");

    let record = service.load(&mission_id).expect("record Ask");
    assert_eq!(record.state, MissionState::Ask, "draft ne change pas l'état");
    assert!(record.contract.is_none(), "draft n'écrit pas le contrat");
    let draft = fs::read_to_string(draft_file(store.path(), &mission_id)).expect("brouillon");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).expect("JSON brouillon");
    assert_eq!(draft_json["kind"], "contract");

    // (2) /aidv confirm : contrat enregistré → Itemize + brouillon de plan.
    let confirm_model = FakeModel::new(&[TICKETS_RESPONSE]);
    let confirm_text = confirm_start(
        &service,
        store.path(),
        &confirm_model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect("confirm_start contrat");
    assert_eq!(confirm_model.prompts().len(), 1);
    assert!(
        confirm_model.prompts()[0].contains("découper le contrat"),
        "prompt tickets attendu"
    );
    assert!(
        confirm_text.contains("Contrat enregistré (phase Itemize)"),
        "texte: {confirm_text}"
    );
    assert!(confirm_text.contains("T1"), "texte: {confirm_text}");
    assert!(
        confirm_text.contains(&format!("/aidv confirm {mission_id}")),
        "texte: {confirm_text}"
    );

    let record = service.load(&mission_id).expect("record Itemize");
    assert_eq!(record.state, MissionState::Itemize);
    assert_eq!(
        record.contract.as_ref().map(|c| c.goal.as_str()),
        Some("Exporter les résultats filtrés en CSV")
    );
    assert!(record.tickets.is_empty());
    let draft = fs::read_to_string(draft_file(store.path(), &mission_id)).expect("brouillon plan");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).expect("JSON brouillon");
    assert_eq!(draft_json["kind"], "tickets");

    // (3) /aidv confirm du plan : tickets enregistrés → Do.
    let no_model = FakeModel::new(&[]);
    let plan_text = confirm_start(&service, store.path(), &no_model, &mission_id, "")
        .expect("confirm_start tickets");
    assert!(
        plan_text.contains("Plan enregistré (phase Do)"),
        "texte: {plan_text}"
    );
    assert!(
        plan_text.contains(&format!("/aidv run {mission_id}")),
        "texte: {plan_text}"
    );

    let record = service.load(&mission_id).expect("record Do");
    assert_eq!(record.state, MissionState::Do);
    assert_eq!(record.tickets.len(), 1);
    assert_eq!(record.tickets[0].id, "T1");
    assert!(!draft_file(store.path(), &mission_id).exists(), "brouillon supprimé");

    // (4) draft_start sur mission en Do → erreur lisible.
    let late_err = draft_start(&service, store.path(), &FakeModel::new(&[]), &mission_id, "")
        .expect_err("draft refusé en Do");
    assert!(late_err.contains("plan déjà enregistré"), "{late_err}");
    assert!(late_err.contains(&format!("/aidv run {mission_id}")), "{late_err}");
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
    let err = draft_start(&service, store.path(), &model, &mission_id, "Ajouter un export CSV")
        .expect_err("draft sans réponses refusé");
    assert!(err.contains("réponds d'abord aux questions"), "{err}");
    assert!(model.prompts().is_empty(), "aucun appel modèle attendu");
    assert!(!draft_file(store.path(), &mission_id).exists());
}

#[test]
fn confirm_sans_brouillon_renvoie_une_erreur_claire() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    let mission_id = create_answered_mission(&service, repo.path());
    let err = confirm_start(&service, store.path(), &FakeModel::new(&[]), &mission_id, "")
        .expect_err("confirm sans brouillon refusé");
    assert!(err.contains("aucun brouillon"), "{err}");
    assert!(err.contains(&format!("/aidv draft {mission_id}")), "{err}");
    let record = service.load(&mission_id).expect("record Ask");
    assert_eq!(record.state, MissionState::Ask);
}

#[test]
fn reject_supprime_le_brouillon_puis_draft_utilise_la_raison() {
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
    .expect("draft initial");
    assert!(draft_file(store.path(), &mission_id).exists());

    let reject_text = reject_start(store.path(), &mission_id, "objectif trop vague")
        .expect("reject_start");
    assert!(reject_text.contains("Brouillon rejeté"), "{reject_text}");
    assert!(!draft_file(store.path(), &mission_id).exists(), "brouillon supprimé");
    assert!(reject_file(store.path(), &mission_id).exists(), "raison enregistrée");

    let err = confirm_start(&service, store.path(), &FakeModel::new(&[]), &mission_id, "")
        .expect_err("confirm après reject refusé");
    assert!(err.contains("aucun brouillon"), "{err}");

    // Nouveau draft : la raison de rejet est injectée dans la demande.
    let second_model = FakeModel::new(&[CONTRACT_RESPONSE]);
    let draft_text = draft_start(
        &service,
        store.path(),
        &second_model,
        &mission_id,
        "Ajouter un export CSV",
    )
    .expect("draft après reject");
    assert!(draft_text.contains("confirm"), "{draft_text}");
    assert!(
        second_model.prompts()[0]
            .contains("Révision demandée par l'utilisateur : objectif trop vague"),
        "prompt: {}",
        second_model.prompts()[0]
    );
    assert!(draft_file(store.path(), &mission_id).exists(), "nouveau brouillon");
    assert!(
        !reject_file(store.path(), &mission_id).exists(),
        "raison consommée puis supprimée"
    );

    // reject sans brouillon → erreur.
    reject_start(store.path(), &mission_id, "déjà rejeté").expect("reject brouillon présent");
    let err = reject_start(store.path(), &mission_id, "")
        .expect_err("reject sans brouillon refusé");
    assert!(err.contains("aucun brouillon"), "{err}");
}

#[test]
fn run_start_bout_en_bout_verifie_la_mission() {
    let repo = tempfile::tempdir().unwrap();
    let wt = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    init_repo(repo.path());
    let service = build_service(store.path(), repo.path(), wt.path()).expect("service AIDV");

    // Un seul fake séquentiel : Ask → contrat → tickets → coder.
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
        "Créer hello.txt",
    )
    .expect("feature_start");
    assert!(text.contains("Q1"), "{text}");
    let mission_id = service.store().list_missions().expect("liste missions")[0].clone();
    answer_record(&service, &mission_id, "Q1", "Contenu minimal").expect("réponse Q1");
    answer_record(&service, &mission_id, "Q2", "Un seul fichier").expect("réponse Q2");

    draft_start(&service, store.path(), &model, &mission_id, "Créer hello.txt")
        .expect("draft contrat");
    confirm_start(&service, store.path(), &model, &mission_id, "").expect("confirm contrat");
    confirm_start(&service, store.path(), &model, &mission_id, "").expect("confirm plan");

    let record = service.load(&mission_id).expect("record Do");
    assert_eq!(record.state, MissionState::Do);

    let run_text = run_start(&service, &model, &mission_id, 1).expect("run_start");
    assert!(
        run_text.contains("Verified") || run_text.contains("vérifiée"),
        "texte: {run_text}"
    );
    assert!(run_text.contains("vague 1"), "texte: {run_text}");
    assert!(run_text.contains("SHA final"), "texte: {run_text}");
    assert!(
        run_text.contains("acceptés [T1]"),
        "texte: {run_text}"
    );
    assert_eq!(model.prompts().len(), 4, "seul le prompt coder en plus");

    let record = service.load(&mission_id).expect("record final");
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
    let err = run_start(&service, &FakeModel::new(&[]), &mission_id, 1)
        .expect_err("run refusé en Ask");
    assert!(err.contains("Do"), "{err}");
    assert!(err.contains("Ask"), "{err}");
    let record = service.load(&mission_id).expect("record Ask");
    assert_eq!(record.state, MissionState::Ask);
}