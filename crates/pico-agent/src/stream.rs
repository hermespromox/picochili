//! Provider-neutral streaming events and strict tool-call assembly.
//!
//! The provider layer decodes transport-specific chunks into [`StreamEvent`]s.
//! This module only understands those neutral events. Tool calls are assembled
//! by `index` and stable `id`, and are accepted only after a `Completion` event
//! has arrived and every call has a unique, non-empty ID and complete, valid
//! JSON object arguments. A partial fragment is never exposed as an accepted
//! call and therefore can never be executed.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt;

/// Maximum size of a single assembled tool call (name + id + arguments).
pub const MAX_ASSEMBLED_TOOL_CALL_BYTES: usize = 64 * 1024;
/// Maximum text accumulated from one streamed response.
pub const MAX_ASSEMBLED_TEXT_BYTES: usize = 64 * 1024;

/// Token accounting reported by a provider. Provider-neutral names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Terminal completion marker for a streamed model response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    /// Provider-neutral finish reason, e.g. `stop`, `tool_calls`, `length`.
    pub finish_reason: Option<String>,
}

/// A provider-reported error event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderError {
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
}

/// Provider-neutral streamed events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamEvent {
    TextDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_fragment: String,
    },
    Usage(Usage),
    Completion(Completion),
    ProviderError(ProviderError),
}

/// Alias making the provider-neutral intent explicit at call sites.
pub type ProviderEvent = StreamEvent;

/// A fully assembled, validated tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedToolCall {
    pub index: usize,
    pub id: String,
    pub name: String,
    /// Parsed arguments. Guaranteed to be a complete JSON object.
    pub arguments: serde_json::Value,
    /// The exact assembled argument text that parsed successfully.
    pub arguments_json: String,
}

/// Result of consuming a complete, successfully completed stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedResponse {
    pub text: String,
    pub tool_calls: Vec<AcceptedToolCall>,
    pub usage: Option<Usage>,
    pub completion: Completion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssemblyError {
    EventAfterCompletion,
    IncompleteStream,
    ProviderError(Vec<String>),
    ConflictingToolCallId {
        index: usize,
    },
    ConflictingToolName {
        index: usize,
    },
    DuplicateToolCallId {
        id: String,
    },
    MissingToolCallId {
        index: usize,
    },
    MissingToolName {
        index: usize,
    },
    EmptyToolArguments {
        index: usize,
        id: String,
    },
    InvalidToolArguments {
        index: usize,
        id: String,
        message: String,
    },
    NonObjectToolArguments {
        index: usize,
        id: String,
    },
    AssembledEventTooLarge {
        what: &'static str,
        bytes: usize,
        limit: usize,
    },
}

impl fmt::Display for AssemblyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EventAfterCompletion => write!(f, "stream event received after completion"),
            Self::IncompleteStream => write!(f, "stream ended without a completion event"),
            Self::ProviderError(messages) => {
                write!(f, "provider error: {}", messages.join("; "))
            }
            Self::ConflictingToolCallId { index } => {
                write!(f, "conflicting tool call id at index {index}")
            }
            Self::ConflictingToolName { index } => {
                write!(f, "conflicting tool name at index {index}")
            }
            Self::DuplicateToolCallId { id } => {
                write!(f, "duplicate tool call id `{id}`")
            }
            Self::MissingToolCallId { index } => {
                write!(f, "tool call at index {index} has no id")
            }
            Self::MissingToolName { index } => {
                write!(f, "tool call at index {index} has no name")
            }
            Self::EmptyToolArguments { index, id } => {
                write!(f, "tool call `{id}` at index {index} has empty arguments")
            }
            Self::InvalidToolArguments { index, id, message } => write!(
                f,
                "tool call `{id}` at index {index} has invalid JSON arguments: {message}"
            ),
            Self::NonObjectToolArguments { index, id } => write!(
                f,
                "tool call `{id}` at index {index} arguments must be a JSON object"
            ),
            Self::AssembledEventTooLarge { what, bytes, limit } => {
                write!(f, "{what} exceeds assembled limit: {bytes} > {limit} bytes")
            }
        }
    }
}

impl std::error::Error for AssemblyError {}

#[derive(Debug, Default)]
struct PartialToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments_fragment: String,
}

