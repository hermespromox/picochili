//! Backend abstraction consumed by the TUI event loop.

/// Events streamed from a chat backend while a prompt is being processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// Incremental assistant text.
    Delta(String),
    /// A tool invocation, rendered as a one-line timeline entry.
    ToolCall { name: String, summary: String },
    /// Final assistant text for the current turn.
    Done { text: String },
    /// A backend or tool error.
    Error(String),
}

/// Chat backend interface. `submit` runs synchronously and may stream
/// zero or more [`BackendEvent`]s through `on_event`.
pub trait ChatBackend: Send {
    /// Process `prompt`, reporting progress via `on_event`.
    fn submit(&mut self, prompt: &str, on_event: &mut dyn FnMut(BackendEvent));
}
