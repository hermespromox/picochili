//! Modèle de données du moteur AIDV — miroir du §5 « Modèle de données minimal »
//! de la RFC, avec les champs nécessaires aux invariants de recette §7.

use serde::{Deserialize, Serialize};

pub type MissionId = String;
pub type TicketId = String;
pub type CriteriaId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MissionMode {
    /// Travail direct, aucune création automatique de ticket.
    Code,
    /// Cycle complet Ask → Itemize → Do → Verify.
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

/// État global d'une mission. Les variantes Paused / Blocked / Cancelled sont
/// des états explicites conformément au §4 de la RFC ; Paused et Cancelled
/// conservent la phase au moment de la transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MissionState {
    Ask,
    Itemize,
    Do,
    Verify,
    Verified,
    /// Pause : la phase à reprendre est conservée.
    Paused(MissionPhase),
    /// Bloqué : raison obligatoire (contrôle indisponible, permission, budget…).
    Blocked { phase: MissionPhase, reason: String },
    /// Annulation : conserve la phase d'origine, ne redémarre jamais.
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
    /// Bloqué : diagnostic / raison obligatoire.
    Blocked { reason: String },
    Cancelled,
}

/// Critère d'acceptation du contrat, identifiant stable et versionné (AC-01…).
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

/// Contrat versionné produit par Ask. `revision` croît strictement ; une
/// révision nouvelle ne réécrit jamais l'historique des preuves.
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

/// Ticket d'une mission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: TicketId,
    pub mission_id: MissionId,
    pub title: String,
    /// Référence distante confirmée (GitHub issue, etc.) ; None = ticket local.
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

/// Preuve rattachée à un critère ou à la mission entière.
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
    /// Horodatage ISO 8601 (fourni par l'appelant, jamais lu d'une horloge ici).
    pub timestamp: String,
}

/// Question posée par l'agent pendant la phase Ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub id: String,
    pub text: String,
}

/// Réponse de l'utilisateur à une question Ask.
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

/// Événements du journal. Chaque effet externe est précédé d'un événement
/// d'intention portant un `operation_id` stable (idempotence / réconciliation).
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
    /// Question posée par l'agent pendant la phase Ask.
    AskQuestionAsked {
        question: AskQuestion,
    },
    /// Réponse de l'utilisateur à une question Ask.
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
    /// Identifiant stable d'opération pour les effets idempotents.
    pub operation_id: Option<String>,
}

/// Vue reconstruite d'une mission à partir du journal (replay).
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
    /// Questions posées pendant la phase Ask, dans l'ordre du journal.
    pub questions: Vec<AskQuestion>,
    /// Réponses de l'utilisateur aux questions Ask, dans l'ordre du journal.
    pub answers: Vec<AskAnswer>,
    /// operation_id déjà appliqués (déduplication idempotente).
    pub applied_ops: Vec<String>,
    /// Dernier `sequence` appliqué.
    pub last_sequence: u64,
}