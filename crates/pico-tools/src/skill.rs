//! Model-facing `skill` tool: bounded catalog listing, active skill body reads
//! and non-mutating pending proposals.

use pico_agent::{bound_tool_output, ToolExecutor, ToolOutcome, ToolSpec};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::schema::MAX_ARGS_BYTES;

/// Maximum bytes of catalog excerpt returned by `skill list`.
pub const SKILL_LIST_MAX_BYTES: usize = 8 * 1024;
/// Maximum bytes of skill body returned by `skill read`.
pub const SKILL_READ_MAX_BYTES: usize = 32 * 1024;
/// Default catalog page size.
pub const DEFAULT_SKILL_PAGE_SIZE: usize = 20;
/// Maximum catalog page size accepted from the model.
pub const MAX_SKILL_PAGE_SIZE: usize = 50;

/// Injected storage backend for the `skill` tool.
///
/// `propose` stores a pending proposal (never applies it) and returns its id.
pub trait SkillBackend {
    fn list(&mut self, page: usize, page_size: usize) -> Result<String, String>;
    fn read(&mut self, name: &str) -> Result<String, String>;
    fn propose(&mut self, name: &str, body: &str) -> Result<String, String>;
}

fn default_page_size() -> usize {
    DEFAULT_SKILL_PAGE_SIZE
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillArgs {
    action: String,
    #[serde(default)]
    page: usize,
    #[serde(default = "default_page_size")]
    page_size: usize,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "read", "propose"],
                "description": "list the catalog, read an active skill body, or propose a pending skill"
            },
            "page": {"type": "integer", "minimum": 0, "default": 0},
            "page_size": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_SKILL_PAGE_SIZE,
                "default": DEFAULT_SKILL_PAGE_SIZE
            },
            "name": {"type": "string", "description": "Skill name for read/propose"},
            "body": {"type": "string", "description": "Full skill body for propose"}
        },
        "required": ["action"],
        "additionalProperties": false
    })
}

/// `ToolExecutor` wrapper exposing the `skill` tool to the model.
pub struct SkillTool<B> {
    backend: B,
}

