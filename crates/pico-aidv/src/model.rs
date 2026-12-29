//! Data model of the AIDV engine — mirrors §5 "Minimal data model"
//! of the RFC, with the fields needed for the §7 acceptance invariants.

use serde::{Deserialize, Serialize};

pub type MissionId = String;
pub type TicketId = String;
pub type CriteriaId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MissionMode {
    /// Direct work, no automatic ticket creation.
    Code,
    /// Full Ask → Itemize → Do → Verify cycle.
    Aidv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MissionPhase {
    Ask,
    Itemize,
    Do,
    Verify,
    Verified,
}

/// Overall mission state. The Paused / Blocked / Cancelled variants are
/// explicit states per §4 of the RFC; Paused and Cancelled keep the phase
/// at the time of the transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MissionState {
    Ask,
    Itemize,
    Do,
    Verify,
    Verified,
    /// Paused: the phase to resume is preserved.
    Paused(MissionPhase),
    /// Blocked: mandatory reason (check unavailable, permission, budget…).
    Blocked {
        phase: MissionPhase,
        reason: String,
    },
    /// Cancelled: keeps the original phase, never restarts.
    Cancelled(MissionPhase),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TicketState {
    Planned,
    Open,
    Ready,
    Running,
    Checking,
    Accepted,
    Integrated,
    /// Blocked: diagnostic / mandatory reason.
    Blocked {
        reason: String,
    },
    Cancelled,
}

/// Contract acceptance criterion, stable and versioned identifier (AC-01…).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Criterion {
    pub id: CriteriaId,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredCheck {
    pub id: String,
    pub description: String,
    pub command: Option<String>,
}

/// Versioned contract produced by Ask. `revision` strictly increases; a new
/// revision never rewrites the evidence history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contract {
    pub mission_id: MissionId,
    pub revision: u32,
    pub goal: String,
    pub decisions: Vec<Decision>,
    pub exclusions: Vec<String>,
    pub assumptions: Vec<String>,
    pub criteria: Vec<Criterion>,
    pub required_checks: Vec<RequiredCheck>,
}

/// Ticket of a mission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: TicketId,
    pub mission_id: MissionId,
    pub title: String,
    /// Confirmed remote reference (GitHub issue, etc.); None = local ticket.
    pub external_ref: Option<String>,
    pub depends_on: Vec<TicketId>,
    pub criteria_ids: Vec<CriteriaId>,
    pub state: TicketState,
    pub attempt: u32,
    pub worktree: Option<String>,
    pub candidate_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckResult {
    Passed,
    Failed { expected: String, observed: String },
    NotRun { reason: String },
}

/// Evidence attached to a criterion or to the whole mission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub id: String,
    pub mission_id: MissionId,
    pub ticket_id: Option<TicketId>,
    pub contract_revision: u32,
    pub sha: String,
    pub check_id: String,
    pub criteria_ids: Vec<CriteriaId>,
    pub result: CheckResult,
    pub artifact_ref: String,
    /// ISO 8601 timestamp (provided by the caller, never read from a clock here).
    pub timestamp: String,
}

/// Question asked by the agent during the Ask phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub id: String,
    pub text: String,
}

/// User answer to an Ask question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskAnswer {
    pub question_id: String,
    pub answer: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Actor {
    User(String),
    Agent(String),
    Verifier,
    Engine,
}

/// Journal events. Each external effect is preceded by an intent event
/// carrying a stable `operation_id` (idempotence / reconciliation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    MissionCreated {
        repo: String,
        owner: String,
        mode: MissionMode,
        base_sha: String,
    },
    MissionTransitioned {
        to: MissionState,
    },
    /// Question asked by the agent during the Ask phase.
    AskQuestionAsked {
        question: AskQuestion,
    },
    /// User answer to an Ask question.
    AskAnswerRecorded {
        answer: AskAnswer,
    },
    ContractRecorded {
        contract: Contract,
    },
    TicketUpserted {
        ticket: Ticket,
    },
    EvidenceRecorded {
        evidence: Evidence,
    },
    ExternalEffectIntended {
        description: String,
    },
    ExternalEffectConfirmed {
        reference: String,
    },
    ExternalEffectFailed {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub id: u64,
    pub mission_id: MissionId,
    pub sequence: u64,
    pub actor: Actor,
    pub kind: EventKind,
    /// Stable operation identifier for idempotent effects.
    pub operation_id: Option<String>,
}

/// Mission view rebuilt from the journal (replay).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionRecord {
    pub id: MissionId,
    pub repo: String,
    pub owner: String,
    pub mode: MissionMode,
    pub state: MissionState,
    pub base_sha: String,
    pub candidate_sha: Option<String>,
    pub contract: Option<Contract>,
    pub tickets: Vec<Ticket>,
    pub evidences: Vec<Evidence>,
    /// Questions asked during the Ask phase, in journal order.
    pub questions: Vec<AskQuestion>,
    /// User answers to Ask questions, in journal order.
    pub answers: Vec<AskAnswer>,
    /// operation_ids already applied (idempotent deduplication).
    pub applied_ops: Vec<String>,
    /// Last `sequence` applied.
    pub last_sequence: u64,
}