/// Incremental assembler for one streamed model response.
#[derive(Debug)]
pub struct ToolCallAssembler {
    text: String,
    calls: BTreeMap<usize, PartialToolCall>,
    usage: Option<Usage>,
    completion: Option<Completion>,
    errors: Vec<String>,
    max_tool_call_bytes: usize,
    max_text_bytes: usize,
}

impl Default for ToolCallAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolCallAssembler {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            calls: BTreeMap::new(),
            usage: None,
            completion: None,
            errors: Vec::new(),
            max_tool_call_bytes: MAX_ASSEMBLED_TOOL_CALL_BYTES,
            max_text_bytes: MAX_ASSEMBLED_TEXT_BYTES,
        }
    }

    /// Override assembled byte limits (useful for tests and tighter budgets).
    pub fn with_limits(max_tool_call_bytes: usize, max_text_bytes: usize) -> Self {
        let mut assembler = Self::new();
        assembler.max_tool_call_bytes = max_tool_call_bytes;
        assembler.max_text_bytes = max_text_bytes;
        assembler
    }

    pub fn is_completed(&self) -> bool {
        self.completion.is_some()
    }

    pub fn has_provider_error(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Consume one neutral event. Once a completion or provider error is seen,
    /// any further event is rejected.
    pub fn apply(&mut self, event: StreamEvent) -> Result<(), AssemblyError> {
        if self.completion.is_some() || !self.errors.is_empty() {
            // Real OpenAI-compatible providers may emit a trailing usage chunk
            // after the finish_reason chunk (stream_options.include_usage), and
            // OpenRouter can repeat the terminal chunk (finish_reason again,
            // plus usage) after the first finish chunk. Neither carries new
            // content: usage is recorded and a repeated completion is ignored;
            // anything else after completion stays a protocol error.
            if self.errors.is_empty() {
                match event {
                    StreamEvent::Usage(usage) => {
                        self.usage = Some(usage);
                        return Ok(());
                    }
                    StreamEvent::Completion(completion) => {
                        if self
                            .completion
                            .as_ref()
                            .is_some_and(|c| c.finish_reason.is_none())
                        {
                            self.completion = Some(completion);
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
            return Err(AssemblyError::EventAfterCompletion);
        }
        match event {
            StreamEvent::TextDelta(delta) => {
                let new_len = self.text.len() + delta.len();
                if new_len > self.max_text_bytes {
                    return Err(AssemblyError::AssembledEventTooLarge {
                        what: "assembled text",
                        bytes: new_len,
                        limit: self.max_text_bytes,
                    });
                }
                self.text.push_str(&delta);
            }
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments_fragment,
            } => {
                let call = self.calls.entry(index).or_default();
                if let Some(new_id) = id.filter(|s| !s.is_empty()) {
                    match &call.id {
                        Some(existing) if existing != &new_id => {
                            return Err(AssemblyError::ConflictingToolCallId { index });
                        }
                        Some(_) => {}
                        None => call.id = Some(new_id),
                    }
                }
                if let Some(new_name) = name.filter(|s| !s.is_empty()) {
                    match &call.name {
                        Some(existing) if existing != &new_name => {
                            return Err(AssemblyError::ConflictingToolName { index });
                        }
                        Some(_) => {}
                        None => call.name = Some(new_name),
                    }
                }
                call.arguments_fragment.push_str(&arguments_fragment);
                let assembled_bytes = call.id.as_deref().map_or(0, str::len)
                    + call.name.as_deref().map_or(0, str::len)
                    + call.arguments_fragment.len();
                if assembled_bytes > self.max_tool_call_bytes {
                    return Err(AssemblyError::AssembledEventTooLarge {
                        what: "assembled tool call",
                        bytes: assembled_bytes,
                        limit: self.max_tool_call_bytes,
                    });
                }
            }
            StreamEvent::Usage(usage) => {
                self.usage = Some(usage);
            }
            StreamEvent::Completion(completion) => {
                self.completion = Some(completion);
            }
            StreamEvent::ProviderError(error) => {
                self.errors.push(error.message);
            }
        }
        Ok(())
    }

    /// Convenience helper for feeding a whole event slice.
    pub fn apply_all<I>(&mut self, events: I) -> Result<(), AssemblyError>
    where
        I: IntoIterator<Item = StreamEvent>,
    {
        for event in events {
            self.apply(event)?;
        }
        Ok(())
    }

    /// Finalize the stream. Calls are accepted only when the stream completed
    /// cleanly and every tool call passes validation.
    pub fn finish(self) -> Result<CompletedResponse, AssemblyError> {
        if !self.errors.is_empty() {
            return Err(AssemblyError::ProviderError(self.errors));
        }
        let completion = self.completion.ok_or(AssemblyError::IncompleteStream)?;

        let mut seen_ids = HashSet::new();
        let mut accepted = Vec::with_capacity(self.calls.len());
        for (index, partial) in self.calls {
            let id = partial
                .id
                .filter(|id| !id.is_empty())
                .ok_or(AssemblyError::MissingToolCallId { index })?;
            let name = partial
                .name
                .filter(|name| !name.is_empty())
                .ok_or(AssemblyError::MissingToolName { index })?;
            if !seen_ids.insert(id.clone()) {
                return Err(AssemblyError::DuplicateToolCallId { id });
            }
            if partial.arguments_fragment.trim().is_empty() {
                return Err(AssemblyError::EmptyToolArguments { index, id });
            }
            let arguments: serde_json::Value = serde_json::from_str(&partial.arguments_fragment)
                .map_err(|error| AssemblyError::InvalidToolArguments {
                    index,
                    id: id.clone(),
                    message: error.to_string(),
                })?;
            if !arguments.is_object() {
                return Err(AssemblyError::NonObjectToolArguments { index, id });
            }
            accepted.push(AcceptedToolCall {
                index,
                id,
                name,
                arguments,
                arguments_json: partial.arguments_fragment,
            });
        }

        Ok(CompletedResponse {
            text: self.text,
            tool_calls: accepted,
            usage: self.usage,
            completion,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delta(index: usize, id: Option<&str>, name: Option<&str>, fragment: &str) -> StreamEvent {
        StreamEvent::ToolCallDelta {
            index,
            id: id.map(str::to_string),
            name: name.map(str::to_string),
            arguments_fragment: fragment.to_string(),
        }
    }

    #[test]
    fn assembles_fragmented_calls_by_index_and_accepts_after_completion() {
        let mut asm = ToolCallAssembler::new();
        asm.apply(StreamEvent::TextDelta("Checking ".into()))
            .unwrap();
        asm.apply(StreamEvent::TextDelta("host".into())).unwrap();
        asm.apply(delta(0, Some("call_a"), Some("status"), "{\"host\":"))
            .unwrap();
        asm.apply(delta(
            1,
            Some("call_b"),
            Some("list_dir"),
            "{\"path\":\"/\"}",
        ))
        .unwrap();
        asm.apply(delta(0, None, None, "\"lab\"}")).unwrap();
        asm.apply(StreamEvent::Usage(Usage {
            input_tokens: 10,
            output_tokens: 5,
        }))
        .unwrap();
        assert!(!asm.is_completed());
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: Some("tool_calls".into()),
        }))
        .unwrap();
        let done = asm.finish().unwrap();
        assert_eq!(done.text, "Checking host");
        assert_eq!(done.tool_calls.len(), 2);
        assert_eq!(done.tool_calls[0].index, 0);
        assert_eq!(done.tool_calls[0].id, "call_a");
        assert_eq!(done.tool_calls[0].arguments, json!({"host": "lab"}));
        assert_eq!(done.tool_calls[1].id, "call_b");
        assert_eq!(done.usage.unwrap().output_tokens, 5);
    }

    #[test]
    fn partial_json_is_never_accepted() {
        let mut asm = ToolCallAssembler::new();
        asm.apply(delta(0, Some("call_a"), Some("status"), "{\"host\": \"la"))
            .unwrap();
        // Stream dropped without completion: incomplete, no accepted calls.
        let error = asm.finish().unwrap_err();
        assert_eq!(error, AssemblyError::IncompleteStream);

        // Even with completion, invalid JSON must be rejected.
        let mut asm = ToolCallAssembler::new();
        asm.apply(delta(0, Some("call_a"), Some("status"), "{\"host\": \"la"))
            .unwrap();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: None,
        }))
        .unwrap();
        let error = asm.finish().unwrap_err();
        assert!(matches!(error, AssemblyError::InvalidToolArguments { .. }));
    }

    #[test]
    fn requires_unique_ids_and_object_arguments() {
        let mut asm = ToolCallAssembler::new();
        asm.apply(delta(0, Some("same"), Some("a"), "{}")).unwrap();
        asm.apply(delta(1, Some("same"), Some("b"), "{}")).unwrap();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: None,
        }))
        .unwrap();
        assert_eq!(
            asm.finish().unwrap_err(),
            AssemblyError::DuplicateToolCallId { id: "same".into() }
        );

        let mut asm = ToolCallAssembler::new();
        asm.apply(delta(0, None, Some("a"), "{}")).unwrap();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: None,
        }))
        .unwrap();
        assert_eq!(
            asm.finish().unwrap_err(),
            AssemblyError::MissingToolCallId { index: 0 }
        );

        let mut asm = ToolCallAssembler::new();
        asm.apply(delta(0, Some("id"), Some("a"), "[1,2]")).unwrap();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: None,
        }))
        .unwrap();
        assert!(matches!(
            asm.finish().unwrap_err(),
            AssemblyError::NonObjectToolArguments { .. }
        ));
    }

    #[test]
    fn conflicting_id_and_provider_error_are_rejected() {
        let mut asm = ToolCallAssembler::new();
        asm.apply(delta(0, Some("call_a"), Some("x"), "{")).unwrap();
        assert!(matches!(
            asm.apply(delta(0, Some("call_b"), None, "")).unwrap_err(),
            AssemblyError::ConflictingToolCallId { index: 0 }
        ));

        let mut asm = ToolCallAssembler::new();
        asm.apply(StreamEvent::ProviderError(ProviderError {
            message: "boom".into(),
            retryable: true,
        }))
        .unwrap();
        assert_eq!(
            asm.finish().unwrap_err(),
            AssemblyError::ProviderError(vec!["boom".into()])
        );
    }

    #[test]
    fn oversized_tool_call_is_rejected() {
        let mut asm = ToolCallAssembler::with_limits(8, 64);
        let err = asm
            .apply(delta(0, Some("id"), Some("tool"), "{\"a\":\"123\"}"))
            .unwrap_err();
        assert!(matches!(err, AssemblyError::AssembledEventTooLarge { .. }));
    }

    #[test]
    fn trailing_usage_after_completion_is_accepted_but_content_is_not() {
        // OpenAI stream_options.include_usage sends a final usage chunk after
        // the finish_reason chunk; it must not fail an otherwise valid turn.
        let mut asm = ToolCallAssembler::new();
        asm.apply(StreamEvent::TextDelta("done".into())).unwrap();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: Some("stop".into()),
        }))
        .unwrap();
        asm.apply(StreamEvent::Usage(Usage {
            input_tokens: 8,
            output_tokens: 2,
        }))
        .unwrap();
        let done = asm.finish().unwrap();
        assert_eq!(done.text, "done");
        assert_eq!(done.usage.unwrap().output_tokens, 2);

        let mut asm = ToolCallAssembler::new();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: None,
        }))
        .unwrap();
        assert_eq!(
            asm.apply(StreamEvent::TextDelta("late".into()))
                .unwrap_err(),
            AssemblyError::EventAfterCompletion
        );
    }

    #[test]
    fn repeated_completion_after_completion_is_accepted() {
        // OpenRouter repeats the terminal finish chunk (finish_reason stop
        // again, plus usage) after the first completion chunk.
        let mut asm = ToolCallAssembler::new();
        asm.apply(StreamEvent::TextDelta("PICOCHILI".into()))
            .unwrap();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: Some("stop".into()),
        }))
        .unwrap();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: Some("stop".into()),
        }))
        .unwrap();
        asm.apply(StreamEvent::Usage(Usage {
            input_tokens: 12,
            output_tokens: 1,
        }))
        .unwrap();
        let done = asm.finish().unwrap();
        assert_eq!(done.text, "PICOCHILI");
        assert_eq!(done.usage.unwrap().input_tokens, 12);

        // A completion with no content still cannot be followed by content.
        assert_eq!(
            asm_apply_late_text().unwrap_err(),
            AssemblyError::EventAfterCompletion
        );
    }

    fn asm_apply_late_text() -> Result<(), AssemblyError> {
        let mut asm = ToolCallAssembler::new();
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: Some("stop".into()),
        }))?;
        asm.apply(StreamEvent::Completion(Completion {
            finish_reason: Some("stop".into()),
        }))?;
        asm.apply(StreamEvent::TextDelta("late".into()))
    }
}
