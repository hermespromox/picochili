//! Real tests of the isolated executor (`bwrap`, fail-closed).

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use pico_tools::sandbox::{probe_sandbox, run_isolated, SandboxConfig, SandboxError};

/// Checks the probe then, if `bwrap` is unavailable, verifies that
/// `run_isolated` refuses to run (`Unavailable`, fail-closed) and
/// signals the calling test to skip the real case.
fn sandbox_ready(workdir: &Path) -> bool {
    let probe = probe_sandbox();
    if !probe.available {
        eprintln!("bwrap unavailable, skipped test ({})", probe.detail);
        let err = run_isolated(
            workdir,
            &["sh".to_string(), "-c".to_string(), "echo hello".to_string()],
            &[],
            &SandboxConfig::default(),
        )
        .expect_err("must be refused fail-closed when bwrap is unavailable");
        assert!(
            matches!(err, SandboxError::Unavailable(_)),
            "expected Unavailable, got {err:?}"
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
        .expect_err("fail-closed expected");
        assert!(matches!(err, SandboxError::Unavailable(_)));
        eprintln!("bwrap unavailable, skipped test ({})", probe.detail);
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
    let written = fs::read_to_string(dir.path().join("out.txt")).expect("out.txt written");
    assert_eq!(written.trim(), "data");
}

#[test]
fn write_outside_workdir_is_denied() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    let target = Path::new("/root/bwrap_ro_test");
    assert!(!target.exists(), "the witness file must not pre-exist");
    let out = run_isolated(
        dir.path(),
        &sh("touch /root/bwrap_ro_test"),
        &[],
        &SandboxConfig::default(),
    )
    .expect("run_isolated");
    assert_ne!(out.exit_code, Some(0), "write outside workdir must fail");
    assert!(
        !target.exists(),
        "the witness file must not have been created in the real /root"
    );
}

#[test]
fn network_is_unshared() {
    let dir = tempfile::tempdir().expect("tempdir");
    if !sandbox_ready(dir.path()) {
        return;
    }
    // Most deterministic method: a TCP connection to 1.1.1.1:80 in a
    // netns without interfaces fails immediately (ENETUNREACH, code 1) without
    // depending on DNS resolution; the literal bytes are built
    // with chr() to avoid nesting shell/python quotes.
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
        "the network connection must fail; stdout={:?} stderr={:?}",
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
    assert!(out.timed_out, "the timeout must be signaled");
    assert!(
        elapsed < Duration::from_secs(4),
        "actual duration must stay close to the timeout: {elapsed:?}"
    );
}

#[test]
fn invalid_workdir_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("does-not-exist");
    let err = run_isolated(&missing, &sh("echo hello"), &[], &SandboxConfig::default())
        .expect_err("missing workdir must be rejected");
    assert!(
        matches!(err, SandboxError::InvalidWorkdir(_)),
        "got {err:?}"
    );

    let file = dir.path().join("fichier.txt");
    fs::write(&file, b"pas un dossier").expect("file write");
    let err = run_isolated(&file, &sh("echo hello"), &[], &SandboxConfig::default())
        .expect_err("file instead of a directory must be rejected");
    assert!(
        matches!(err, SandboxError::InvalidWorkdir(_)),
        "got {err:?}"
    );
}

#[test]
fn empty_argv_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = run_isolated(dir.path(), &[], &[], &SandboxConfig::default())
        .expect_err("empty argv must be rejected");
    assert!(matches!(err, SandboxError::Spawn(_)), "got {err:?}");

    let err = run_isolated(dir.path(), &[String::new()], &[], &SandboxConfig::default())
        .expect_err("empty argv[0] must be rejected");
    assert!(matches!(err, SandboxError::Spawn(_)), "got {err:?}");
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
    assert!(out.truncated, "output must be marked truncated");
    assert!(
        out.stdout.starts_with("aaaaaaaaaa"),
        "stdout: {:?}",
        out.stdout
    );
    assert!(
        out.stdout.len() < 512,
        "output must stay bounded, length {}",
        out.stdout.len()
    );
}
