//! Tests réels de l'exécuteur isolé (`bwrap`, fail-closed).

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use pico_tools::sandbox::{probe_sandbox, run_isolated, SandboxConfig, SandboxError};

/// Vérifie la sonde puis, si `bwrap` est indisponible, contrôle que
/// `run_isolated` refuse bien de s'exécuter (`Unavailable`, fail-closed) et
/// signale au test appelant de sauter le cas réel.
fn sandbox_ready(workdir: &Path) -> bool {
    let probe = probe_sandbox();
    if !probe.available {
        eprintln!("bwrap indisponible, test sauté ({})", probe.detail);
        let err = run_isolated(
            workdir,
            &["sh".to_string(), "-c".to_string(), "echo hello".to_string()],
            &[],
            &SandboxConfig::default(),
        )
        .expect_err("doit être refusé fail-closed quand bwrap est indisponible");
        assert!(
            matches!(err, SandboxError::Unavailable(_)),
            "attendu Unavailable, obtenu {err:?}"
        );
        return false;
    }
    true
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_string()).collect()
}

fn sh(script: &str) -> Vec<String> {
    argv(&["sh", "-c", script])
}

#[test]
fn probe_returns_available_or_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let probe = probe_sandbox();
    if !probe.available {
        let err = run_isolated(
            dir.path(),
            &sh("echo hello"),
            &[],
            &SandboxConfig::default(),
        )
        .expect_err("fail-closed attendu");
        assert!(matches!(err, SandboxError::Unavailable(_)));
        eprintln!("bwrap indisponible, test sauté ({})", probe.detail);
    } else {
        assert!(!probe.detail.is_empty());
    }
}

#[test]
fn basic_command_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let out = run_isolated(
        dir.path(),
        &sh("echo hello"),
        &[],
        &SandboxConfig::default(),
    )
    .expect("run_isolated");
    assert_eq!(out.exit_code, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("hello"), "stdout: {:?}", out.stdout);
    assert!(!out.timed_out);
    assert!(!out.truncated);
}

#[test]
fn environment_is_cleared() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let out = run_isolated(
        dir.path(),
        &sh("echo ${SMOKING_GUN:-none}"),
        &[],
        &SandboxConfig::default(),
    )
    .expect("run_isolated");
    assert_eq!(out.exit_code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), "none");
}

#[test]
fn home_points_to_workdir() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let out = run_isolated(
        dir.path(),
        &sh("echo $HOME"),
        &[],
        &SandboxConfig::default(),
    )
    .expect("run_isolated");
    assert_eq!(out.exit_code, Some(0), "stderr: {}", out.stderr);
    let expected = dir.path().to_string_lossy().into_owned();
    assert_eq!(out.stdout.trim(), expected);
}

#[test]
fn extra_env_is_injected() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let out = run_isolated(
        dir.path(),
        &sh("echo $FOO"),
        &[("FOO".to_string(), "bar".to_string())],
        &SandboxConfig::default(),
    )
    .expect("run_isolated");
    assert_eq!(out.exit_code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), "bar");
}

#[test]
fn write_inside_workdir_is_allowed() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let out = run_isolated(
        dir.path(),
        &sh("echo data > out.txt"),
        &[],
        &SandboxConfig::default(),
    )
    .expect("run_isolated");
    assert_eq!(out.exit_code, Some(0), "stderr: {}", out.stderr);
    let written = fs::read_to_string(dir.path().join("out.txt")).expect("out.txt écrit");
    assert_eq!(written.trim(), "data");
}

#[test]
fn write_outside_workdir_is_denied() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let target = Path::new("/root/bwrap_ro_test");
    assert!(!target.exists(), "le fichier témoin ne doit pas préexister");
    let out = run_isolated(
        dir.path(),
        &sh("touch /root/bwrap_ro_test"),
        &[],
        &SandboxConfig::default(),
    )
    .expect("run_isolated");
    assert_ne!(out.exit_code, Some(0), "écriture hors workdir doit échouer");
    assert!(
        !target.exists(),
        "le fichier témoin ne doit pas avoir été créé dans le vrai /root"
    );
}

#[test]
fn network_is_unshared() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    // Méthode la plus déterministe : une connexion TCP vers 1.1.1.1:80 dans un
    // netns sans interface échoue immédiatement (ENETUNREACH, code 1) sans
    // dépendre de la résolution DNS ; les octets du littéral sont construits
    // par chr() pour éviter l'imbrication des guillemets shell/python.
    let script = r#"python3 -c "import socket;s=socket.socket();s.settimeout(2);s.connect((chr(49)+chr(46)+chr(49)+chr(46)+chr(49)+chr(46)+chr(49),80))""#;
    let out = run_isolated(
        dir.path(),
        &sh(script),
        &[],
        &SandboxConfig {
            timeout_secs: 10,
            ..SandboxConfig::default()
        },
    )
    .expect("run_isolated");
    assert_ne!(
        out.exit_code,
        Some(0),
        "la connexion réseau doit échouer ; stdout={:?} stderr={:?}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn timeout_kills_process() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let started = Instant::now();
    let out = run_isolated(
        dir.path(),
        &sh("sleep 5"),
        &[],
        &SandboxConfig {
            timeout_secs: 1,
            max_output_bytes: 4096,
        },
    )
    .expect("run_isolated");
    let elapsed = started.elapsed();
    assert!(out.timed_out, "le timeout doit être signalé");
    assert!(
        elapsed < Duration::from_secs(4),
        "la durée réelle doit rester proche du timeout : {elapsed:?}"
    );
}

#[test]
fn invalid_workdir_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("does-not-exist");
    let err = run_isolated(&missing, &sh("echo hello"), &[], &SandboxConfig::default())
        .expect_err("workdir inexistant doit être refusé");
    assert!(
        matches!(err, SandboxError::InvalidWorkdir(_)),
        "obtenu {err:?}"
    );

    let file = dir.path().join("fichier.txt");
    fs::write(&file, b"pas un dossier").expect("écriture fichier");
    let err = run_isolated(&file, &sh("echo hello"), &[], &SandboxConfig::default())
        .expect_err("fichier au lieu d'un répertoire doit être refusé");
    assert!(
        matches!(err, SandboxError::InvalidWorkdir(_)),
        "obtenu {err:?}"
    );
}

#[test]
fn empty_argv_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = run_isolated(dir.path(), &[], &[], &SandboxConfig::default())
        .expect_err("argv vide doit être refusé");
    assert!(matches!(err, SandboxError::Spawn(_)), "obtenu {err:?}");

    let err = run_isolated(dir.path(), &[String::new()], &[], &SandboxConfig::default())
        .expect_err("argv[0] vide doit être refusé");
    assert!(matches!(err, SandboxError::Spawn(_)), "obtenu {err:?}");
}

#[test]
fn output_is_bounded() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let out = run_isolated(
        dir.path(),
        &sh("i=0; while [ $i -lt 200 ]; do echo aaaaaaaaaa; i=$((i+1)); done"),
        &[],
        &SandboxConfig {
            timeout_secs: 10,
            max_output_bytes: 128,
        },
    )
    .expect("run_isolated");
    assert_eq!(out.exit_code, Some(0), "stderr: {}", out.stderr);
    assert!(out.truncated, "la sortie doit être marquée tronquée");
    assert!(
        out.stdout.starts_with("aaaaaaaaaa"),
        "stdout: {:?}",
        out.stdout
    );
    assert!(
        out.stdout.len() < 512,
        "la sortie doit rester bornée, longueur {}",
        out.stdout.len()
    );
}
