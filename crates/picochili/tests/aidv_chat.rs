//! Tests d'intégration de la conversation AIDV naturelle (`aidv_chat`) :
//! une question à la fois, gates par intention, révision par texte libre,
//! enchaînement sans gates, avis Verify et pointeur de mission active.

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
    {"id": "Q1", "text": "Quel format de sortie veux-tu ?"},
    {"id": "Q2", "text": "Quel périmètre de filtres ?"}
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
    {"id": "T1", "title": "Implémenter hello.txt", "depends_on": [], "criteria_ids": ["AC-01"]}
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

/// Modèle par phase cané : chaque appel consomme la prochaine réponse et
/// enregistre la phase vue + le prompt.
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
        self.calls
            .lock()
            .unwrap()
            .push((phase, prompt.to_string()));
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

struct Env {
    repo: TempDir,
    worktree: TempDir,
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
            worktree,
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
        goal: "Créer le fichier hello.txt".to_string(),
        decisions: vec![Decision {
            id: "D1".to_string(),
            text: "Contenu minimal".to_string(),
        }],
        exclusions: Vec::new(),
        assumptions: Vec::new(),
        criteria: vec![Criterion {
            id: "AC-01".to_string(),
            text: "hello.txt existe".to_string(),
        }],
        required_checks: vec![RequiredCheck {
            id: "tests".to_string(),
            description: "hello.txt existe".to_string(),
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
    ] {
        assert_eq!(
            detect_intent(confirm),
            ChatIntent::Confirm,
            "texte: {confirm:?}"
        );
    }

    for reject in [
        "non",
        "Non !",
        "no",
        "rejette",
        "Réjette.",
        "rejeter",
        "annule",
        "stop",
        "attends",
        "pas",
    ] {
        assert_eq!(
            detect_intent(reject),
            ChatIntent::Reject,
            "texte: {reject:?}"
        );
    }

    for other in [
        "oui mais ajoute un critère",
        "ok mais change le format",
        "non, plutôt autre chose",
        "",
        "   ",
        "bonjour",
        "peux-tu préciser ?",
    ] {
        assert_eq!(
            detect_intent(other),
            ChatIntent::Other,
            "texte: {other:?}"
        );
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

    // Les autres clés du JSON sont préservées lors d'une écriture.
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

    // Fichier corrompu : lecture → None (sans panique), écriture → OK.
    fs::write(&path, b"{pas du json").unwrap();
    assert!(current_mission(store.path(), "u1", "c1").is_none());
    set_current_mission(store.path(), "u1", "c1", "M5").unwrap();
    assert_eq!(
        current_mission(store.path(), "u1", "c1").as_deref(),
        Some("M5")
    );

    // Absence de fichier : clear est un no-op réussi.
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

    // (1) Première demande → mission Ask + Q1 seulement.
    let r1 = handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt")
        .expect("ouverture de mission");
    assert!(r1.contains("Mission "), "texte: {r1}");
    assert!(r1.contains("ouverte"), "texte: {r1}");
    assert!(r1.contains("Question 1/2"), "texte: {r1}");
    assert!(r1.contains("Quel format de sortie"), "texte: {r1}");
    assert!(
        !r1.contains("Quel périmètre de filtres"),
        "Q2 ne doit pas encore être affichée: {r1}"
    );
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("mission courante");
    assert!(mission_id.starts_with("M-"), "id: {mission_id}");
    assert!(mission_id.ends_with("-42"), "id: {mission_id}");
    let record = env.service.load(&mission_id).expect("record Ask");
    assert_eq!(record.state, MissionState::Ask);
    assert_eq!(record.questions.len(), 2);
    assert!(record.answers.is_empty());

    // (2) Réponse à Q1 → Q2.
    let r2 = handle_text(&env.service, &model, &env.opts, "tous les résultats filtrés")
        .expect("réponse Q1");
    assert!(r2.contains("Question 2/2"), "texte: {r2}");
    assert!(r2.contains("Quel périmètre de filtres"), "texte: {r2}");
    let record = env.service.load(&mission_id).expect("record Ask");
    assert_eq!(record.answers.len(), 1);
    assert_eq!(record.answers[0].question_id, "Q1");

    // (3) Réponse à Q2 → toutes répondues → brouillon de contrat.
    let r3 = handle_text(&env.service, &model, &env.opts, "avec le droit existant")
        .expect("dernière réponse");
    assert!(r3.contains("Toutes les questions ont une réponse"), "texte: {r3}");
    assert!(r3.contains("Créer le fichier hello.txt"), "texte: {r3}");
    assert!(r3.contains("AC-01"), "texte: {r3}");
    assert!(r3.contains("confirm"), "texte: {r3}");
    let record = env.service.load(&mission_id).expect("record Ask");
    assert_eq!(record.state, MissionState::Ask);
    assert_eq!(record.answers.len(), 2);
    assert!(record.contract.is_none(), "brouillon hors journal");
    let draft = fs::read_to_string(env.draft_file(&mission_id)).expect("brouillon contrat");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).unwrap();
    assert_eq!(draft_json["kind"], "contract");
    assert_eq!(
        model.phases(),
        vec![AidvPhase::Ask, AidvPhase::Ask],
        "questions puis contrat"
    );
    let calls = model.calls();
    assert!(calls[0].1.contains("Pose entre 1 et 5 questions"), "prompt Ask");
    assert!(calls[1].1.contains("rédiger le contrat"), "prompt contrat");

    // (4) « oui » → confirm_start contrat → Itemize + brouillon tickets.
    let r4 = handle_text(&env.service, &model, &env.opts, "oui").expect("confirm contrat");
    assert!(r4.contains("Contrat enregistré (phase Itemize)"), "texte: {r4}");
    assert!(r4.contains("T1"), "texte: {r4}");
    let record = env.service.load(&mission_id).expect("record Itemize");
    assert_eq!(record.state, MissionState::Itemize);
    assert!(record.contract.is_some());
    assert!(record.tickets.is_empty());
    let draft = fs::read_to_string(env.draft_file(&mission_id)).expect("brouillon tickets");
    let draft_json: serde_json::Value = serde_json::from_str(&draft).unwrap();
    assert_eq!(draft_json["kind"], "tickets");
    assert_eq!(
        model.phases(),
        vec![AidvPhase::Ask, AidvPhase::Ask, AidvPhase::Itemize]
    );
    assert!(
        model.calls()[2].1.contains("découper le contrat"),
        "prompt tickets"
    );

    // (5) « oui » → plan enregistré (Do), run + avis Verify → Verified.
    let r5 = handle_text(&env.service, &model, &env.opts, "oui").expect("confirm plan + run");
    assert!(r5.contains("Verified"), "texte: {r5}");
    assert!(r5.contains("Avis indépendant (phase Verify)"), "texte: {r5}");
    assert!(r5.contains("approve=true"), "texte: {r5}");
    let record = env.service.load(&mission_id).expect("record Verified");
    assert_eq!(record.state, MissionState::Verified);
    assert_eq!(record.tickets.len(), 1);
    assert_eq!(record.tickets[0].id, "T1");
    assert!(!env.draft_file(&mission_id).exists(), "brouillon consommé");
    assert!(
        current_mission(env.store.path(), "u1", "c1").is_none(),
        "pointeur effacé après livraison"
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
    assert!(calls[4].1.contains("arbitre de vérification"), "prompt Verify");

    // (6) Message suivant → nouvelle mission avec un id différent.
    let model2 = FakeModel::new(&[ASK_RESPONSE]);
    let r6 = handle_text(&env.service, &model2, &env.opts, "Nouvelle demande d'export")
        .expect("nouvelle mission");
    assert!(r6.contains("Mission "), "texte: {r6}");
    assert!(r6.contains("ouverte"), "texte: {r6}");
    assert!(r6.contains("Question 1/2"), "texte: {r6}");
    let second_id = current_mission(env.store.path(), "u1", "c1").expect("nouvelle mission");
    assert_ne!(second_id, mission_id);
    let record = env.service.load(&second_id).expect("record nouvelle mission");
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

    let r1 = handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt")
        .expect("demande");
    assert!(r1.contains("Question 1/2"), "texte: {r1}");
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("mission courante");

    let r2 = handle_text(&env.service, &model, &env.opts, "tous les résultats filtrés")
        .expect("réponse Q1");
    assert!(r2.contains("Question 2/2"), "texte: {r2}");

    // Troisième message = dernière réponse : contrat → tickets → Do → Verify.
    let r3 = handle_text(&env.service, &model, &env.opts, "avec le droit existant")
        .expect("enchaînement sans gates");
    assert!(r3.contains("Toutes les questions ont une réponse"), "texte: {r3}");
    assert!(r3.contains("Créer le fichier hello.txt"), "texte: {r3}");
    assert!(r3.contains("T1"), "texte: {r3}");
    assert!(r3.contains("Verified"), "texte: {r3}");
    assert!(r3.contains("Avis indépendant (phase Verify)"), "texte: {r3}");
    let record = env.service.load(&mission_id).expect("record final");
    assert_eq!(record.state, MissionState::Verified);
    assert!(
        current_mission(env.store.path(), "u1", "c1").is_none(),
        "pointeur effacé"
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
fn mission_itemize_sans_brouillon_genere_le_plan_automatiquement() {
    let env = Env::new(true);
    let ask_model = FakeModel::new(&[ASK_RESPONSE]);
    handle_text(&env.service, &ask_model, &env.opts, "Créer hello.txt").expect("ouverture");
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("mission courante");

    // Contrat enregistré directement au journal, sans brouillon de plan.
    env.service
        .record_contract(&mission_id, &hello_contract(&mission_id))
        .expect("record_contract");
    let record = env.service.load(&mission_id).expect("record Itemize");
    assert_eq!(record.state, MissionState::Itemize);
    assert!(!env.draft_file(&mission_id).exists());

    let model = FakeModel::new(&[TICKETS_RESPONSE]);
    let reply = handle_text(&env.service, &model, &env.opts, "peu importe")
        .expect("draft plan automatique");
    assert!(reply.contains("T1"), "texte: {reply}");
    assert!(reply.contains("plan proposé"), "texte: {reply}");
    assert_eq!(model.phases(), vec![AidvPhase::Itemize]);
    assert!(model.calls()[0].1.contains("découper le contrat"));
    let draft = fs::read_to_string(env.draft_file(&mission_id)).expect("brouillon tickets");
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
                text: "Contenu ?".to_string(),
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
    assert!(reply.contains("phase Do"), "texte: {reply}");
    assert!(reply.contains("oui"), "texte: {reply}");
    assert!(reply.contains(&format!("/aidv show {mission_id}")), "texte: {reply}");
    assert!(model.calls().is_empty(), "aucun appel modèle attendu");
    let record = env.service.load(mission_id).expect("record Do");
    assert_eq!(record.state, MissionState::Do);
    assert_eq!(
        current_mission(env.store.path(), "u1", "c1").as_deref(),
        Some(mission_id)
    );
}

#[test]
fn revision_par_texte_long_rejette_le_brouillon_et_relance_le_modele() {
    let env = Env::new(true);
    let model = FakeModel::new(&[
        ASK_RESPONSE,
        CONTRACT_HELLO_RESPONSE,
        CONTRACT_HELLO_RESPONSE,
    ]);
    handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt").expect("ouverture");
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("mission courante");
    handle_text(&env.service, &model, &env.opts, "un fichier").expect("réponse Q1");
    let draft_reply =
        handle_text(&env.service, &model, &env.opts, "minimal").expect("réponse Q2");
    assert!(draft_reply.contains("Créer le fichier hello.txt"), "{draft_reply}");
    assert!(env.draft_file(&mission_id).exists());

    let revision = "oui mais ajoute un critère";
    let reply = handle_text(&env.service, &model, &env.opts, revision).expect("révision");
    assert!(
        reply.contains(&format!("Révision demandée : {revision}")),
        "texte: {reply}"
    );
    assert!(reply.contains("Créer le fichier hello.txt"), "texte: {reply}");
    let calls = model.calls();
    assert_eq!(calls.len(), 3);
    assert!(
        calls[2].1.contains(&format!(
            "Révision demandée par l'utilisateur : {revision}"
        )),
        "prompt: {}",
        calls[2].1
    );
    let record = env.service.load(&mission_id).expect("record Ask");
    assert_eq!(record.state, MissionState::Ask);
    assert!(env.draft_file(&mission_id).exists(), "nouveau brouillon");
}

#[test]
fn erreur_modele_renvoie_une_erreur_lisible_sans_paniquer() {
    let env = Env::new(true);
    let model = FakeModel::new(&[]);
    let error = handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt")
        .expect_err("file de réponses vide");
    assert!(!error.is_empty(), "erreur lisible attendue");
    assert!(
        current_mission(env.store.path(), "u1", "c1").is_none(),
        "aucun pointeur posé sans mission complète"
    );

    // Erreur modèle au milieu d'une mission active : pointeur conservé.
    let env = Env::new(true);
    let model = FakeModel::new(&[ASK_RESPONSE]);
    handle_text(&env.service, &model, &env.opts, "Ajoute hello.txt").expect("ouverture");
    let mission_id = current_mission(env.store.path(), "u1", "c1").expect("mission courante");
    handle_text(&env.service, &model, &env.opts, "un fichier").expect("réponse Q1");
    let error = handle_text(&env.service, &model, &env.opts, "minimal")
        .expect_err("file vide pour le contrat");
    assert!(!error.is_empty(), "erreur lisible attendue");
    assert_eq!(
        current_mission(env.store.path(), "u1", "c1").as_deref(),
        Some(mission_id.as_str()),
        "pointeur conservé pendant la mission active"
    );
    let record = env.service.load(&mission_id).expect("record Ask");
    assert_eq!(record.state, MissionState::Ask);
    assert_eq!(record.answers.len(), 2, "réponses déjà enregistrées");
}