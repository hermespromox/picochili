//! Declarative, bounded tool pipelines.
//!
//! A pipeline is a fixed list of at most [`MAX_PIPELINE_STEPS`] tool calls with
//! static tool names, JSON object argument templates and optional simple
//! conditionals. Templates support only two substitutions (`{{input}}` and
//! `{{prev}}`); there is no scripting engine, no expression language and no
//! `eval`. Unknown/unsafe tool names, recursive workflows (`pipeline`,
//! `delegate`, `delegate_agents`), malformed schemas and oversized inputs or
//! outputs are rejected.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Maximum number of steps in one pipeline.
pub const MAX_PIPELINE_STEPS: usize = 8;
/// Maximum serialized output of one pipeline call.
pub const MAX_PIPELINE_OUTPUT_BYTES: usize = 16 * 1024;
/// Maximum input string given to one pipeline call.
pub const MAX_PIPELINE_INPUT_BYTES: usize = 16 * 1024;
/// Maximum length of a pipeline name.
pub const MAX_PIPELINE_NAME_BYTES: usize = 64;

fn default_arguments() -> Value {
    json!({})
}

/// Optional conditional attached to a step. The step runs only when every
/// configured condition holds for the current input/previous output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineWhen {
    #[serde(default)]
    pub input_contains: Option<String>,
    #[serde(default)]
    pub prev_contains: Option<String>,
}

/// One declarative step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineStep {
    pub tool: String,
    #[serde(default = "default_arguments")]
    pub arguments: Value,
    #[serde(default)]
    pub when: Option<PipelineWhen>,
}

/// A named declarative pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pipeline {
    pub name: String,
    pub steps: Vec<PipelineStep>,
}

/// Pipeline validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineError {
    InvalidName(String),
    NoSteps,
    TooManySteps(usize),
    UnsafeToolName(String),
    RecursiveTool(String),
    UnknownTool(String),
    UnknownFields { tool: String, field: String },
    ArgumentsNotObject(String),
    InputTooLarge(usize),
    OutputTooLarge(usize),
    DisabledTool(String),
}

impl fmt::Display for PipelineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipelineError::InvalidName(name) => write!(
                f,
                "pipeline name must be 1..={MAX_PIPELINE_NAME_BYTES} chars of ASCII letters, digits, `-` or `_`: {name:?}"
            ),
            PipelineError::NoSteps => f.write_str("pipeline must contain at least one step"),
            PipelineError::TooManySteps(count) => write!(
                f,
                "pipeline has {count} steps, maximum is {MAX_PIPELINE_STEPS}"
            ),
            PipelineError::UnsafeToolName(name) => {
                write!(f, "pipeline step has an unsafe tool name: {name:?}")
            }
            PipelineError::RecursiveTool(name) => write!(
                f,
                "recursive workflow step `{name}` is not allowed inside a pipeline"
            ),
            PipelineError::UnknownTool(name) => {
                write!(f, "pipeline step references unknown tool `{name}`")
            }
            PipelineError::UnknownFields { tool, field } => {
                write!(f, "pipeline step `{tool}` has unknown argument field `{field}`")
            }
            PipelineError::ArgumentsNotObject(tool) => {
                write!(f, "pipeline step `{tool}` arguments must be a JSON object")
            }
            PipelineError::InputTooLarge(size) => write!(
                f,
                "pipeline input is {size} bytes, limit is {MAX_PIPELINE_INPUT_BYTES}"
            ),
            PipelineError::OutputTooLarge(size) => write!(
                f,
                "pipeline output is {size} bytes, limit is {MAX_PIPELINE_OUTPUT_BYTES}"
            ),
            PipelineError::DisabledTool(name) => {
                write!(f, "pipeline step `{name}` is disabled or not granted")
            }
        }
    }
}

impl std::error::Error for PipelineError {}

/// Validate a pipeline against the static tool metadata and the tools actually
/// visible for this turn.
pub fn validate_pipeline(
    pipeline: &Pipeline,
    visible_tools: &[String],
) -> Result<(), PipelineError> {
    let name = pipeline.name.as_str();
    if name.is_empty()
        || name.len() > MAX_PIPELINE_NAME_BYTES
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(PipelineError::InvalidName(name.to_string()));
    }
    if pipeline.steps.is_empty() {
        return Err(PipelineError::NoSteps);
    }
    if pipeline.steps.len() > MAX_PIPELINE_STEPS {
        return Err(PipelineError::TooManySteps(pipeline.steps.len()));
    }
    for step in &pipeline.steps {
        let tool = step.tool.as_str();
        if tool.is_empty()
            || tool.len() > 128
            || !tool
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(PipelineError::UnsafeToolName(tool.to_string()));
        }
        if is_recursive_tool(tool) {
            return Err(PipelineError::RecursiveTool(tool.to_string()));
        }
        let meta = crate::registry::builtin_meta(tool)
            .ok_or_else(|| PipelineError::UnknownTool(tool.to_string()))?;
        if !visible_tools.iter().any(|visible| visible == tool) {
            return Err(PipelineError::DisabledTool(tool.to_string()));
        }
        let Some(object) = step.arguments.as_object() else {
            return Err(PipelineError::ArgumentsNotObject(tool.to_string()));
        };
        for key in object.keys() {
            if !meta.arg_fields.contains(&key.as_str()) {
                return Err(PipelineError::UnknownFields {
                    tool: tool.to_string(),
                    field: key.clone(),
                });
            }
        }
        let serialized = serde_json::to_string(&step.arguments).unwrap_or_default();
        if serialized.len() > crate::schema::MAX_ARGS_BYTES {
            return Err(PipelineError::InputTooLarge(serialized.len()));
        }
    }
    Ok(())
}

