//! External command hooks driven by lifecycle events.
//!
//! Hooks are child processes spawned without a shell. The JSON-encoded event is
//! written to their stdin and a JSON decision is read from their stdout. Any
//! hook failure fails open (allows the action) and is recorded in the outcome.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Default hook timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 5;
/// Default hook stdout capture cap in bytes.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 16 * 1024;

/// Lifecycle event delivered to subscribed hooks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HookEvent {
    TurnStart {
        channel: String,
        session_id: String,
    },
    TurnEnd {
        channel: String,
        session_id: String,
        ok: bool,
    },
    ToolBefore {
        tool: String,
        arguments_json: String,
    },
    ToolAfter {
        tool: String,
        result_json: String,
    },
    MessageReceived {
        channel: String,
        sender: String,
        text: String,
    },
}

impl HookEvent {
    /// Canonical event name, as used in hook manifests and JSON.
    pub fn name(&self) -> &'static str {
        match self {
            HookEvent::TurnStart { .. } => "turn_start",
            HookEvent::TurnEnd { .. } => "turn_end",
            HookEvent::ToolBefore { .. } => "tool_before",
            HookEvent::ToolAfter { .. } => "tool_after",
            HookEvent::MessageReceived { .. } => "message_received",
        }
    }
}

/// Names of events a hook may subscribe to.
pub const KNOWN_EVENTS: [&str; 5] = [
    "turn_start",
    "turn_end",
    "tool_before",
    "tool_after",
    "message_received",
];

fn is_known_event(name: &str) -> bool {
    KNOWN_EVENTS.contains(&name)
}

/// A single validated hook manifest entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hook {
    pub name: String,
    /// argv, executed directly without a shell.
    pub command: Vec<String>,
    /// Event names this hook subscribes to.
    pub events: Vec<String>,
    pub timeout_secs: u64,
    pub cwd: Option<String>,
}

impl Hook {
    /// Whether this hook subscribes to the given canonical event name.
    pub fn subscribes_to(&self, event: &str) -> bool {
        self.events.iter().any(|e| e == event)
    }
}

/// Parser and validator for hook manifests (`[[hook]]` tables).
pub struct HooksConfig;

impl HooksConfig {
    /// Parse and validate a TOML hook manifest.
    ///
    /// Every hook must have a non-empty name, argv and event list, subscribe
    /// only to known events, and use a timeout in `1..=60` seconds.
    pub fn parse(toml_str: &str) -> Result<Vec<Hook>, String> {
        let raw: RawHooksConfig =
            toml::from_str(toml_str).map_err(|e| format!("invalid hook manifest TOML: {e}"))?;

        let mut hooks = Vec::with_capacity(raw.hook.len());
        for (index, item) in raw.hook.into_iter().enumerate() {
            let name = item.name;
            if name.trim().is_empty() {
                return Err(format!("hook[{index}]: name must not be empty"));
            }
            if item.command.is_empty() {
                return Err(format!("hook '{}': command must not be empty", name));
            }
            if item.command[0].trim().is_empty() {
                return Err(format!(
                    "hook '{}': command program must not be empty",
                    name
                ));
            }
            if item.events.is_empty() {
                return Err(format!("hook '{}': events must not be empty", name));
            }
            for event in &item.events {
                if !is_known_event(event) {
                    return Err(format!(
                        "hook '{}': unknown event '{}' (expected one of: {})",
                        name,
                        event,
                        KNOWN_EVENTS.join(", ")
                    ));
                }
            }
            let timeout_secs = item.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
            if !(1..=60).contains(&timeout_secs) {
                return Err(format!(
                    "hook '{}': timeout_secs must be in 1..=60 (got {})",
                    name, timeout_secs
                ));
            }
            if let Some(cwd) = &item.cwd {
                if cwd.trim().is_empty() {
                    return Err(format!("hook '{}': cwd must not be empty", name));
                }
            }
            hooks.push(Hook {
                name,
                command: item.command,
                events: item.events,
                timeout_secs,
                cwd: item.cwd,
            });
        }
        Ok(hooks)
    }
}

#[derive(Deserialize)]
struct RawHooksConfig {
    #[serde(default)]
    hook: Vec<RawHook>,
}

#[derive(Deserialize)]
struct RawHook {
    name: String,
    command: Vec<String>,
    events: Vec<String>,
    timeout_secs: Option<u64>,
    cwd: Option<String>,
}

/// Decision returned by a hook chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HookDecision {
    Allow,
    Block {
        reason: String,
    },
    Modify {
        arguments_json: Option<String>,
        text: Option<String>,
    },
}

/// Outcome of running an event through the registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookOutcome {
    pub decision: HookDecision,
    /// Number of hooks executed before the chain ended or completed.
    pub ran: usize,
    /// Fail-open error strings, prefixing each with `hook '<name>': `.
    pub errors: Vec<String>,
}

