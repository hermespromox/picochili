//! Backend abstraction consumed by the TUI event loop.

/// Events streamed from a chat backend while a prompt is being processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// Incremental assistant text.
    Delta(String),
    /// A tool invocation, rendered as a one-line timeline entry.
    ToolCall { name: String, summary: String },
    /// A tool approval request awaiting user action.
    ApprovalRequest { id: String, summary: String },
    /// Final assistant text for the current turn.
    Done { text: String },
    /// A backend or tool error.
    Error(String),
}

/// Session row for the TUI dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardSession {
    pub id: String,
    pub summary: String,
}

/// Task row for the TUI dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardTask {
    pub id: String,
    pub title: String,
    pub status: String,
}

/// Agent row for the TUI dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardAgent {
    pub id: String,
    pub role: String,
    pub state: String,
    pub detail: String,
}

/// Approval row for the TUI dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardApproval {
    pub id: String,
    pub summary: String,
}

/// Usage counters for the TUI dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashboardUsage {
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub detail: String,
}

/// Capability row for the TUI dashboard (disabled features shown explicitly).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardCapability {
    pub name: String,
    pub enabled: bool,
    pub detail: String,
}

/// Bounded operational snapshot supplied by the host backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashboardSnapshot {
    pub sessions: Vec<DashboardSession>,
    pub tasks: Vec<DashboardTask>,
    pub agents: Vec<DashboardAgent>,
    pub approvals: Vec<DashboardApproval>,
    pub usage: DashboardUsage,
    pub capabilities: Vec<DashboardCapability>,
}

/// Chat backend interface. `submit` runs synchronously and may stream
/// zero or more [`BackendEvent`]s through `on_event`.
pub trait ChatBackend: Send {
    /// Process `prompt`, reporting progress via `on_event`.
    fn submit(&mut self, prompt: &str, on_event: &mut dyn FnMut(BackendEvent));

    /// Execute a slash command (for example `/approve <id>` or `/deny <id>`)
    /// without starting a model turn. Returns a human-readable result.
    fn submit_command(&mut self, command: &str) -> Result<String, String> {
        let _ = command;
        Err("command not supported by this backend".into())
    }

    /// Bounded operational snapshot for dashboard views.
    fn dashboard(&mut self) -> DashboardSnapshot {
        DashboardSnapshot::default()
    }

    /// Sanitized diagnostics for an explicitly requested scope (currently
    /// only `"local"`); never uploaded automatically.
    fn diagnostics(&mut self, _scope: &str) -> Result<String, String> {
        Err("diagnostics not supported by this backend".into())
    }
}