impl<B: SkillBackend> SkillTool<B> {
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

fn execute_skill<B: SkillBackend>(backend: &mut B, args_json: &str) -> ToolOutcome {
    if args_json.len() > MAX_ARGS_BYTES {
        return ToolOutcome::Err(format!(
            "serialized arguments are {} bytes, limit is {}",
            args_json.len(),
            MAX_ARGS_BYTES
        ));
    }
    let args: SkillArgs = match serde_json::from_str(args_json) {
        Ok(args) => args,
        Err(err) => return ToolOutcome::Err(format!("invalid skill arguments: {err}")),
    };
    match args.action.as_str() {
        "list" => {
            if args.page_size == 0 || args.page_size > MAX_SKILL_PAGE_SIZE {
                return ToolOutcome::Err(format!(
                    "skill page_size must be between 1 and {MAX_SKILL_PAGE_SIZE}"
                ));
            }
            match backend.list(args.page, args.page_size) {
                Ok(excerpt) => ToolOutcome::Ok(bound_tool_output(&excerpt, SKILL_LIST_MAX_BYTES)),
                Err(err) => ToolOutcome::Err(err),
            }
        }
        "read" => {
            let Some(name) = args.name.filter(|n| !n.trim().is_empty()) else {
                return ToolOutcome::Err("skill read requires non-empty `name`".to_string());
            };
            match backend.read(&name) {
                Ok(body) => ToolOutcome::Ok(bound_tool_output(&body, SKILL_READ_MAX_BYTES)),
                Err(err) => ToolOutcome::Err(err),
            }
        }
        "propose" => {
            let Some(name) = args.name.filter(|n| !n.trim().is_empty()) else {
                return ToolOutcome::Err("skill propose requires non-empty `name`".to_string());
            };
            let Some(body) = args.body.filter(|b| !b.is_empty()) else {
                return ToolOutcome::Err("skill propose requires non-empty `body`".to_string());
            };
            match backend.propose(&name, &body) {
                Ok(id) => ToolOutcome::Ok(format!(
                    "pending_id={id}\nstatus=pending\nname={name}\nno skill change was applied; review with `skills diff {id}` and confirm with `skills approve {id}`"
                )),
                Err(err) => ToolOutcome::Err(err),
            }
        }
        other => ToolOutcome::Err(format!(
            "unknown skill action `{other}`: expected list, read or propose"
        )),
    }
}

impl<B: SkillBackend> ToolExecutor for SkillTool<B> {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec::new(
            "skill",
            "List the skill catalog (bounded page), read one active skill body (bounded 32 KiB), or propose a pending skill change the owner must confirm.",
            parameters(),
        )]
    }

    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome {
        if name != "skill" {
            return ToolOutcome::Denied(format!("tool `{name}` is not available"));
        }
        execute_skill(&mut self.backend, arguments_json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeSkills {
        catalog: String,
        body: String,
        proposals: Vec<(String, String)>,
    }

    impl SkillBackend for FakeSkills {
        fn list(&mut self, _page: usize, _page_size: usize) -> Result<String, String> {
            Ok(self.catalog.clone())
        }

        fn read(&mut self, _name: &str) -> Result<String, String> {
            if self.body.is_empty() {
                Err("skill not found".to_string())
            } else {
                Ok(self.body.clone())
            }
        }

        fn propose(&mut self, name: &str, body: &str) -> Result<String, String> {
            self.proposals.push((name.to_string(), body.to_string()));
            Ok(format!("p-{:016x}", self.proposals.len()))
        }
    }

    #[test]
    fn list_read_and_propose_work() {
        let mut fake = FakeSkills {
            catalog: "disk-check: Check free space first.\n".to_string(),
            body: "Check free space first.\n".to_string(),
            proposals: Vec::new(),
        };
        let listed = execute_skill(&mut fake, r#"{"action":"list","page":0}"#);
        match listed {
            ToolOutcome::Ok(text) => assert!(text.contains("disk-check")),
            other => panic!("expected Ok, got {other:?}"),
        }
        let read = execute_skill(&mut fake, r#"{"action":"read","name":"disk-check"}"#);
        match read {
            ToolOutcome::Ok(text) => assert!(text.contains("free space")),
            other => panic!("expected Ok, got {other:?}"),
        }
        let proposed = execute_skill(
            &mut fake,
            r#"{"action":"propose","name":"disk-check","body":"Check free space first.\nThen inspect SMART."}"#,
        );
        match proposed {
            ToolOutcome::Ok(text) => assert!(text.contains("pending_id=p-"), "{text}"),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(fake.proposals.len(), 1);
        assert_eq!(fake.proposals[0].0, "disk-check");
    }

    #[test]
    fn oversized_body_read_is_truncated_with_marker() {
        let mut fake = FakeSkills {
            body: "b".repeat(SKILL_READ_MAX_BYTES + 200),
            ..Default::default()
        };
        match execute_skill(&mut fake, r#"{"action":"read","name":"big"}"#) {
            ToolOutcome::Ok(text) => {
                assert!(text.len() <= SKILL_READ_MAX_BYTES);
                assert!(text.contains("[truncated:"), "{text}");
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn catalog_excerpt_is_bounded() {
        let mut fake = FakeSkills {
            catalog: "x".repeat(SKILL_LIST_MAX_BYTES + 500),
            ..Default::default()
        };
        match execute_skill(&mut fake, r#"{"action":"list"}"#) {
            ToolOutcome::Ok(text) => {
                assert!(text.len() <= SKILL_LIST_MAX_BYTES);
                assert!(text.contains("[truncated:"));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn oversize_args_unknown_fields_and_unknown_action_error() {
        let mut fake = FakeSkills::default();
        let huge = format!(
            r#"{{"action":"propose","name":"s","body":"{}"}}"#,
            "x".repeat(MAX_ARGS_BYTES + 10)
        );
        assert!(matches!(
            execute_skill(&mut fake, &huge),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_skill(&mut fake, r#"{"action":"list","bogus":true}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_skill(&mut fake, r#"{"action":"delete","name":"x"}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_skill(&mut fake, r#"{"action":"propose","name":"x"}"#),
            ToolOutcome::Err(_)
        ));
        assert!(matches!(
            execute_skill(&mut fake, r#"{"action":"list","page_size":999}"#),
            ToolOutcome::Err(_)
        ));
        assert!(fake.proposals.is_empty());
    }
}