/// Tools that would run arbitrary workflows and must never be nested.
pub fn is_recursive_tool(name: &str) -> bool {
    matches!(name, "pipeline" | "delegate" | "delegate_agents")
}

/// Evaluate a step conditional against the current input and previous output.
pub fn condition_holds(when: Option<&PipelineWhen>, input: &str, prev: Option<&str>) -> bool {
    let Some(when) = when else {
        return true;
    };
    if let Some(needle) = &when.input_contains {
        if !input.contains(needle) {
            return false;
        }
    }
    if let Some(needle) = &when.prev_contains {
        match prev {
            Some(prev) if prev.contains(needle) => {}
            _ => return false,
        }
    }
    true
}

/// Substitute `{{input}}` and `{{prev}}` inside string values of a JSON value.
/// Only exact template tokens are replaced; nothing is evaluated.
pub fn substitute_arguments(template: &Value, input: &str, prev: Option<&str>) -> Value {
    match template {
        Value::String(text) => Value::String(
            text.replace("{{input}}", input)
                .replace("{{prev}}", prev.unwrap_or("")),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| substitute_arguments(v, input, prev))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute_arguments(v, input, prev)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Pipeline {
        Pipeline {
            name: "check".to_string(),
            steps: vec![PipelineStep {
                tool: "read_file".to_string(),
                arguments: json!({"path": "{{input}}"}),
                when: None,
            }],
        }
    }

    #[test]
    fn validates_visible_known_steps() {
        let visible = vec!["read_file".to_string(), "list_dir".to_string()];
        assert!(validate_pipeline(&sample(), &visible).is_ok());
    }

    #[test]
    fn rejects_recursive_unknown_unsafe_and_unavailable_tools() {
        let visible = vec!["read_file".to_string(), "pipeline".to_string()];
        let mut recursive = sample();
        recursive.steps[0].tool = "pipeline".to_string();
        assert_eq!(
            validate_pipeline(&recursive, &visible),
            Err(PipelineError::RecursiveTool("pipeline".to_string()))
        );
        let mut unknown = sample();
        unknown.steps[0].tool = "shell_exec".to_string();
        assert_eq!(
            validate_pipeline(&unknown, &visible),
            Err(PipelineError::UnknownTool("shell_exec".to_string()))
        );
        let mut unsafe_name = sample();
        unsafe_name.steps[0].tool = "read file;rm".to_string();
        assert_eq!(
            validate_pipeline(&unsafe_name, &visible),
            Err(PipelineError::UnsafeToolName("read file;rm".to_string()))
        );
        let mut disabled = sample();
        disabled.steps[0].tool = "list_dir".to_string();
        disabled.steps[0].arguments = json!({});
        assert_eq!(
            validate_pipeline(&disabled, &["read_file".to_string()]),
            Err(PipelineError::DisabledTool("list_dir".to_string()))
        );
    }

    #[test]
    fn rejects_malformed_schemas_and_bounds() {
        let visible = vec!["read_file".to_string()];
        let mut bad_field = sample();
        bad_field.steps[0].arguments = json!({"path": "x", "bogus": 1});
        assert_eq!(
            validate_pipeline(&bad_field, &visible),
            Err(PipelineError::UnknownFields {
                tool: "read_file".to_string(),
                field: "bogus".to_string()
            })
        );
        let mut bad_args = sample();
        bad_args.steps[0].arguments = json!(["not", "object"]);
        assert_eq!(
            validate_pipeline(&bad_args, &visible),
            Err(PipelineError::ArgumentsNotObject("read_file".to_string()))
        );
        let mut too_many = sample();
        too_many.steps = vec![sample().steps[0].clone(); MAX_PIPELINE_STEPS + 1];
        assert_eq!(
            validate_pipeline(&too_many, &visible),
            Err(PipelineError::TooManySteps(MAX_PIPELINE_STEPS + 1))
        );
        assert!(validate_pipeline(&sample(), &visible).is_ok());
        let empty = Pipeline {
            name: "empty".to_string(),
            steps: Vec::new(),
        };
        assert_eq!(
            validate_pipeline(&empty, &visible),
            Err(PipelineError::NoSteps)
        );
        let bad_name = Pipeline {
            name: "../escape".to_string(),
            steps: sample().steps,
        };
        assert!(matches!(
            validate_pipeline(&bad_name, &visible),
            Err(PipelineError::InvalidName(_))
        ));
    }

    #[test]
    fn substitutes_and_conditions_without_eval() {
        let value = json!({"a": "x{{input}}y", "b": ["{{prev}}"], "n": 3});
        let out = substitute_arguments(&value, "IN", Some("PAST"));
        assert_eq!(out, json!({"a": "xINy", "b": ["PAST"], "n": 3}));
        let when = PipelineWhen {
            input_contains: Some("IN".to_string()),
            prev_contains: Some("PAST".to_string()),
        };
        assert!(condition_holds(Some(&when), "xINx", Some("PAST")));
        assert!(!condition_holds(Some(&when), "nope", Some("PAST")));
        assert!(!condition_holds(Some(&when), "xINx", Some("now")));
        assert!(condition_holds(None, "", None));
    }
}
