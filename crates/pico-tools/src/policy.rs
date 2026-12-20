//! Permission policy: effective grants are the intersection of operator, origin
//! and active-task policies over `(tool, capability)` rules.
//!
//! There is deliberately **no** parser that builds a [`Policy`] from free text.
//! Model output, logs, remote files, tool results and skill text can never grant
//! permissions because none of their types convert into a [`Policy`], a
//! [`Grant`] or a [`Capability`]. Policies are constructed only from typed
//! configuration data by the runtime.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::schema::ToolName;

/// A capability exercised by a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Read,
    List,
    Search,
    Status,
    Write,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Read => "read",
            Capability::List => "list",
            Capability::Search => "search",
            Capability::Status => "status",
            Capability::Write => "write",
        }
    }
}

/// One rule in a policy: a specific `(tool, capability)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Grant {
    pub tool: ToolName,
    pub capability: Capability,
}

impl Grant {
    pub fn new(tool: ToolName, capability: Capability) -> Self {
        Self { tool, capability }
    }

    /// The canonical grant for a tool using its own declared capability.
    pub fn for_tool(tool: ToolName) -> Self {
        Self {
            tool,
            capability: tool.capability(),
        }
    }
}

/// A set of typed grants. Order-independent; intersection is set intersection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    grants: BTreeSet<Grant>,
}

impl Policy {
    pub fn none() -> Self {
        Self {
            grants: BTreeSet::new(),
        }
    }

    pub fn from_grants(grants: impl IntoIterator<Item = Grant>) -> Self {
        Self {
            grants: grants.into_iter().collect(),
        }
    }

    /// Convenience constructor for a policy allowing the natural capability of
    /// each listed tool.
    pub fn allow_tools(tools: impl IntoIterator<Item = ToolName>) -> Self {
        Self::from_grants(tools.into_iter().map(Grant::for_tool))
    }

    pub fn insert(&mut self, grant: Grant) {
        self.grants.insert(grant);
    }

    pub fn with(mut self, tool: ToolName, capability: Capability) -> Self {
        self.insert(Grant::new(tool, capability));
        self
    }

    pub fn grants(&self) -> impl Iterator<Item = &Grant> {
        self.grants.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    pub fn len(&self) -> usize {
        self.grants.len()
    }

    pub fn contains(&self, grant: &Grant) -> bool {
        self.grants.contains(grant)
    }

    /// Set intersection of two policies.
    pub fn intersect(&self, other: &Policy) -> Policy {
        let (small, large) = if self.grants.len() <= other.grants.len() {
            (&self.grants, &other.grants)
        } else {
            (&other.grants, &self.grants)
        };
        Policy {
            grants: small
                .iter()
                .filter(|grant| large.contains(*grant))
                .copied()
                .collect(),
        }
    }

    /// Whether the tool may be invoked with its declared capability.
    pub fn allows_tool(&self, tool: ToolName) -> bool {
        self.grants.contains(&Grant::for_tool(tool))
    }

    pub fn allows(&self, tool: ToolName, capability: Capability) -> bool {
        self.grants.contains(&Grant::new(tool, capability))
    }

    /// Authorize a tool call. A grant for a different capability on the same
    /// tool does not authorize the tool's declared capability.
    pub fn authorize(&self, tool: ToolName, capability: Capability) -> Result<(), PolicyDenial> {
        if capability != tool.capability() {
            return Err(PolicyDenial::CapabilityMismatch { tool, capability });
        }
        if self.allows(tool, capability) {
            Ok(())
        } else {
            Err(PolicyDenial::NotGranted { tool, capability })
        }
    }

    /// Filter a requested tool list down to tools allowed by this policy.
    pub fn filter_tools(&self, requested: &[ToolName]) -> Vec<ToolName> {
        requested
            .iter()
            .copied()
            .filter(|tool| self.allows_tool(*tool))
            .collect()
    }
}

/// Which surface a turn came from. Policy is configured per origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    LocalCli,
    TelegramOwner,
    Scheduler,
    DiagnosticTool,
}

/// Typed origin policy: an origin identity plus its configured grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginPolicy {
    pub origin: Origin,
    pub policy: Policy,
}

impl OriginPolicy {
    pub fn new(origin: Origin, policy: Policy) -> Self {
        Self { origin, policy }
    }
}

/// The active task's additional grant ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPolicy {
    pub policy: Policy,
}

impl TaskPolicy {
    pub fn new(policy: Policy) -> Self {
        Self { policy }
    }

    pub fn unrestricted(policy: Policy) -> Self {
        Self { policy }
    }
}

/// Effective permissions = operator ∩ origin ∩ active task.
///
/// All three are required: a grant absent from any layer is denied. Because the
/// intersection is a set operation over typed [`Grant`] values, adding text to a
/// prompt, log, remote file or skill can never widen the result.
pub fn effective_policy(operator: &Policy, origin: &Policy, task: &Policy) -> Policy {
    operator.intersect(origin).intersect(task)
}

/// Convenience wrapper taking the typed origin and task policy objects.
pub fn effective_policy_for(operator: &Policy, origin: &OriginPolicy, task: &TaskPolicy) -> Policy {
    effective_policy(operator, &origin.policy, &task.policy)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyDenial {
    NotGranted {
        tool: ToolName,
        capability: Capability,
    },
    CapabilityMismatch {
        tool: ToolName,
        capability: Capability,
    },
}

impl fmt::Display for PolicyDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PolicyDenial::NotGranted { tool, capability } => write!(
                f,
                "tool `{tool}` with capability `{}` is not permitted by the effective policy",
                capability.as_str()
            ),
            PolicyDenial::CapabilityMismatch { tool, capability } => write!(
                f,
                "capability `{}` does not belong to tool `{tool}`",
                capability.as_str()
            ),
        }
    }
}

impl std::error::Error for PolicyDenial {}