/// Registered hooks evaluated in order on each event.
#[derive(Debug, Clone)]
pub struct HookRegistry {
    hooks: Vec<Hook>,
    max_output_bytes: usize,
}

impl HookRegistry {
    /// Create a registry with a bounded stdout cap per hook invocation.
    pub fn new(hooks: Vec<Hook>, max_output_bytes: usize) -> Self {
        Self {
            hooks,
            max_output_bytes,
        }
    }

    /// Run the hook chain and return only the final decision.
    pub fn run(&self, event: &HookEvent) -> HookDecision {
        self.run_detailed(event).decision
    }

    /// Run the hook chain, recording failures and the number of hooks executed.
    ///
    /// The first `Block` or `Modify` decision stops the chain; hooks after it
    /// are skipped. Errors and timeouts fail open and the chain continues.
    pub fn run_detailed(&self, event: &HookEvent) -> HookOutcome {
        let event_name = event.name();
        let event_json = match serde_json::to_vec(event) {
            Ok(bytes) => bytes,
            Err(err) => {
                return HookOutcome {
                    decision: HookDecision::Allow,
                    ran: 0,
                    errors: vec![format!("failed to serialize event: {err}")],
                };
            }
        };

        let mut decision = HookDecision::Allow;
        let mut ran = 0usize;
        let mut errors = Vec::new();

        for hook in &self.hooks {
            if !hook.subscribes_to(event_name) {
                continue;
            }
            ran += 1;
            match run_hook(hook, &event_json, self.max_output_bytes) {
                Ok(HookDecision::Allow) => {}
                Ok(other) => {
                    decision = other;
                    break;
                }
                Err(err) => errors.push(format!("hook '{}': {err}", hook.name)),
            }
        }

        HookOutcome {
            decision,
            ran,
            errors,
        }
    }
}

fn minimal_path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into())
}

fn run_hook(
    hook: &Hook,
    event_json: &[u8],
    max_output_bytes: usize,
) -> Result<HookDecision, String> {
    let mut command = Command::new(&hook.command[0]);
    command
        .args(&hook.command[1..])
        .env_clear()
        .env("PATH", minimal_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(cwd) = &hook.cwd {
        command.current_dir(cwd);
    }

    // A freshly written script can briefly fail with ETXTBSY ("Text file busy")
    // when another thread forked while the script's write handle was still open.
    // Retry a few times with a short backoff before giving up.
    let mut spawn_attempt = 0u32;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(err)
                if (err.raw_os_error() == Some(26) /* ETXTBSY */
                    || err.kind() == std::io::ErrorKind::ExecutableFileBusy)
                    && spawn_attempt < 20 =>
            {
                spawn_attempt += 1;
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(format!("spawn failed: {err}")),
        }
    };

    let mut stdin = child.stdin.take().ok_or("missing child stdin")?;
    let stdout = child.stdout.take().ok_or("missing child stdout")?;

    let input = event_json.to_vec();
    let writer = thread::spawn(move || {
        // A child that exits early closes stdin; a broken pipe is not an error.
        let _ = stdin.write_all(&input);
        drop(stdin);
    });

    let reader = thread::spawn(move || capture_bounded(stdout, max_output_bytes));

    let timeout = Duration::from_secs(hook.timeout_secs);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = writer.join();
                let _ = reader.join();
                return Err(format!("wait failed: {err}"));
            }
        }
    };

    let _ = writer.join();
    let captured = reader
        .join()
        .map_err(|_| "reader thread panicked".to_string())?;

    let status = match status {
        Some(status) => status,
        None => return Err(format!("timed out after {}s", hook.timeout_secs)),
    };

    if !status.success() {
        return Err(format!("exited with {status}"));
    }

    let (output, truncated) = captured;
    if truncated {
        return Err(format!("output exceeded {max_output_bytes} bytes"));
    }

    let text = String::from_utf8(output).map_err(|e| format!("output is not UTF-8: {e}"))?;
    parse_decision(&text).map_err(|e| format!("malformed hook output: {e}"))
}

fn capture_bounded<R: Read>(mut reader: R, max_output_bytes: usize) -> (Vec<u8>, bool) {
    let mut captured = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_output_bytes.saturating_sub(captured.len());
                if n > remaining {
                    captured.extend_from_slice(&chunk[..remaining]);
                    truncated = true;
                } else {
                    captured.extend_from_slice(&chunk[..n]);
                }
                // Keep draining after truncation so the child never blocks on a
                // full pipe and can exit (or be killed on timeout).
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (captured, truncated)
}

