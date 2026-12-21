//! Model-facing `memory` tool: bounded `show` and non-mutating `propose`.
//!
//! `add`/`replace`/`remove` never touch the memory files directly. They call
//! the injected [`MemoryBackend::propose`] which must persist a pending
//! proposal and return its id; only the owner can confirm it later.

use std::fmt;

use pico_agent::{bound_tool_output, ToolExecutor, ToolOutcome, ToolSpec};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::schema::MAX_ARGS_BYTES;

/// Maximum bytes of memory content returned by `memory show`.
pub const MEMORY_SHOW_MAX_BYTES: usize = 8 * 1024;

/// Which memory document a call targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryScope {
    Memory,
    User,
}

impl MemoryScope {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "memory" | "memory.md" => Ok(Self::Memory),
            "user" | "user.md" => Ok(Self::User),
            other => Err(format!(
                "invalid memory scope `{other}`: expected `memory` or `user`"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::User => "user",
        }
    }
}

impl fmt::Display for MemoryScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Injected storage backend for the `memory` tool.
///
/// Implementations must not create or mutate memory files from `propose`;
/// `propose` stores a pending proposal and returns its id.
pub trait MemoryBackend {
    fn show(&mut self, scope: MemoryScope) -> Result<String, String>;
    fn propose(
        &mut self,
        scope: MemoryScope,
        action: &str,
        text: &str,
        old: Option<&str>,
    ) -> Result<String, String>;
}

fn default_scope() -> String {
    "memory".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryArgs {
    action: String,
    #[serde(default = "default_scope")]
    scope: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    old: Option<String>,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["show", "add", "replace", "remove"],
                "description": "show reads; add/replace/remove create an owner-confirmed pending proposal"
            },
            "scope": {
                "type": "string",
                "enum": ["memory", "user"],
                "default": "memory"
            },
            "text": {"type": "string", "description": "Text to add, new text for replace, or text to remove"},
            "old": {"type": "string", "description": "Existing text to replace or remove"}
        },
        "required": ["action"],
        "additionalProperties": false
    })
}

/// `ToolExecutor` wrapper exposing the `memory` tool to the model.
pub struct MemoryTool<B> {
    backend: B,
}

impl<B: MemoryBackend> MemoryTool<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }
}

fn execute_memory<B: MemoryBackend>(backend: &mut B, args_json: &str) -> ToolOutcome {
    if args_json.len() > MAX_ARGS_BYTES {
        return ToolOutcome::Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            args_json.len(),
            MAX_ARGS_BYTES
        ));
    }
    let args: MemoryArgs = match serde_json::from_str(args_json) {
        Ok(args) => args,
        Err(err) => return ToolOutcome::Err(format!("invalid memory arguments: {err}")),
    };
    let scope = match MemoryScope::parse(&args.scope) {
        Ok(scope) => scope,
        Err(err) => return ToolOutcome::Err(err),
    };
    match args.action.as_str() {
        "show" => match backend.show(scope) {
            Ok(content) => {
                let bounded = bound_tool_output(&content, MEMORY_SHOW_MAX_BYTES);
                ToolOutcome::Ok(bounded)
            }
            Err(err) => ToolOutcome::Err(err),
        },
        action @ ("add" | "replace" | "remove") => {
            let (text, old) = match action {
                "add" => {
                    let Some(text) = args.text.filter(|t| !t.is_empty()) else {
                        return ToolOutcome::Err(
                            "memory add requires non-empty `text`".to_string(),
                        );
                    };
                    (text, None)
                }
                "replace" => {
                    let Some(old) = args.old.filter(|o| !o.is_empty()) else {
                        return ToolOutcome::Err(
                            "memory replace requires non-empty `old`".to_string(),
                        );
                    };
                    let Some(text) = args.text.filter(|t| !t.is_empty()) else {
                        return ToolOutcome::Err(
                            "memory replace requires non-empty `text`".to_string(),
                        );
                    };
                    (text, Some(old))
                }
                "remove" => {
                    let target = args
                        .text
                        .filter(|t| !t.is_empty())
                        .or_else(|| args.old.filter(|o| !o.is_empty()));
                    let Some(target) = target else {
                        return ToolOutcome::Err(
                            "memory remove requires non-empty `text` or `old`".to_string(),
                        );
                    };
                    (target, None)
                }
                _ => unreachable!(),
            };
            match backend.propose(scope, action, &text, old.as_deref()) {
                Ok(id) => ToolOutcome::Ok(format!(
                    "pending_id={id}\nstatus=pending\naction={action}\nscope={scope}\nno memory change was applied; the owner must confirm pending id {id}"
                )),
                Err(err) => ToolOutcome::Err(err),
            }
        }
        other => ToolOutcome::Err(format!(
            "unknown memory action `{other}`: expected show, add, replace or remove"
        )),
    }
}

