//! Tests du Coder LLM protocole « fichiers » : parsing des éditions JSON,
//! listing du worktree, prompt et écriture dans le worktree via un faux
//! `ModelClient`.

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use pico_aidv::model::{Ticket, TicketState};
use pico_aidv_run::auto::ModelClient;
use pico_aidv_run::coder::{CoderContext, TicketCoder};
use pico_aidv_run::draft::DraftError;
use pico_aidv_run::llmcoder::{
    coder_prompt, list_worktree_files, parse_file_edits, LlmCoder,
};
use tempfile::TempDir;

/// Faux client modèle : réponses canées dans l'ordre et prompts enregistrés.
struct FakeModel {
    responses: Mutex<VecDeque<Result<String, String>>>,
    prompts: Mutex<Vec<String>>,
}

impl FakeModel {
    fn new(responses: Vec<Result<String, String>>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().collect()),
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
            .unwrap_or_else(|| Err("plus de réponse canée".to_string()))
    }
}

fn sample_context(worktree: PathBuf, feedback: Option<String>) -> CoderContext {
    CoderContext {
        mission_id: "M-llm".to_string(),
        ticket_id: "T1".to_string(),
        worktree,
        ticket: Ticket {
            id: "T1".to_string(),
            mission_id: "M-llm".to_string(),
            title: "Ajouter la commande bonjour".to_string(),
            external_ref: None,
            depends_on: vec![],
            criteria_ids: vec!["AC-01".to_string()],
            state: TicketState::Ready,
            attempt: 1,
            worktree: None,
            candidate_sha: None,
        },
        contract_goal: Some("Objectif test : commande bonjour".to_string()),
        attempt: 1,
        feedback,
    }
}

// (1) parse nominal : 2 fichiers dans l'ordre.
#[test]
fn parse_nominal_deux_fichiers_ordre() {
    let response = r##"{"files":[{"path":"src/a.rs","content":"fn a() {}"},{"path":"README.md","content":"# doc"}]}"##;
    let edits = parse_file_edits(response).expect("JSON nominal accepté");
    assert_eq!(
        edits,
        vec![
            ("src/a.rs".to_string(), "fn a() {}".to_string()),
            ("README.md".to_string(), "# doc".to_string()),
        ]
    );
}

// (2) fences ```json ``` + texte autour.
#[test]
fn parse_fences_et_texte_autour() {
    let response = "Voici le résultat :\n```json\n{\"files\":[{\"path\":\"src/lib.rs\",\"content\":\"pub fn x() {}\"}]}\n```\nMerci !";
    let edits = parse_file_edits(response).expect("fence acceptée");
    assert_eq!(
        edits,
        vec![("src/lib.rs".to_string(), "pub fn x() {}".to_string())]
    );

    // Texte autour sans fence : on retrouve la sous-chaîne `{…}`.
    let response2 = "bien sûr: {\"files\":[{\"path\":\"a.txt\",\"content\":\"x\"}]} fin";
    let edits2 = parse_file_edits(response2).expect("objet encadré accepté");
    assert_eq!(edits2, vec![("a.txt".to_string(), "x".to_string())]);
}

// (3) réponse vide → EmptyResponse.
#[test]
fn parse_vide_erreur_vide() {
    assert_eq!(parse_file_edits(""), Err(DraftError::EmptyResponse));
    assert_eq!(
        parse_file_edits("   \n\t  "),
        Err(DraftError::EmptyResponse)
    );
}

// (4) pas de JSON → InvalidJson.
#[test]
fn parse_sans_json_invalide() {
    match parse_file_edits("ceci n'est pas du json") {
        Err(DraftError::InvalidJson(_)) => {}
        other => panic!("InvalidJson attendu, obtenu {other:?}"),
    }
}