fn parse_decision(text: &str) -> Result<HookDecision, String> {
    let value: serde_json::Value =
        serde_json::from_str(text.trim()).map_err(|e| format!("invalid JSON: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "expected a JSON object".to_string())?;

    let action = object
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing string field 'action'".to_string())?;

    match action {
        "allow" => Ok(HookDecision::Allow),
        "block" => {
            let reason = optional_string(object, "reason")?.unwrap_or_default();
            Ok(HookDecision::Block { reason })
        }
        "modify" => Ok(HookDecision::Modify {
            arguments_json: optional_string(object, "arguments_json")?,
            text: optional_string(object, "text")?,
        }),
        other => Err(format!("unknown action '{other}'")),
    }
}

fn optional_string(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<Option<String>, String> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("field '{field}' must be a string")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> HookEvent {
        HookEvent::TurnStart {
            channel: "cli".into(),
            session_id: "s1".into(),
        }
    }

    fn hook(name: &str, argv: &[&str], events: &[&str], timeout_secs: u64) -> Hook {
        Hook {
            name: name.into(),
            command: argv.iter().map(|s| (*s).to_string()).collect(),
            events: events.iter().map(|s| (*s).to_string()).collect(),
            timeout_secs,
            cwd: None,
        }
    }

    #[test]
    fn parses_valid_manifest_with_defaults_and_overrides() {
        let toml = r#"
            [[hook]]
            name = "audit"
            command = ["/bin/echo", '{"action":"allow"}']
            events = ["turn_start", "tool_before"]

            [[hook]]
            name = "guard"
            command = ["/bin/echo", '{"action":"block","reason":"nope"}']
            events = ["tool_before"]
            timeout_secs = 12
            cwd = "/tmp"
        "#;
        let hooks = HooksConfig::parse(toml).unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[0].name, "audit");
        assert_eq!(hooks[0].timeout_secs, 5);
        assert_eq!(hooks[0].cwd, None);
        assert_eq!(hooks[0].events, vec!["turn_start", "tool_before"]);
        assert_eq!(hooks[1].timeout_secs, 12);
        assert_eq!(hooks[1].cwd.as_deref(), Some("/tmp"));
        assert_eq!(hooks[1].command[0], "/bin/echo");
    }

    #[test]
    fn rejects_invalid_manifests() {
        let cases = [
            ("[[hook]]\ncommand=[\"/bin/true\"]\nevents=[\"turn_start\"]", "empty name"),
            ("[[hook]]\nname=\"a\"\ncommand=[]\nevents=[\"turn_start\"]", "empty command"),
            ("[[hook]]\nname=\"a\"\ncommand=[\"/bin/true\"]\nevents=[]", "empty events"),
            ("[[hook]]\nname=\"a\"\ncommand=[\"/bin/true\"]\nevents=[\"bogus\"]", "unknown event"),
            ("[[hook]]\nname=\"a\"\ncommand=[\"/bin/true\"]\nevents=[\"turn_start\"]\ntimeout_secs=0", "timeout low"),
            ("[[hook]]\nname=\"a\"\ncommand=[\"/bin/true\"]\nevents=[\"turn_start\"]\ntimeout_secs=61", "timeout high"),
            ("not valid toml [", "malformed toml"),
            ("[[hook]]\nname=\"a\"\ncommand=\"/bin/true\"\nevents=[\"turn_start\"]", "string command"),
        ];
        for (toml, label) in cases {
            assert!(HooksConfig::parse(toml).is_err(), "expected error: {label}");
        }
    }

    #[test]
    fn filters_events() {
        let hooks = vec![hook(
            "blocker",
            &["/bin/echo", r#"{"action":"block","reason":"nope"}"#],
            &["turn_start"],
            5,
        )];
        let registry = HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES);

        let tool = HookEvent::ToolBefore {
            tool: "bash".into(),
            arguments_json: "{}".into(),
        };
        let outcome = registry.run_detailed(&tool);
        assert_eq!(outcome.decision, HookDecision::Allow);
        assert_eq!(outcome.ran, 0);
        assert!(outcome.errors.is_empty());

        let outcome = registry.run_detailed(&event());
        assert_eq!(
            outcome.decision,
            HookDecision::Block {
                reason: "nope".into()
            }
        );
        assert_eq!(outcome.ran, 1);
        assert!(outcome.errors.is_empty());
    }

    #[test]
    fn block_stops_chain_and_counts_only_run_hooks() {
        let hooks = vec![
            hook(
                "allow",
                &["/bin/echo", r#"{"action":"allow"}"#],
                &["turn_start"],
                5,
            ),
            hook(
                "block",
                &["/bin/echo", r#"{"action":"block","reason":"nope"}"#],
                &["turn_start"],
                5,
            ),
            hook(
                "modify",
                &["/bin/echo", r#"{"action":"modify","text":"changed"}"#],
                &["turn_start"],
                5,
            ),
        ];
        let registry = HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES);
        let outcome = registry.run_detailed(&event());
        assert_eq!(
            outcome.decision,
            HookDecision::Block {
                reason: "nope".into()
            }
        );
        assert_eq!(outcome.ran, 2);
        assert!(outcome.errors.is_empty());
    }

    #[test]
    fn modify_returns_fields_and_stops_chain() {
        let hooks = vec![
            hook(
                "modify",
                &[
                    "/bin/echo",
                    r#"{"action":"modify","arguments_json":"{\"x\":1}","text":"hello"}"#,
                ],
                &["turn_start"],
                5,
            ),
            hook(
                "block",
                &["/bin/echo", r#"{"action":"block","reason":"late"}"#],
                &["turn_start"],
                5,
            ),
        ];
        let registry = HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES);
        let outcome = registry.run_detailed(&event());
        assert_eq!(
            outcome.decision,
            HookDecision::Modify {
                arguments_json: Some(r#"{"x":1}"#.into()),
                text: Some("hello".into()),
            }
        );
        assert_eq!(outcome.ran, 1);
        assert!(outcome.errors.is_empty());
    }

    #[test]
    fn timeout_fails_open_and_records_error() {
        let hooks = vec![hook("slow", &["/bin/sleep", "5"], &["turn_start"], 1)];
        let registry = HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES);
        let started = Instant::now();
        let outcome = registry.run_detailed(&event());
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(outcome.decision, HookDecision::Allow);
        assert_eq!(outcome.ran, 1);
        assert_eq!(outcome.errors.len(), 1);
        assert!(outcome.errors[0].contains("timed out"));
    }

    #[test]
    fn malformed_output_fails_open_and_continues_chain() {
        let hooks = vec![
            hook("bad", &["/bin/echo", "not json"], &["turn_start"], 5),
            hook(
                "block",
                &["/bin/echo", r#"{"action":"block","reason":"after error"}"#],
                &["turn_start"],
                5,
            ),
        ];
        let registry = HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES);
        let outcome = registry.run_detailed(&event());
        assert_eq!(
            outcome.decision,
            HookDecision::Block {
                reason: "after error".into()
            }
        );
        assert_eq!(outcome.ran, 2);
        assert_eq!(outcome.errors.len(), 1);
        assert!(outcome.errors[0].contains("malformed"));
    }

    #[test]
    fn non_dict_and_unknown_action_fail_open() {
        for output in [
            "[]",
            r#"{"action":"explode"}"#,
            r#"{"action":"block","reason":7}"#,
        ] {
            let hooks = vec![hook("bad", &["/bin/echo", output], &["turn_start"], 5)];
            let registry = HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES);
            let outcome = registry.run_detailed(&event());
            assert_eq!(outcome.decision, HookDecision::Allow, "output: {output}");
            assert_eq!(outcome.errors.len(), 1, "output: {output}");
        }
    }

    #[test]
    fn output_cap_bounds_capture_and_fails_open() {
        let huge = "a".repeat(4096);
        let hooks = vec![hook("big", &["/bin/echo", &huge], &["turn_start"], 5)];
        let registry = HookRegistry::new(hooks, 64);
        let outcome = registry.run_detailed(&event());
        assert_eq!(outcome.decision, HookDecision::Allow);
        assert_eq!(outcome.ran, 1);
        assert_eq!(outcome.errors.len(), 1);
        assert!(outcome.errors[0].contains("exceeded 64 bytes"));
    }

    #[test]
    fn non_zero_exit_fails_open() {
        let hooks = vec![hook("fail", &["/bin/false"], &["turn_start"], 5)];
        let registry = HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES);
        let outcome = registry.run_detailed(&event());
        assert_eq!(outcome.decision, HookDecision::Allow);
        assert_eq!(outcome.errors.len(), 1);
        assert!(outcome.errors[0].contains("exited with"));
    }

    #[cfg(unix)]
    #[test]
    fn event_json_reaches_hook_stdin() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let capture = dir.path().join("captured.json");
        let script = dir.path().join("hook.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat > '{}'\nprintf '{{\"action\":\"allow\"}}'\n",
                capture.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let hooks = vec![hook(
            "capture",
            &[script.to_str().unwrap()],
            &["turn_end"],
            5,
        )];
        let registry = HookRegistry::new(hooks, DEFAULT_MAX_OUTPUT_BYTES);
        let event = HookEvent::TurnEnd {
            channel: "web".into(),
            session_id: "abc".into(),
            ok: true,
        };
        let outcome = registry.run_detailed(&event);
        assert_eq!(outcome.decision, HookDecision::Allow);
        assert!(outcome.errors.is_empty(), "errors: {:?}", outcome.errors);
        let raw = std::fs::read_to_string(&capture).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["event"], "turn_end");
        assert_eq!(parsed["channel"], "web");
        assert_eq!(parsed["session_id"], "abc");
        assert_eq!(parsed["ok"], true);
    }
}