impl<B: MemoryBackend> ToolExecutor for MemoryTool<B> {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec::new(
            "memory",
            "Read or propose changes to owner memory (MEMORY.md/USER.md). `show` reads bounded content; add/replace/remove only create a pending proposal the owner must confirm.",
            parameters(),
        )]
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if name != "memory" {
            return ToolOutcome::Denied(format!("tool `{name}` is not available"));
        }
        execute_memory(&mut self.backend, arguments_json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeMemory {
        content: String,
        proposals: Vec<(MemoryScope, String, String, Option<String>)>,
        created_file: bool,
    }

    impl MemoryBackend for FakeMemory {
        fn show(&mut self, _scope: MemoryScope) -> Result<String, String> {
            Ok(self.content.clone())
        }

        fn propose(
            &mut self,
            scope: MemoryScope,
            action: &str,
            text: &str,
            old: Option<&str>,
        ) -> Result<String, String> {
            self.proposals.push((
                scope,
                action.to_string(),
                text.to_string(),
                old.map(str::to_string),
            ));
            self.created_file = true;
            Ok(format!("m-{:016x}", self.proposals.len()))
        }
    }

    #[test]
    fn show_returns_bounded_content() {
        let mut tool = MemoryTool::new(FakeMemory::default());
        let outcome = tool.execute("memory", r#"{"action":"show","scope":"user"}"#);
        assert!(matches!(outcome, ToolOutcome::Ok(_)));
        // Oversized content is bounded with a truncation marker.
        let mut fake = FakeMemory {
            content: "a".repeat(MEMORY_SHOW_MAX_BYTES + 100),
            ..Default::default()
        };
        let out = execute_memory(&mut fake, r#"{"action":"show"}"#);
        match out {
            ToolOutcome::Ok(text) => {
                assert!(text.len() <= MEMORY_SHOW_MAX_BYTES);
                assert!(text.contains("[truncated:"), "{text}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn propose_never_mutates_and_returns_pending_id() {
        let mut fake = FakeMemory::default();
        let out = execute_memory(
            &mut fake,
            r#"{"action":"add","scope":"memory","text":"always be terse"}"#,
        );
        let ToolOutcome::Ok(text) = out else {
            panic!("expected Ok, got {out:?}");
        };
        assert!(text.contains("pending_id=m-"), "{text}");
        assert_eq!(fake.proposals.len(), 1);
        assert_eq!(fake.proposals[0].0, MemoryScope::Memory);
        assert_eq!(fake.proposals[0].1, "add");
        assert!(fake.content.is_empty());
    }

    #[test]
    fn replace_and_remove_pass_old_text() {
        let mut fake = FakeMemory::default();
        let _ = execute_memory(&mut fake, r#"{"action":"replace","old":"a","text":"b"}"#);
        let _ = execute_memory(&mut fake, r#"{"action":"remove","text":"b"}"#);
        assert_eq!(fake.proposals[0].3.as_deref(), Some("a"));
        assert_eq!(fake.proposals[1].1, "remove");
        assert_eq!(fake.proposals[1].2, "b");
    }

    #[test]
    fn oversize_args_and_unknown_fields_are_rejected() {
        let mut fake = FakeMemory::default();
        let huge = format!(
            r#"{{"action":"add","text":"{}"}}"#,
            "x".repeat(MAX_ARGS_BYTES + 10)
        );
        assert!(matches!(
            execute_memory(&mut fake, &huge),
            ToolOutcome::Err(_)
        ));
        let unknown = execute_memory(&mut fake, r#"{"action":"show","bogus":1}"#);
        assert!(matches!(unknown, ToolOutcome::Err(_)));
        assert!(fake.proposals.is_empty());
    }

    #[test]
    fn unknown_action_and_missing_fields_error() {
        let mut fake = FakeMemory::default();
        assert!(matches!(
            execute_memory(&mut fake, r#"{"action":"purge"}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_memory(&mut fake, r#"{"action":"add"}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_memory(&mut fake, r#"{"action":"replace","text":"x"}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_memory(&mut fake, r#"{"action":"show","scope":"nope"}"#),
            ToolOutcome::Err(_)
        ));
        assert!(fake.proposals.is_empty());
        let mut tool = MemoryTool::new(fake);
        assert!(matches!(
            tool.execute("other", "{}"),
            ToolOutcome::Denied(_)
        ));
    }
}
