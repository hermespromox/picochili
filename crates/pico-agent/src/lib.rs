//! Context planning, model loop, tool/result pairing.
#![forbid(unsafe_code)]

pub mod context;
pub mod memory;
pub mod orchestrator;
pub mod repeat;
pub mod resources;
pub mod stream;
pub mod subagent;
pub mod tool_calls;
pub mod turn;

pub use context::{
    plan_window, summarize_turns, ActiveSkill, ApprovedMemory, AssembledContext, ContextError,
    ContextLimits, ContextPlanner, ContextRequest, Message, Role, StableIdentity, ToolCall,
    ToolSchema, Turn, WindowPlan, MAX_CATALOG_BYTES, MAX_MEMORY_BYTES, MAX_REQUEST_BYTES,
    MAX_SKILL_BODY_BYTES,
};
pub use memory::{
    MemoryAction, MemoryDocument, MemoryError, MemoryFile, MemoryStore, PendingMemoryProposal,
};
pub use repeat::{
    call_digest, canonical_json, outcome_digest, RepeatDecision, RepeatDetector,
    STOP_AFTER_CONSECUTIVE_REPETITIONS,
};
pub use stream::{
    AcceptedToolCall, AssemblyError, CompletedResponse, Completion, ProviderError, ProviderEvent,
    StreamEvent, ToolCallAssembler, Usage,
};
pub use tool_calls::{
    LimitExplanation, LimitKind, PairedToolResult, RoundAcceptance, ToolLimits, ToolOutcome,
    ToolTurn, TurnError, TurnReport, MAX_TOOL_ROUNDS, MAX_TOTAL_TOOL_CALLS,
};
pub use turn::{
    bound_tool_output, openai_tool_schemas, run_turn, terminal, CancelToken, ModelClient,
    ModelError, ModelEventSink, ModelFuture, ToolExecutor, ToolSpec, TurnConfig, TurnInput,
    TurnOutcome, TurnOutcomeSummary, DEFAULT_TURN_DEADLINE, MAX_MODEL_RETRIES,
    MAX_TOOL_ARGUMENT_BYTES, MAX_TOOL_OUTPUT_EXPOSED_BYTES, MAX_USER_INPUT_BYTES, RETRY_BASE_DELAY,
};

/// Crate marker used by `picochili doctor` until real functionality lands.
pub const CRATE: &str = "pico-agent";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-agent");
    }
}