// (5) files vide ou absent → Schema.
#[test]
fn parse_files_vide_ou_absent_schema() {
    match parse_file_edits(r#"{"files":[]}"#) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }
    match parse_file_edits(r#"{"autre":[]}"#) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }
    match parse_file_edits(r#"{"files":"nope"}"#) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu, obtenu {other:?}"),
    }
}

// (6) chemins invalides et content non string → Schema.
#[test]
fn parse_chemins_invalides_schema() {
    let cas = [
        r#"{"files":[{"path":"../evil","content":"x"}]}"#,
        r#"{"files":[{"path":"a/../../evil","content":"x"}]}"#,
        r#"{"files":[{"path":"/etc/passwd","content":"x"}]}"#,
        r#"{"files":[{"path":"C:\\x","content":"x"}]}"#,
        r#"{"files":[{"path":"a\\b","content":"x"}]}"#,
        r#"{"files":[{"path":"","content":"x"}]}"#,
        r#"{"files":[{"path":"   ","content":"x"}]}"#,
        r#"{"files":[{"path":"ok.rs","content":42}]}"#,
        r#"{"files":[{"path":"ok.rs"}]}"#,
        r#"{"files":[{"path":123,"content":"x"}]}"#,
        r#"{"files":["pas un objet"]}"#,
    ];
    for response in cas {
        match parse_file_edits(response) {
            Err(DraftError::Schema(_)) => {}
            other => panic!("Schema attendu pour {response}, obtenu {other:?}"),
        }
    }
    // Lettre de lecteur sans backslash : refusée aussi.
    match parse_file_edits(r#"{"files":[{"path":"C:/x","content":"x"}]}"#) {
        Err(DraftError::Schema(_)) => {}
        other => panic!("Schema attendu pour C:/x, obtenu {other:?}"),
    }
    // Contenu vide accepté.
    let edits = parse_file_edits(r#"{"files":[{"path":"vide.txt","content":""}]}"#)
        .expect("contenu vide accepté");
    assert_eq!(edits, vec![("vide.txt".to_string(), String::new())]);
}

// (7) doublon de path : la dernière gagne.
#[test]
fn parse_doublon_derniere_gagne() {
    let response = r#"{"files":[
        {"path":"src/a.rs","content":"ancien"},
        {"path":"README.md","content":"doc"},
        {"path":"src/a.rs","content":"nouveau"}
    ]}"#;
    let edits = parse_file_edits(response).expect("doublon accepté");
    assert_eq!(edits.len(), 2);
    let a = edits
        .iter()
        .find(|(path, _)| path == "src/a.rs")
        .expect("src/a.rs présent");
    assert_eq!(a.1, "nouveau");
    let readme = edits
        .iter()
        .find(|(path, _)| path == "README.md")
        .expect("README.md présent");
    assert_eq!(readme.1, "doc");
}

// (8) list_worktree_files : exclusions, tri, borne max_entries.
#[test]
fn list_worktree_files_exclut_et_trie() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".git/config"), "[core]\n").unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    fs::write(root.join("target/x"), "binaire").unwrap();
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "module").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/b.rs"), "fn b() {}").unwrap();
    fs::write(root.join("src/a.rs"), "fn a() {}").unwrap();
    fs::write(root.join("README.md"), "# doc").unwrap();

    let files = list_worktree_files(root, 200);
    assert_eq!(
        files,
        vec![
            "README.md".to_string(),
            "src/a.rs".to_string(),
            "src/b.rs".to_string(),
        ]
    );
    assert!(files.contains(&"README.md".to_string()));
    assert!(files.contains(&"src/a.rs".to_string()));
    assert!(files.contains(&"src/b.rs".to_string()));
    assert!(!files.iter().any(|f| f.starts_with(".git")));
    assert!(!files.iter().any(|f| f.starts_with("target")));
    assert!(!files.iter().any(|f| f.starts_with("node_modules")));
    let mut sorted = files.clone();
    sorted.sort();
    assert_eq!(files, sorted);

    let bounded = list_worktree_files(root, 2);
    assert_eq!(bounded.len(), 2);
    assert_eq!(bounded[0], "README.md");
    assert_eq!(bounded[1], "src/a.rs");
}

