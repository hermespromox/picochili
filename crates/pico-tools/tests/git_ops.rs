//! Tests d'intégration de `pico_tools::git_ops`.
//!
//! Chaque test travaille dans un `tempfile::tempdir()` : le dépôt de travail
//! réel n'est jamais touché.

use std::fs;
use std::path::Path;
use std::process::Command;

use pico_tools::git_ops::{validate_branch_name, GitOpError, GitWorkspace, GitWriteConfig};

/// Initialise un dépôt de test isolé avec une branche `main`, une identité
/// locale et un commit initial contenant `README.md`.
fn git_init(dir: &Path) {
    let run = |args: &[&str]| {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            // Isole les tests de la configuration globale de la machine.
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git exécutable");
        assert!(
            output.status.success(),
            "git {:?} a échoué : {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    fs::write(dir.join("README.md"), "# test\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "initial"]);
}

fn workspace(dir: &Path) -> GitWorkspace {
    GitWorkspace::new(dir, GitWriteConfig::default())
}

fn is_full_sha(sha: &str) -> bool {
    sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

#[test]
fn validate_branch_name_accepts_valid_names() {
    for name in [
        "main",
        "feature/x",
        "fix-123",
        "release_1.2",
        "a.b",
        "A/B-C_d",
    ] {
        assert!(
            validate_branch_name(name).is_ok(),
            "nom valide refusé : {name}"
        );
    }
}

#[test]
fn validate_branch_name_rejects_invalid_names() {
    let invalid = [
        "",
        "-option",
        "..",
        "a..b",
        "a//b",
        "/start",
        "end/",
        ".start",
        "end.",
        "HEAD",
        "avec espace",
        "accent-é",
        "a:b",
        "a~b",
        "a\\b",
        "a^b",
        "a?b",
        "a*b",
    ];
    for name in invalid {
        match validate_branch_name(name) {
            Err(GitOpError::Refused(_)) => {}
            other => panic!("nom invalide {name:?} accepté : {other:?}"),
        }
    }
    // Limite de 200 octets : 200 accepté, 201 refusé.
    assert!(validate_branch_name(&"a".repeat(200)).is_ok());
    assert!(matches!(
        validate_branch_name(&"a".repeat(201)),
        Err(GitOpError::Refused(_))
    ));
}

#[test]
fn is_repo_detects_repository() {
    let plain = tempfile::tempdir().unwrap();
    assert!(!workspace(plain.path()).is_repo());

    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    assert!(workspace(repo.path()).is_repo());
}

#[test]
fn head_sha_is_hex_and_changes_after_commit() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());

    let before = ws.head_sha().unwrap();
    assert!(is_full_sha(&before), "SHA inattendu : {before}");

    fs::write(repo.path().join("new.txt"), "nouveau\n").unwrap();
    let after = ws.commit_all("ajout new.txt").unwrap();
    assert!(is_full_sha(&after));
    assert_ne!(before, after);
    assert_eq!(after, ws.head_sha().unwrap());
}

#[test]
fn current_branch_reports_main_then_created_branch() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());

    assert_eq!(ws.current_branch().unwrap(), Some("main".to_string()));
    ws.create_branch("feature/x", None).unwrap();
    assert_eq!(
        ws.current_branch().unwrap(),
        Some("feature/x".to_string())
    );
}

#[test]
fn create_branch_from_head_without_start_point() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());
    let before = ws.head_sha().unwrap();

    ws.create_branch("feature/x", None).unwrap();
    assert_eq!(
        ws.current_branch().unwrap(),
        Some("feature/x".to_string())
    );
    assert_eq!(ws.head_sha().unwrap(), before);
}

#[test]
fn create_branch_fails_when_branch_exists() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());

    ws.create_branch("feature/x", None).unwrap();
    let err = ws.create_branch("feature/x", None).unwrap_err();
    assert!(
        matches!(err, GitOpError::Command { .. }),
        "erreur attendue Command, obtenu {err:?}"
    );
}

#[test]
fn create_branch_from_explicit_start_point() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());
    let base = ws.head_sha().unwrap();

    fs::write(repo.path().join("seconde.txt"), "seconde\n").unwrap();
    let head = ws.commit_all("second commit").unwrap();
    assert_ne!(base, head);
    assert!(repo.path().join("seconde.txt").exists());

    ws.create_branch("depuis-base", Some(&base)).unwrap();
    assert_eq!(
        ws.current_branch().unwrap(),
        Some("depuis-base".to_string())
    );
    assert_eq!(ws.head_sha().unwrap(), base);
    // Le checkout de la nouvelle branche ne contient pas le commit exclu.
    assert!(!repo.path().join("seconde.txt").exists());
}

