use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::sync::Arc;

use pico_agent::{ToolExecutor, ToolOutcome};
use pico_tools::approval::{Approval, FixedClock};
use pico_tools::policy::Policy;
use pico_tools::schema::{sha256_hex, validate_raw_arguments, ToolName};
use pico_tools::workspace::{SearchHit, SearchSource, Workspace, WorkspaceLimits};

fn all_policy() -> Policy {
    Policy::allow_tools(ToolName::ALL)
}

fn workspace() -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path())
        .unwrap()
        .with_policy(all_policy())
        .with_owner("owner")
        .with_clock(Arc::new(FixedClock::new(1000)));
    (dir, ws)
}

fn approval_for(operation: &str, args_json: &str, owner: &str, now: u64, nonce: &str) -> Approval {
    let tool = ToolName::parse(operation).unwrap();
    let args = validate_raw_arguments(tool, args_json).unwrap();
    Approval::for_call(operation, &args, owner, now, 60, nonce)
}

fn assert_ok(outcome: ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Ok(text) => text,
        other => panic!("expected Ok, got {other:?}"),
    }
}

// ----------------------------------------------------------- specs/policy ---

#[test]
fn specs_are_filtered_by_policy_intersection() {
    let dir = tempfile::tempdir().unwrap();
    let operator = all_policy();
    let origin = Policy::allow_tools([ToolName::ReadFile, ToolName::ListDir, ToolName::WriteFile]);
    let task = Policy::allow_tools([ToolName::ReadFile, ToolName::Status]);
    let mut ws = Workspace::new(dir.path())
        .unwrap()
        .with_policies(&operator, &origin, &task)
        .with_owner("owner");

    let specs = ws.specs();
    let names: Vec<_> = specs.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["read_file"]);
    let parameters = &specs[0].parameters;
    assert_eq!(parameters["type"], "object");
    assert_eq!(parameters["required"][0], "path");

    // A tool absent from any one layer is denied even with valid arguments.
    assert!(matches!(
        ws.execute("list_dir", r#"{"path":"."}"#),
        ToolOutcome::Denied(_)
    ));
    assert!(matches!(
        ws.execute("write_file", r#"{"path":"a.txt","content":"x"}"#),
        ToolOutcome::Denied(_)
    ));
    // A granted tool works.
    fs::write(dir.path().join("a.txt"), b"hello").unwrap();
    assert_eq!(
        assert_ok(ws.execute("read_file", r#"{"path":"a.txt"}"#)),
        "hello"
    );
}

#[test]
fn specs_expose_all_six_tools_with_schemas_when_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path())
        .unwrap()
        .with_policy(all_policy());
    let specs = ws.specs();
    assert_eq!(specs.len(), 6);
    let names: Vec<_> = specs.iter().map(|s| s.name.clone()).collect();
    for expected in [
        "read_file",
        "list_dir",
        "session_search",
        "status",
        "write_file",
        "patch_file",
    ] {
        assert!(names.contains(&expected.to_string()), "missing {expected}");
    }
    let write = specs.iter().find(|s| s.name == "write_file").unwrap();
    assert_eq!(write.parameters["required"][0], "path");
    assert!(!write.description.is_empty());
    let status = specs.iter().find(|s| s.name == "status").unwrap();
    assert_eq!(status.parameters["type"], "object");
    let patch = specs.iter().find(|s| s.name == "patch_file").unwrap();
    assert_eq!(patch.parameters["required"].as_array().unwrap().len(), 4);
}

// --------------------------------------------------------- file read/list ---

#[test]
fn read_file_list_dir_and_truncation_marker() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::with_limits(
        dir.path(),
        WorkspaceLimits {
            max_file_bytes: 1024,
            max_read_bytes: 8,
            max_list_entries: 3,
        },
    )
    .unwrap()
    .with_policy(all_policy());
    fs::write(dir.path().join("a.txt"), b"0123456789abcdef").unwrap();
    fs::write(dir.path().join("b.txt"), b"b").unwrap();
    fs::write(dir.path().join("c.txt"), b"c").unwrap();
    fs::create_dir(dir.path().join("z-dir")).unwrap();

    let mut ws = ws;
    let out = assert_ok(ws.execute("read_file", r#"{"path":"a.txt"}"#));
    assert!(out.starts_with("01234567"));
    assert!(out.contains("[truncated: read window 0+8 of 16 bytes]"));

    let listing = assert_ok(ws.execute("list_dir", r#"{"path":"."}"#));
    let lines: Vec<_> = listing.lines().collect();
    assert_eq!(lines[0], "file a.txt");
    assert_eq!(lines[1], "file b.txt");
    assert_eq!(lines[2], "file c.txt");
    assert!(listing.contains("[truncated: directory entry limit reached]"));

    // Invalid UTF-8 is an execution error, not a denial.
    fs::write(dir.path().join("bin"), [0xff, 0xfe]).unwrap();
    assert!(matches!(
        ws.execute("read_file", r#"{"path":"bin"}"#),
        ToolOutcome::Err(_)
    ));
    // Missing path is an error.
    assert!(matches!(
        ws.execute("read_file", r#"{"path":"missing.txt"}"#),
        ToolOutcome::Err(_)
    ));
}

// ---------------------------------------------------- write/patch approval ---

#[test]
fn write_then_patch_requires_approvals_and_preimage_digests() {
    let (dir, mut ws) = workspace();

    // Write without approval is denied and does not touch the filesystem.
    let write_args = r#"{"path":"note.txt","content":"hello world","preimage_sha256":null}"#;
    assert!(matches!(
        ws.execute("write_file", write_args),
        ToolOutcome::Denied(_)
    ));
    assert!(!dir.path().join("note.txt").exists());

    // Wrong approval binding (different arguments) is denied.
    let other = r#"{"path":"note.txt","content":"other","preimage_sha256":null}"#;
    ws.queue_approval(approval_for(
        "write_file",
        other,
        "owner",
        1000,
        "nonce-wrong-1",
    ));
    assert!(matches!(
        ws.execute("write_file", write_args),
        ToolOutcome::Denied(_)
    ));
    assert!(!dir.path().join("note.txt").exists());

    // Correct approval is consumed exactly once.
    ws.queue_approval(approval_for(
        "write_file",
        write_args,
        "owner",
        1000,
        "nonce-write-1",
    ));
    let written = assert_ok(ws.execute("write_file", write_args));
    let written_json: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(written_json["bytes_written"], 11);
    assert_eq!(written_json["digest_sha256"], sha256_hex(b"hello world"));
    // The earlier unmatched approval remains queued; the matching one was consumed.
    assert_eq!(ws.pending_approval_count(), 1);
    assert_eq!(
        fs::read_to_string(dir.path().join("note.txt")).unwrap(),
        "hello world"
    );

    // Patch requires its own approval.
    let preimage = sha256_hex(b"hello world");
    let patch_args = format!(
        r#"{{"path":"note.txt","old":"world","new":"pico","preimage_sha256":"{preimage}"}}"#
    );
    assert!(matches!(
        ws.execute("patch_file", &patch_args),
        ToolOutcome::Denied(_)
    ));
    ws.queue_approval(approval_for(
        "patch_file",
        &patch_args,
        "owner",
        1000,
        "nonce-patch-1",
    ));
    let patched = assert_ok(ws.execute("patch_file", &patch_args));
    let patched_json: serde_json::Value = serde_json::from_str(&patched).unwrap();
    assert_eq!(patched_json["digest_sha256"], sha256_hex(b"hello pico"));
    assert_eq!(
        fs::read_to_string(dir.path().join("note.txt")).unwrap(),
        "hello pico"
    );

    // Replaying the consumed approval nonce is denied.
    ws.queue_approval(approval_for(
        "patch_file",
        &patch_args,
        "owner",
        1000,
        "nonce-patch-1",
    ));
    assert!(matches!(
        ws.execute("patch_file", &patch_args),
        ToolOutcome::Denied(_)
    ));
}

#[test]
fn expired_approval_and_stale_preimage_are_rejected() {
    let (dir, mut ws) = workspace();
    fs::write(dir.path().join("note.txt"), b"current").unwrap();

    // Approval expired at the injected clock time (1000 >= expiry 900).
    let write_args = r#"{"path":"note.txt","content":"new","preimage_sha256":null}"#;
    ws.queue_approval(approval_for(
        "write_file",
        write_args,
        "owner",
        800,
        "nonce-expired-1",
    ));
    assert!(matches!(
        ws.execute("write_file", write_args),
        ToolOutcome::Denied(_)
    ));
    assert_eq!(
        fs::read_to_string(dir.path().join("note.txt")).unwrap(),
        "current"
    );

    // Valid approval but wrong preimage digest -> execution error, file untouched.
    let stale = format!(
        r#"{{"path":"note.txt","content":"new","preimage_sha256":"{}"}}"#,
        sha256_hex(b"stale")
    );
    ws.queue_approval(approval_for(
        "write_file",
        &stale,
        "owner",
        1000,
        "nonce-stale-1",
    ));
    let outcome = ws.execute("write_file", &stale);
    assert!(matches!(outcome, ToolOutcome::Err(_)), "{outcome:?}");
    assert!(outcome.text().contains("preimage digest mismatch"));
    assert_eq!(
        fs::read_to_string(dir.path().join("note.txt")).unwrap(),
        "current"
    );

    // Patch with wrong preimage is also refused.
    let patch_args = format!(
        r#"{{"path":"note.txt","old":"current","new":"changed","preimage_sha256":"{}"}}"#,
        sha256_hex(b"wrong")
    );
    ws.queue_approval(approval_for(
        "patch_file",
        &patch_args,
        "owner",
        1000,
        "nonce-patch-2",
    ));
    let outcome = ws.execute("patch_file", &patch_args);
    assert!(matches!(outcome, ToolOutcome::Err(_)), "{outcome:?}");
}

#[test]
fn wrong_owner_approval_is_denied() {
    let (dir, mut ws) = workspace();
    let args = r#"{"path":"a.txt","content":"x","preimage_sha256":null}"#;
    ws.queue_approval(approval_for(
        "write_file",
        args,
        "someone-else",
        1000,
        "nonce-owner-1",
    ));
    let outcome = ws.execute("write_file", args);
    assert!(matches!(outcome, ToolOutcome::Denied(_)), "{outcome:?}");
    assert!(!dir.path().join("a.txt").exists());
}

// ----------------------------------------------------- confinement denials ---

#[test]
fn traversal_absolute_secret_and_device_paths_are_denied() {
    let (dir, mut ws) = workspace();
    fs::write(dir.path().join("ok.txt"), b"ok").unwrap();

    for bad in [
        "../outside.txt",
        "sub/../../outside.txt",
        "/etc/passwd",
        ".ssh/config",
        "home/.ssh/id_rsa",
        ".env",
        "certs/server.pem",
        "keys/private.key",
        "auth.json",
        ".hermes/config.toml",
    ] {
        let args = serde_json::json!({"path": bad}).to_string();
        let outcome = ws.execute("read_file", &args);
        assert!(
            matches!(outcome, ToolOutcome::Denied(_)),
            "path {bad:?} should be denied, got {outcome:?}"
        );
    }
    assert_eq!(
        assert_ok(ws.execute("read_file", r#"{"path":"ok.txt"}"#)),
        "ok"
    );

    // Device/proc targets are denied before any I/O.
    let mut root_ws = Workspace::new("/").unwrap().with_policy(all_policy());
    assert!(matches!(
        root_ws.execute("read_file", r#"{"path":"dev/null"}"#),
        ToolOutcome::Denied(_)
    ));
    assert!(matches!(
        root_ws.execute("read_file", r#"{"path":"proc/self/status"}"#),
        ToolOutcome::Denied(_)
    ));

    // Special files are denied.
    let sock = dir.path().join("ipc.sock");
    let _listener = UnixListener::bind(&sock).unwrap();
    assert!(matches!(
        ws.execute("read_file", r#"{"path":"ipc.sock"}"#),
        ToolOutcome::Denied(_)
    ));
}

#[test]
fn symlink_escape_and_symlink_write_are_denied() {
    let (dir, mut ws) = workspace();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), b"outside").unwrap();
    symlink(
        outside.path().join("secret.txt"),
        dir.path().join("escape.txt"),
    )
    .unwrap();
    symlink(outside.path(), dir.path().join("escape-dir")).unwrap();
    fs::write(dir.path().join("real.txt"), b"real").unwrap();
    symlink(dir.path().join("real.txt"), dir.path().join("inside-link")).unwrap();

    for bad in ["escape.txt", "escape-dir/secret.txt"] {
        let args = serde_json::json!({"path": bad}).to_string();
        let outcome = ws.execute("read_file", &args);
        assert!(
            matches!(outcome, ToolOutcome::Denied(_)),
            "{bad}: {outcome:?}"
        );
    }
    let args = r#"{"path":"escape-dir/new.txt","content":"x","preimage_sha256":null}"#;
    ws.queue_approval(approval_for(
        "write_file",
        args,
        "owner",
        1000,
        "nonce-sym-1",
    ));
    assert!(matches!(
        ws.execute("write_file", args),
        ToolOutcome::Denied(_)
    ));
    // Writing through a final symlink inside the workspace is refused.
    let args = r#"{"path":"inside-link","content":"x","preimage_sha256":null}"#;
    ws.queue_approval(approval_for(
        "write_file",
        args,
        "owner",
        1000,
        "nonce-sym-2",
    ));
    assert!(matches!(
        ws.execute("write_file", args),
        ToolOutcome::Denied(_)
    ));
    assert_eq!(
        fs::read_to_string(dir.path().join("real.txt")).unwrap(),
        "real"
    );
}

// ------------------------------------------------ search/status/validation ---

struct FixedSearch {
    hits: Vec<SearchHit>,
}

impl SearchSource for FixedSearch {
    fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        self.hits
            .iter()
            .filter(|hit| hit.snippet.contains(query) || hit.session.contains(query))
            .take(limit)
            .cloned()
            .collect()
    }
}

#[test]
fn session_search_uses_injected_source_and_bounds_output() {
    let dir = tempfile::tempdir().unwrap();
    let mut ws = Workspace::new(dir.path())
        .unwrap()
        .with_policy(all_policy())
        .with_search(Arc::new(FixedSearch {
            hits: vec![
                SearchHit::new("session-1", "host lab stopped responding").with_turn("turn-7"),
                SearchHit::new("session-2", "recovered after two probes"),
            ],
        }));

    let out = assert_ok(ws.execute("session_search", r#"{"query":"lab","limit":10}"#));
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["query"], "lab");
    assert_eq!(parsed["hits"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["hits"][0]["session"], "session-1");
    assert_eq!(parsed["hits"][0]["turn"], "turn-7");
    assert_eq!(parsed["truncated"], false);

    // Oversized search output is bounded to 16 KiB and marked.
    let mut huge_ws = Workspace::new(dir.path())
        .unwrap()
        .with_policy(all_policy())
        .with_search(Arc::new(FixedSearch {
            hits: (0..50)
                .map(|i| SearchHit::new(format!("s{i}"), "x".repeat(1024)))
                .collect(),
        }));
    let out = assert_ok(huge_ws.execute("session_search", r#"{"query":"s","limit":50}"#));
    assert!(out.len() <= 16 * 1024);
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["truncated"], true);
    assert_eq!(parsed["total_hits"], 50);
    assert!(parsed["hits"].as_array().unwrap().len() < 50);
}

#[test]
fn status_uses_injected_closure_and_bounds_output() {
    let dir = tempfile::tempdir().unwrap();
    let mut ws = Workspace::new(dir.path())
        .unwrap()
        .with_policy(all_policy())
        .with_status(|| "diagnostic ok: uptime 42s".to_string());
    assert_eq!(
        assert_ok(ws.execute("status", "{}")),
        "diagnostic ok: uptime 42s"
    );

    let mut huge_ws = Workspace::new(dir.path())
        .unwrap()
        .with_policy(all_policy())
        .with_status(|| "s".repeat(20 * 1024));
    let out = assert_ok(huge_ws.execute("status", "{}"));
    assert!(out.len() <= 16 * 1024);
    assert!(out.contains("[truncated:"));
    assert!(out.contains("bytes omitted]"));
}

#[test]
fn unknown_tools_and_invalid_arguments_are_rejected() {
    let (dir, mut ws) = workspace();
    fs::write(dir.path().join("a.txt"), b"a").unwrap();

    assert!(matches!(
        ws.execute("shell_exec", "{}"),
        ToolOutcome::Denied(_)
    ));
    assert!(matches!(
        ws.execute("read_file", "not json"),
        ToolOutcome::Err(_)
    ));
    assert!(matches!(
        ws.execute("read_file", r#"{"path":"a.txt","bogus":1}"#),
        ToolOutcome::Err(_)
    ));
    assert!(matches!(
        ws.execute("read_file", r#"{"path":"a.txt","max_bytes":999999}"#),
        ToolOutcome::Err(_)
    ));
    assert!(matches!(
        ws.execute("status", r#"{"extra":1}"#),
        ToolOutcome::Err(_)
    ));
    let oversized = format!(
        r#"{{"path":"a.txt","content":"{}"}}"#,
        "z".repeat(17 * 1024)
    );
    assert!(matches!(
        ws.execute("write_file", &oversized),
        ToolOutcome::Err(_)
    ));
}
