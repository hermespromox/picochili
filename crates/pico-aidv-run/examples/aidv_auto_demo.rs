//! Démonstration exécutable du pipeline AIDV **automatique complet**, sans réseau.
//!
//! Un modèle factice (`ModelClient` à réponses JSON canées) joue le rôle du
//! modèle ; le dépôt git, les worktrees et le store sont temporaires ; la
//! sandbox bwrap est réelle. Déroulé couvert :
//! 1. `auto_ask` : le modèle propose des questions, on y répond ;
//! 2. `auto_itemize` : le modèle rédige le contrat (avec un contrôle exécutable
//!    `test -f hello.txt`) et les tickets → mission en phase `Do` ;
//! 3. `auto_run_tickets_parallel` avec `LlmCoder` : le modèle écrit
//!    `hello.txt`, la sandbox exécute le contrôle, la mission est vérifiée ;
//! 4. état final de la mission (`Verified` attendu).
//!
//! Code de sortie : 0 si la mission finit `Verified`, 1 sinon (ou en cas
//! d'erreur, avec diagnostic sur stderr).

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use pico_aidv::model::{AskAnswer, MissionState};
use pico_aidv_run::auto::ModelClient;
use pico_aidv_run::llmcoder::LlmCoder;
use pico_aidv_run::{MissionService, ServiceConfig};
use pico_tools::git_ops::{GitWorkspace, GitWriteConfig};
use pico_tools::sandbox::SandboxConfig;
use tempfile::TempDir;

const MISSION: &str = "DEMO-AUTO";

/// Lance `git` dans `dir` et échoue si la commande ne réussit pas.
fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Demo")
        .env("GIT_AUTHOR_EMAIL", "demo@example.com")
        .env("GIT_COMMITTER_NAME", "Demo")
        .env("GIT_COMMITTER_EMAIL", "demo@example.com")
        .output()
        .map_err(|e| format!("impossible de lancer git {args:?} : {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} a échoué : {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Prépare un petit dépôt git dans `repo` avec un commit initial.
fn init_repo(repo: &Path) -> Result<(), String> {
    git(repo, &["init", "-q", "-b", "main"])?;
    git(repo, &["config", "user.email", "demo@example.com"])?;
    git(repo, &["config", "user.name", "Demo"])?;
    fs::write(repo.join("README.md"), "# démo AIDV automatique\n")
        .map_err(|e| format!("écriture de README.md : {e}"))?;
    git(repo, &["add", "-A"])?;
    git(repo, &["commit", "-q", "-m", "init"])?;
    Ok(())
}

/// Faux client modèle : réponses JSON canées servies dans l'ordre des appels
/// (`Mutex<VecDeque<String>>` assure `Send + Sync` sans réseau).
struct FakeModel {
    responses: Mutex<VecDeque<String>>,
}

impl FakeModel {
    fn new(responses: &[&str]) -> Self {
        Self {
            responses: Mutex::new(responses.iter().map(|r| r.to_string()).collect()),
        }
    }
}

impl ModelClient for FakeModel {
    fn complete(&self, _prompt: &str) -> Result<String, String> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "aucune réponse canée disponible".to_string())
    }
}