#[test]
fn is_clean_and_commit_all_lifecycle() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());

    assert!(ws.is_clean().unwrap());

    fs::write(repo.path().join("untracked.txt"), "contenu\n").unwrap();
    assert!(!ws.is_clean().unwrap());

    let before = ws.head_sha().unwrap();
    let after = ws.commit_all("ajout untracked").unwrap();
    assert_ne!(before, after);
    assert!(ws.is_clean().unwrap());
    assert!(ws.head_sha().is_ok());
    assert!(repo.path().join("untracked.txt").exists());
}

#[test]
fn commit_all_refuses_empty_or_blank_message() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());

    fs::write(repo.path().join("a.txt"), "a\n").unwrap();
    for message in ["", "   ", "\n\t"] {
        match ws.commit_all(message) {
            Err(GitOpError::Refused(_)) => {}
            other => panic!("message {message:?} non refusé : {other:?}"),
        }
    }
    // Rien n'a été commité.
    assert!(!ws.is_clean().unwrap());
}

#[test]
fn commit_all_fails_when_nothing_to_commit() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());

    let err = ws.commit_all("vide").unwrap_err();
    assert!(
        matches!(err, GitOpError::Command { .. }),
        "erreur attendue Command, obtenu {err:?}"
    );
}

#[test]
fn add_and_remove_worktree() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());
    let outside = tempfile::tempdir().unwrap();
    let wt = outside.path().join("wt-feature");

    ws.add_worktree(&wt, "feature/wt", None).unwrap();
    assert!(wt.is_dir());
    assert!(wt.join("README.md").is_file());

    ws.remove_worktree(&wt).unwrap();
    assert!(!wt.exists());
}

#[test]
fn add_worktree_with_explicit_base() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());
    let base = ws.head_sha().unwrap();

    fs::write(repo.path().join("plus.tard.txt"), "plus tard\n").unwrap();
    ws.commit_all("plus tard").unwrap();

    let outside = tempfile::tempdir().unwrap();
    let wt = outside.path().join("wt-base");
    ws.add_worktree(&wt, "feature/base", Some(&base)).unwrap();
    assert!(wt.join("README.md").is_file());
    assert!(!wt.join("plus.tard.txt").exists());

    ws.remove_worktree(&wt).unwrap();
    assert!(!wt.exists());
}

#[test]
fn add_worktree_refuses_existing_path() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());

    let existing = repo.path().join("deja-la");
    fs::create_dir(&existing).unwrap();
    match ws.add_worktree(&existing, "feature/existe", None) {
        Err(GitOpError::Refused(_)) => {}
        other => panic!("chemin existant non refusé : {other:?}"),
    }
}

#[test]
fn add_worktree_refuses_invalid_branch() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());
    let outside = tempfile::tempdir().unwrap();
    let wt = outside.path().join("wt-invalid");

    for branch in ["", "bad..branch", "-option", "HEAD", "a//b"] {
        match ws.add_worktree(&wt, branch, None) {
            Err(GitOpError::Refused(_)) => {}
            other => panic!("branche {branch:?} non refusée : {other:?}"),
        }
    }
    assert!(!wt.exists());
}

#[test]
fn diff_stat_lists_modified_files() {
    let repo = tempfile::tempdir().unwrap();
    git_init(repo.path());
    let ws = workspace(repo.path());
    let from = ws.head_sha().unwrap();

    fs::write(repo.path().join("README.md"), "# test\n\nmodifié\n").unwrap();
    fs::write(repo.path().join("notes.txt"), "notes\n").unwrap();
    let to = ws.commit_all("modification et ajout").unwrap();

    let stat = ws.diff_stat(&from, &to).unwrap();
    assert!(stat.contains("README.md"), "diff_stat : {stat:?}");
    assert!(stat.contains("notes.txt"), "diff_stat : {stat:?}");
}

#[test]
fn head_sha_outside_repository_is_not_a_repo() {
    let plain = tempfile::tempdir().unwrap();
    let ws = workspace(plain.path());

    match ws.head_sha() {
        Err(GitOpError::NotARepo(path)) => assert_eq!(path, ws.root()),
        other => panic!("erreur attendue NotARepo, obtenu {other:?}"),
    }
}