// (9) coder_prompt : titre, objectif, feedback si Some, fichier existant, "files".
#[test]
fn coder_prompt_contient_contexte_et_schema() {
    let ctx = sample_context(PathBuf::from("/tmp/wt"), Some("tests: exit 1".to_string()));
    let files = vec!["README.md".to_string(), "src/lib.rs".to_string()];
    let prompt = coder_prompt(&ctx, &files);
    assert!(prompt.contains("Ajouter la commande bonjour"));
    assert!(prompt.contains("T1"));
    assert!(prompt.contains("M-llm"));
    assert!(prompt.contains("Objectif test : commande bonjour"));
    assert!(prompt.contains("tests: exit 1"));
    assert!(prompt.contains("README.md"));
    assert!(prompt.contains("src/lib.rs"));
    assert!(prompt.contains("files"));
    assert!(prompt.contains(r#""path""#));
    assert!(prompt.contains(r#""content""#));

    // Sans feedback ni objectif : pas de sections correspondantes.
    let mut ctx2 = sample_context(PathBuf::from("/tmp/wt"), None);
    ctx2.contract_goal = None;
    let prompt2 = coder_prompt(&ctx2, &[]);
    assert!(!prompt2.contains("Retour d'échec"));
    assert!(prompt2.contains("T1"));
    assert!(prompt2.contains("files"));
}

// (10) LlmCoder::implement écrit le fichier, crée les parents, liste les fichiers existants.
#[test]
fn implement_ecrit_fichier_et_parents() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("README.md"), "# doc").unwrap();

    let model = FakeModel::new(vec![Ok(
        r#"{"files":[{"path":"src/new.rs","content":"fn main() {}"}]}"#.to_string(),
    )]);
    let coder = LlmCoder::new(&model);
    let ctx = sample_context(root.to_path_buf(), None);

    let report = coder.implement(&ctx).expect("implement doit réussir");
    assert!(!report.summary.is_empty());
    assert_eq!(report.summary, "1 fichier(s) écrit(s)");
    assert_eq!(
        fs::read_to_string(root.join("src/new.rs")).unwrap(),
        "fn main() {}"
    );

    let prompts = model.prompts();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("README.md"));
}

// (11) contenu trop grand → Err.
#[test]
fn implement_contenu_trop_grand_erreur() {
    let dir = TempDir::new().unwrap();
    let model = FakeModel::new(vec![Ok(
        r#"{"files":[{"path":"big.txt","content":"0123456789"}]}"#.to_string(),
    )]);
    let mut coder = LlmCoder::new(&model);
    coder.max_file_bytes = 4;
    let ctx = sample_context(dir.path().to_path_buf(), None);

    let error = coder.implement(&ctx).expect_err("doit échouer");
    assert!(!error.is_empty());
    assert!(!dir.path().join("big.txt").exists());
}

// (12) trop de fichiers → Err.
#[test]
fn implement_trop_de_fichiers_erreur() {
    let dir = TempDir::new().unwrap();
    let model = FakeModel::new(vec![Ok(
        r#"{"files":[{"path":"a.txt","content":"a"},{"path":"b.txt","content":"b"}]}"#
            .to_string(),
    )]);
    let mut coder = LlmCoder::new(&model);
    coder.max_files = 1;
    let ctx = sample_context(dir.path().to_path_buf(), None);

    let error = coder.implement(&ctx).expect_err("doit échouer");
    assert!(!error.is_empty());
    assert!(!dir.path().join("a.txt").exists());
    assert!(!dir.path().join("b.txt").exists());
}

// (13) réponse invalide → Err contenant "coder:".
#[test]
fn implement_reponse_invalide_erreur_coder() {
    let dir = TempDir::new().unwrap();
    let model = FakeModel::new(vec![Ok("pas un json".to_string())]);
    let coder = LlmCoder::new(&model);
    let ctx = sample_context(dir.path().to_path_buf(), None);

    let error = coder.implement(&ctx).expect_err("doit échouer");
    assert!(
        error.contains("coder:"),
        "message attendu avec « coder: », obtenu {error:?}"
    );
}