/// Déroule la démonstration complète ; retourne `true` si la mission finit
/// `Verified`.
fn run() -> Result<bool, String> {
    // (1) Trois répertoires temporaires, supprimés automatiquement à la sortie.
    let repo_dir = TempDir::new().map_err(|e| format!("tempdir dépôt : {e}"))?;
    let wt_dir = TempDir::new().map_err(|e| format!("tempdir worktrees : {e}"))?;
    let store_dir = TempDir::new().map_err(|e| format!("tempdir store : {e}"))?;

    let repo = repo_dir.path().to_path_buf();
    let wt_root = wt_dir.path().to_path_buf();
    let store_root = store_dir.path().to_path_buf();

    init_repo(&repo)?;

    // (2) SHA de base = HEAD du dépôt temporaire, puis ouverture du service.
    let git_cfg = GitWriteConfig::default();
    let base = GitWorkspace::new(&repo, git_cfg.clone())
        .head_sha()
        .map_err(|e| format!("lecture du HEAD : {e}"))?;

    let config = ServiceConfig {
        repo_root: repo.clone(),
        worktree_root: wt_root.clone(),
        git: git_cfg,
        sandbox: SandboxConfig {
            timeout_secs: 20,
            max_output_bytes: 4096,
        },
    };
    let service = MissionService::open(&store_root, config)
        .map_err(|e| format!("ouverture du service : {e}"))?;

    // (3) Modèle factice : réponses canées dans l'ordre exact des appels :
    // questions → contrat (contrôle `test -f hello.txt`) → tickets (T1) →
    // fichiers écrits par le Coder (`hello.txt`).
    let model = FakeModel::new(&[
        r#"{"questions":[{"id":"Q1","text":"Quel nom de fichier ?"},{"id":"Q2","text":"Contenu attendu ?"}]}"#,
        r#"{"goal":"Ajouter hello.txt","decisions":[{"id":"D1","text":"fichier hello.txt à la racine"}],"exclusions":[],"assumptions":[],"criteria":[{"id":"AC-01","text":"hello.txt existe"}],"required_checks":[{"id":"tests","description":"vérifier hello.txt","command":"test -f hello.txt"}]}"#,
        r#"{"tickets":[{"id":"T1","title":"Écrire hello.txt","depends_on":[],"criteria_ids":["AC-01"]}]}"#,
        r#"{"files":[{"path":"hello.txt","content":"hi\n"}]}"#,
    ]);

    // (4) Ask automatique : le modèle pose les questions, on y répond.
    let questions = service
        .auto_ask(
            MISSION,
            "demo/repo",
            "demo",
            &base,
            "Ajoute hello.txt",
            "dépôt demo",
            &model,
        )
        .map_err(|e| format!("auto_ask : {e}"))?;
    println!("1. Ask (modèle) : {} questions", questions.len());
    for question in &questions {
        println!("   - {} : {}", question.id, question.text);
        service
            .record_answer(
                MISSION,
                &AskAnswer {
                    question_id: question.id.clone(),
                    answer: "oui".into(),
                },
            )
            .map_err(|e| format!("record_answer ({}) : {e}", question.id))?;
    }

    // (5) Itemize automatique : contrat rev 1 + tickets → mission en phase Do.
    let record = service
        .auto_itemize(MISSION, "Ajoute hello.txt", "dépôt demo", &model)
        .map_err(|e| format!("auto_itemize : {e}"))?;
    println!(
        "2. Itemize (modèle) : contrat rev {}, état = {:?}, tickets = {}",
        record.contract.as_ref().map(|c| c.revision).unwrap_or(0),
        record.state,
        record.tickets.len()
    );

    // (6) Do parallèle : LlmCoder écrit hello.txt, la sandbox exécute le contrôle.
    let coder = LlmCoder::new(&model);
    let outcome = service
        .auto_run_tickets_parallel(MISSION, &coder, 2)
        .map_err(|e| format!("auto_run_tickets_parallel : {e}"))?;
    println!(
        "3. Do parallèle (LlmCoder + sandbox) : {} vague(s)",
        outcome.waves.len()
    );
    for (index, wave) in outcome.waves.iter().enumerate() {
        println!(
            "   - vague {} : tickets = {:?}, acceptés = {:?}, échecs = {:?}, bloqués = {:?}",
            index + 1,
            wave.ticket_ids,
            wave.accepted,
            wave.failed,
            wave.blocked
        );
    }
    println!(
        "   - vérifiée = {}, étape suivante = {:?}, SHA final = {:?}",
        outcome.verified, outcome.next_step, outcome.final_sha
    );
    println!("   - extrait du rapport :");
    for line in outcome.report_text.lines().take(5) {
        println!("     {line}");
    }

    // (7) État final.
    let final_record = service
        .load(MISSION)
        .map_err(|e| format!("rechargement final : {e}"))?;
    println!("4. État final : {:?}", final_record.state);

    Ok(outcome.verified && final_record.state == MissionState::Verified)
}

fn main() {
    match run() {
        Ok(true) => std::process::exit(0),
        Ok(false) => {
            eprintln!("La mission ne s'est pas terminée en état Verified");
            std::process::exit(1);
        }
        Err(err) => {
            eprintln!("Erreur AIDV : {err}");
            std::process::exit(1);
        }
    }
}