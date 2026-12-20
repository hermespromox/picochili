//! Context planning, model loop, tool/result pairing.
#![forbid(unsafe_code)]

pub mod context;
pub mod memory;
pub mod repeat;
pub mod stream;
pub mod tool_calls;

pub use context::{
    ActiveSkill, ApprovedMemory, AssembledContext, ContextError, ContextLimits, ContextPlanner,
    ContextRequest, Message, Role, StableIdentity, ToolSchema, Turn, MAX_CATALOG_BYTES,
    MAX_MEMORY_BYTES, MAX_REQUEST_BYTES, MAX_SKILL_BODY_BYTES,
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

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-agent";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-agent");
    }
}
