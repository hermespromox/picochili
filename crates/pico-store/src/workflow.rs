//! Compact file-backed workflow DAG records with durable node state.
//!
//! Each workflow lives in one `<id>.json` file under the store root (max
//! [`MAX_WORKFLOW_FILE_BYTES`], mode 0600, atomic write). Definitions are
//! validated before any file is touched: bounded node/edge/depth counts,
//! unique node ids, known prerequisites and no cycles. No arbitrary code is
//! evaluated: nodes only carry title/prompt, optional role/agent label and
//! dependency/approval metadata.
//!
//! State machine rules:
//! * a node becomes eligible only when every prerequisite is `Done`, it is
//!   not blocked and any required approval is `Approved`;
//! * a failed or blocked prerequisite blocks downstream nodes;
//! * approvals are durable on the node: retrying/resuming never clears a
//!   required approval, and a denied approval keeps the node blocked;
//! * at most [`MAX_WORKFLOW_PARALLEL`] nodes are eligible in one batch;
//! * restart recovery marks `Running` nodes `Interrupted`, which are then
//!   eligible to resume together with `Pending` nodes.

use crate::error::StoreError;
use crate::fsutil::{atomic_write, ensure_dir_700, read_file_capped};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum nodes in one workflow.
pub const MAX_WORKFLOW_NODES: usize = 32;
/// Maximum prerequisite edges in one workflow.
pub const MAX_WORKFLOW_EDGES: usize = 64;
/// Maximum dependency depth (longest chain).
pub const MAX_WORKFLOW_DEPTH: usize = 8;
/// Maximum eligible parallel nodes in one batch.
pub const MAX_WORKFLOW_PARALLEL: usize = 2;
/// Maximum number of stored workflows.
pub const MAX_WORKFLOWS: usize = 200;
/// Maximum workflow id length.
pub const MAX_WORKFLOW_ID_BYTES: usize = 64;
/// Maximum workflow title length.
pub const MAX_WORKFLOW_TITLE_BYTES: usize = 256;
/// Maximum node id length.
pub const MAX_NODE_ID_BYTES: usize = 64;
/// Maximum node title/prompt length.
pub const MAX_NODE_TITLE_BYTES: usize = 256;
/// Maximum role/agent label length.
pub const MAX_ROLE_BYTES: usize = 64;
/// Maximum artifact references per node.
pub const MAX_ARTIFACTS: usize = 8;
/// Maximum artifact reference length.
pub const MAX_ARTIFACT_BYTES: usize = 256;
/// Maximum checkpoint bytes per node (16 KiB).
pub const MAX_WORKFLOW_CHECKPOINT_BYTES: usize = 16 * 1024;
/// Maximum workflow file size accepted on load (128 KiB).
pub const MAX_WORKFLOW_FILE_BYTES: usize = 128 * 1024;
/// Maximum page size for board listings.
pub const MAX_WORKFLOW_PAGE_SIZE: usize = 20;
/// Maximum accepted page index.
pub const MAX_WORKFLOW_PAGE: usize = 1000;

/// Lifecycle state of one workflow node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeStatus {
    Pending,
    Running,
    Interrupted,
    WaitingApproval,
    Blocked,
    Done,
    Failed,
}

impl NodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeStatus::Pending => "pending",
            NodeStatus::Running => "running",
            NodeStatus::Interrupted => "interrupted",
            NodeStatus::WaitingApproval => "waiting-approval",
            NodeStatus::Blocked => "blocked",
            NodeStatus::Done => "done",
            NodeStatus::Failed => "failed",
        }
    }
}

/// Approval gate state for a node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalState {
    #[default]
    NotRequired,
    Pending,
    Approved,
    Denied,
}

impl ApprovalState {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalState::NotRequired => "not-required",
            ApprovalState::Pending => "pending",
            ApprovalState::Approved => "approved",
            ApprovalState::Denied => "denied",
        }
    }
}

/// One workflow node (step).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowNode {
    pub id: String,
    pub title: String,
    /// Optional distinct prompt; defaults to `title`.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Optional role/agent assignment label.
    #[serde(default)]
    pub role: Option<String>,
    /// Prerequisite node ids.
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub approval_required: bool,
    #[serde(default)]
    pub approval: ApprovalState,
    #[serde(default = "default_node_status")]
    pub status: NodeStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub checkpoint: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
}

impl WorkflowNode {
    /// Build a pending node without prerequisites or approval gate.
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            prompt: None,
            role: None,
            depends_on: Vec::new(),
            approval_required: false,
            approval: ApprovalState::NotRequired,
            status: NodeStatus::Pending,
            attempts: 0,
            checkpoint: None,
            artifacts: Vec::new(),
            blocked_reason: None,
        }
    }

    pub fn with_dep(mut self, dep: impl Into<String>) -> Self {
        self.depends_on.push(dep.into());
        self
    }

    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    pub fn with_approval(mut self) -> Self {
        self.approval_required = true;
        self.approval = ApprovalState::Pending;
        self
    }
}

/// Derived overall workflow status for board display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkflowStatus {
    Pending,
    Running,
    WaitingApproval,
    Blocked,
    Interrupted,
    Done,
    Failed,
}

impl WorkflowStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkflowStatus::Pending => "pending",
            WorkflowStatus::Running => "running",
            WorkflowStatus::WaitingApproval => "waiting-approval",
            WorkflowStatus::Blocked => "blocked",
            WorkflowStatus::Interrupted => "interrupted",
            WorkflowStatus::Done => "done",
            WorkflowStatus::Failed => "failed",
        }
    }
}

fn default_node_status() -> NodeStatus {
    NodeStatus::Pending
}

/// A compact workflow DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workflow {
    pub id: String,
    pub title: String,
    pub nodes: Vec<WorkflowNode>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
}

/// One page of workflow listings for the bounded board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowPage {
    pub workflows: Vec<Workflow>,
    pub page: usize,
    pub page_size: usize,
    pub total: usize,
}

fn validate_id_generic(id: &str, what: &str, max: usize) -> Result<(), StoreError> {
    if id.is_empty() || id.len() > max || id == "." || id == ".." {
        return Err(StoreError::invalid(format!("invalid {what} id: {id:?}")));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(StoreError::invalid(format!("invalid {what} id: {id:?}")));
    }
    Ok(())
}

impl Workflow {
    /// Build a workflow with one pending node per id (no dependencies).
    pub fn chain(
        id: impl Into<String>,
        title: impl Into<String>,
        steps: &[(&str, &str)],
        now: u64,
    ) -> Self {
        let mut nodes = Vec::new();
        let mut previous: Option<String> = None;
        for (node_id, node_title) in steps {
            let mut node = WorkflowNode::new(*node_id, *node_title);
            if let Some(dep) = &previous {
                node = node.with_dep(dep.clone());
            }
            previous = Some((*node_id).to_string());
            nodes.push(node);
        }
        Self {
            id: id.into(),
            title: title.into(),
            nodes,
            created_at: now,
            updated_at: now,
        }
    }

    /// Derived overall status.
    pub fn status(&self) -> WorkflowStatus {
        if self.nodes.iter().any(|n| n.status == NodeStatus::Running) {
            return WorkflowStatus::Running;
        }
        if self.nodes.iter().any(|n| n.status == NodeStatus::Failed) {
            return WorkflowStatus::Failed;
        }
        if self.nodes.iter().any(|n| n.status == NodeStatus::Blocked) {
            return WorkflowStatus::Blocked;
        }
        if self.nodes.iter().any(|n| {
            n.status == NodeStatus::WaitingApproval
                || (n.approval_required
                    && n.approval == ApprovalState::Pending
                    && n.status != NodeStatus::Done
                    && self.prereqs_done(n))
        }) {
            return WorkflowStatus::WaitingApproval;
        }
        if self
            .nodes
            .iter()
            .any(|n| n.status == NodeStatus::Interrupted)
        {
            return WorkflowStatus::Interrupted;
        }
        if !self.nodes.is_empty() && self.nodes.iter().all(|n| n.status == NodeStatus::Done) {
            return WorkflowStatus::Done;
        }
        WorkflowStatus::Pending
    }

    fn prereqs_done(&self, node: &WorkflowNode) -> bool {
        node.depends_on.iter().all(|dep| {
            self.nodes
                .iter()
                .find(|n| &n.id == dep)
                .is_some_and(|d| d.status == NodeStatus::Done)
        })
    }

    fn find(&self, id: &str) -> Option<&WorkflowNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Normalize omitted approval fields in user-supplied definitions:
    /// `approval_required = true` without an explicit state starts `Pending`.
    pub fn normalize_approvals(&mut self) {
        for node in &mut self.nodes {
            if node.approval_required && node.approval == ApprovalState::NotRequired {
                node.approval = ApprovalState::Pending;
            }
        }
    }

    /// Validate the whole DAG before any effect: bounds, references and
    /// acyclicity (including depth limit).
    pub fn validate(&self) -> Result<(), StoreError> {
        validate_id_generic(&self.id, "workflow", MAX_WORKFLOW_ID_BYTES)?;
        if self.title.trim().is_empty() {
            return Err(StoreError::invalid("workflow title is empty"));
        }
        if self.title.len() > MAX_WORKFLOW_TITLE_BYTES {
            return Err(StoreError::invalid(format!(
                "workflow title exceeds {MAX_WORKFLOW_TITLE_BYTES} bytes"
            )));
        }
        if self.nodes.is_empty() {
            return Err(StoreError::invalid(
                "workflow must contain at least one node",
            ));
        }
        if self.nodes.len() > MAX_WORKFLOW_NODES {
            return Err(StoreError::invalid(format!(
                "workflow has too many nodes: {} (max {MAX_WORKFLOW_NODES})",
                self.nodes.len()
            )));
        }
        if self.updated_at < self.created_at {
            return Err(StoreError::invalid("workflow timestamps are decreasing"));
        }
        let mut edge_count = 0usize;
        for (idx, node) in self.nodes.iter().enumerate() {
            validate_id_generic(&node.id, "node", MAX_NODE_ID_BYTES)?;
            if node.title.trim().is_empty() {
                return Err(StoreError::invalid(format!(
                    "node {} title is empty",
                    node.id
                )));
            }
            if node.title.len() > MAX_NODE_TITLE_BYTES {
                return Err(StoreError::invalid(format!(
                    "node {} title exceeds {MAX_NODE_TITLE_BYTES} bytes",
                    node.id
                )));
            }
            if let Some(prompt) = &node.prompt {
                if prompt.len() > MAX_NODE_TITLE_BYTES {
                    return Err(StoreError::invalid(format!(
                        "node {} prompt exceeds {MAX_NODE_TITLE_BYTES} bytes",
                        node.id
                    )));
                }
            }
            if let Some(role) = &node.role {
                if role.trim().is_empty() || role.len() > MAX_ROLE_BYTES {
                    return Err(StoreError::invalid(format!(
                        "node {} has an invalid role label",
                        node.id
                    )));
                }
            }
            if node.artifacts.len() > MAX_ARTIFACTS {
                return Err(StoreError::invalid(format!(
                    "node {} has too many artifacts (max {MAX_ARTIFACTS})",
                    node.id
                )));
            }
            for artifact in &node.artifacts {
                if artifact.len() > MAX_ARTIFACT_BYTES {
                    return Err(StoreError::invalid(format!(
                        "node {} artifact reference exceeds {MAX_ARTIFACT_BYTES} bytes",
                        node.id
                    )));
                }
            }
            if let Some(checkpoint) = &node.checkpoint {
                if checkpoint.len() > MAX_WORKFLOW_CHECKPOINT_BYTES {
                    return Err(StoreError::invalid(format!(
                        "node {} checkpoint exceeds {MAX_WORKFLOW_CHECKPOINT_BYTES} bytes",
                        node.id
                    )));
                }
            }
            match (node.approval_required, node.approval) {
                (false, ApprovalState::NotRequired) => {}
                (
                    true,
                    ApprovalState::Pending | ApprovalState::Approved | ApprovalState::Denied,
                ) => {}
                _ => {
                    return Err(StoreError::invalid(format!(
                        "node {} has an inconsistent approval state",
                        node.id
                    )))
                }
            }
            if self.nodes.iter().skip(idx + 1).any(|o| o.id == node.id) {
                return Err(StoreError::invalid(format!(
                    "duplicate node id {:?}",
                    node.id
                )));
            }
            let mut seen_deps: Vec<&str> = Vec::with_capacity(node.depends_on.len());
            for dep in &node.depends_on {
                if dep == &node.id {
                    return Err(StoreError::invalid(format!(
                        "node {} cannot depend on itself",
                        node.id
                    )));
                }
                if seen_deps.contains(&dep.as_str()) {
                    return Err(StoreError::invalid(format!(
                        "node {} has a duplicate dependency {dep:?}",
                        node.id
                    )));
                }
                seen_deps.push(dep.as_str());
                if self.find(dep).is_none() {
                    return Err(StoreError::invalid(format!(
                        "node {} depends on unknown node {dep:?}",
                        node.id
                    )));
                }
                edge_count += 1;
            }
        }
        if edge_count > MAX_WORKFLOW_EDGES {
            return Err(StoreError::invalid(format!(
                "workflow has too many edges: {edge_count} (max {MAX_WORKFLOW_EDGES})"
            )));
        }
        // Cycle detection + longest path depth via memoized DFS.
        let mut state = vec![0u8; self.nodes.len()]; // 0 unvisited, 1 visiting, 2 done
        let mut memo = vec![0usize; self.nodes.len()];
        for idx in 0..self.nodes.len() {
            if state[idx] == 0 {
                Self::dfs_depth(&self.nodes, idx, &mut state, &mut memo)?;
            }
        }
        let depth = memo.iter().copied().max().unwrap_or(0);
        if depth > MAX_WORKFLOW_DEPTH {
            return Err(StoreError::invalid(format!(
                "workflow depth {depth} exceeds {MAX_WORKFLOW_DEPTH}"
            )));
        }
        Ok(())
    }

    fn dfs_depth(
        nodes: &[WorkflowNode],
        idx: usize,
        state: &mut [u8],
        memo: &mut [usize],
    ) -> Result<usize, StoreError> {
        match state[idx] {
            1 => {
                return Err(StoreError::invalid(format!(
                    "workflow contains a dependency cycle involving node {:?}",
                    nodes[idx].id
                )))
            }
            2 => return Ok(memo[idx]),
            _ => {}
        }
        state[idx] = 1;
        let mut depth = 1usize;
        for dep in &nodes[idx].depends_on {
            let dep_idx = nodes
                .iter()
                .position(|n| &n.id == dep)
                .ok_or_else(|| StoreError::invalid(format!("unknown dependency {dep:?}")))?;
            let dep_depth = Self::dfs_depth(nodes, dep_idx, state, memo)?;
            depth = depth.max(dep_depth + 1);
        }
        memo[idx] = depth;
        state[idx] = 2;
        Ok(depth)
    }

    /// Nodes eligible to run now, capped at `limit` and
    /// [`MAX_WORKFLOW_PARALLEL`].
    pub fn ready_nodes(&self, limit: usize) -> Vec<&WorkflowNode> {
        self.eligible_nodes(limit)
    }

    fn node_eligible(node: &WorkflowNode) -> bool {
        matches!(node.status, NodeStatus::Pending | NodeStatus::Interrupted)
            && (!node.approval_required || node.approval == ApprovalState::Approved)
    }

    /// Eligible nodes with approval enforcement (the authoritative helper).
    pub fn eligible_nodes(&self, limit: usize) -> Vec<&WorkflowNode> {
        let limit = limit.min(MAX_WORKFLOW_PARALLEL);
        self.nodes
            .iter()
            .filter(|node| Self::node_eligible(node) && self.prereqs_done(node))
            .take(limit)
            .collect()
    }

    /// Mark `Running` nodes as `Interrupted` (restart recovery).
    pub fn mark_interrupted(&mut self) -> usize {
        let mut count = 0;
        for node in &mut self.nodes {
            if node.status == NodeStatus::Running {
                node.status = NodeStatus::Interrupted;
                count += 1;
            }
        }
        self.propagate_blocks();
        count
    }

    /// Block nodes whose prerequisite failed or was blocked.
    pub fn propagate_blocks(&mut self) {
        loop {
            let mut changed = false;
            let snapshot: Vec<(String, NodeStatus)> = self
                .nodes
                .iter()
                .map(|n| (n.id.clone(), n.status))
                .collect();
            for node in &mut self.nodes {
                if matches!(
                    node.status,
                    NodeStatus::Done | NodeStatus::Failed | NodeStatus::Blocked
                ) {
                    continue;
                }
                for dep in &node.depends_on {
                    if let Some((dep_id, dep_status)) = snapshot.iter().find(|(id, _)| id == dep) {
                        if matches!(dep_status, NodeStatus::Failed | NodeStatus::Blocked) {
                            node.status = NodeStatus::Blocked;
                            node.blocked_reason =
                                Some(format!("dependency {dep_id} is {}", dep_status.as_str()));
                            changed = true;
                            break;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// Transition an eligible node to `Running`, incrementing attempts.
    pub fn start_node(&mut self, id: &str, now: u64) -> Result<(), StoreError> {
        let idx = self
            .nodes
            .iter()
            .position(|n| n.id == id)
            .ok_or_else(|| StoreError::invalid(format!("unknown node {id:?}")))?;
        let node = &self.nodes[idx];
        if !Self::node_eligible(node) {
            if node.approval_required && node.approval != ApprovalState::Approved {
                return Err(StoreError::invalid(format!(
                    "node {id:?} requires approval before running"
                )));
            }
            return Err(StoreError::invalid(format!(
                "node {id:?} is not eligible from status {}",
                node.status.as_str()
            )));
        }
        if !self.prereqs_done(node) {
            return Err(StoreError::invalid(format!(
                "node {id:?} has unfinished prerequisites"
            )));
        }
        let node = &mut self.nodes[idx];
        node.status = NodeStatus::Running;
        node.attempts = node.attempts.saturating_add(1);
        node.blocked_reason = None;
        self.updated_at = now.max(self.created_at).max(self.updated_at);
        Ok(())
    }

    /// Complete a running node, storing a bounded checkpoint and artifact refs.
    pub fn complete_node(
        &mut self,
        id: &str,
        checkpoint: &str,
        artifacts: Vec<String>,
        now: u64,
    ) -> Result<(), StoreError> {
        let idx = self
            .nodes
            .iter()
            .position(|n| n.id == id)
            .ok_or_else(|| StoreError::invalid(format!("unknown node {id:?}")))?;
        if self.nodes[idx].status != NodeStatus::Running {
            return Err(StoreError::invalid(format!("node {id:?} is not running")));
        }
        let checkpoint = bound_utf8(checkpoint, MAX_WORKFLOW_CHECKPOINT_BYTES);
        self.nodes[idx].status = NodeStatus::Done;
        self.nodes[idx].checkpoint = Some(checkpoint);
        self.nodes[idx].artifacts = bound_artifacts(artifacts);
        self.nodes[idx].blocked_reason = None;
        self.updated_at = now.max(self.created_at).max(self.updated_at);
        Ok(())
    }

    /// Fail a running node and block downstream dependents.
    pub fn fail_node(&mut self, id: &str, reason: &str, now: u64) -> Result<(), StoreError> {
        let idx = self
            .nodes
            .iter()
            .position(|n| n.id == id)
            .ok_or_else(|| StoreError::invalid(format!("unknown node {id:?}")))?;
        if self.nodes[idx].status != NodeStatus::Running {
            return Err(StoreError::invalid(format!("node {id:?} is not running")));
        }
        self.nodes[idx].status = NodeStatus::Failed;
        self.nodes[idx].checkpoint = Some(bound_utf8(reason, MAX_WORKFLOW_CHECKPOINT_BYTES));
        self.updated_at = now.max(self.created_at).max(self.updated_at);
        self.propagate_blocks();
        Ok(())
    }

    /// Manually block a node (not Done/Failed/Running).
    pub fn block_node(&mut self, id: &str, reason: &str, now: u64) -> Result<(), StoreError> {
        let idx = self
            .nodes
            .iter()
            .position(|n| n.id == id)
            .ok_or_else(|| StoreError::invalid(format!("unknown node {id:?}")))?;
        match self.nodes[idx].status {
            NodeStatus::Done | NodeStatus::Failed | NodeStatus::Running => {
                return Err(StoreError::invalid(format!(
                    "node {id:?} cannot be blocked from status {}",
                    self.nodes[idx].status.as_str()
                )))
            }
            _ => {}
        }
        self.nodes[idx].status = NodeStatus::Blocked;
        self.nodes[idx].blocked_reason = Some(bound_utf8(
            if reason.trim().is_empty() {
                "blocked by owner"
            } else {
                reason
            },
            256,
        ));
        self.updated_at = now.max(self.created_at).max(self.updated_at);
        self.propagate_blocks();
        Ok(())
    }

    /// Unblock a node. A node with a failed/blocked prerequisite stays refused
    /// (unblock the prerequisite or fix it first); approvals are never reset.
    pub fn unblock_node(&mut self, id: &str, now: u64) -> Result<(), StoreError> {
        let idx = self
            .nodes
            .iter()
            .position(|n| n.id == id)
            .ok_or_else(|| StoreError::invalid(format!("unknown node {id:?}")))?;
        if self.nodes[idx].status != NodeStatus::Blocked {
            return Err(StoreError::invalid(format!("node {id:?} is not blocked")));
        }
        let deps_failed = self.nodes[idx].depends_on.iter().any(|dep| {
            self.nodes
                .iter()
                .find(|n| &n.id == dep)
                .is_some_and(|d| matches!(d.status, NodeStatus::Failed | NodeStatus::Blocked))
        });
        if deps_failed {
            return Err(StoreError::invalid(format!(
                "node {id:?} has a failed or blocked prerequisite"
            )));
        }
        if self.nodes[idx].approval_required && self.nodes[idx].approval == ApprovalState::Denied {
            return Err(StoreError::invalid(format!(
                "node {id:?} approval was denied"
            )));
        }
        self.nodes[idx].status = if self.nodes[idx].approval_required
            && self.nodes[idx].approval == ApprovalState::Pending
        {
            NodeStatus::WaitingApproval
        } else {
            NodeStatus::Pending
        };
        self.nodes[idx].blocked_reason = None;
        self.updated_at = now.max(self.created_at).max(self.updated_at);
        Ok(())
    }

    /// Grant or deny an approval gate. Denying blocks the node; granting only
    /// clears the gate and never bypasses future retry checks.
    pub fn decide_approval(&mut self, id: &str, approve: bool, now: u64) -> Result<(), StoreError> {
        let idx = self
            .nodes
            .iter()
            .position(|n| n.id == id)
            .ok_or_else(|| StoreError::invalid(format!("unknown node {id:?}")))?;
        if !self.nodes[idx].approval_required {
            return Err(StoreError::invalid(format!(
                "node {id:?} does not require approval"
            )));
        }
        match self.nodes[idx].status {
            NodeStatus::Done | NodeStatus::Failed | NodeStatus::Running => {
                return Err(StoreError::invalid(format!(
                    "node {id:?} approval cannot change from status {}",
                    self.nodes[idx].status.as_str()
                )))
            }
            _ => {}
        }
        if approve {
            self.nodes[idx].approval = ApprovalState::Approved;
            if matches!(
                self.nodes[idx].status,
                NodeStatus::WaitingApproval | NodeStatus::Blocked
            ) {
                self.nodes[idx].status = NodeStatus::Pending;
            }
            self.nodes[idx].blocked_reason = None;
        } else {
            self.nodes[idx].approval = ApprovalState::Denied;
            self.nodes[idx].status = NodeStatus::Blocked;
            self.nodes[idx].blocked_reason = Some("approval denied".to_string());
        }
        self.updated_at = now.max(self.created_at).max(self.updated_at);
        Ok(())
    }

    /// Reset an interrupted node to pending for resume. Required approvals
    /// stay enforced (this never clears `approval`).
    pub fn resume_node(&mut self, id: &str, now: u64) -> Result<(), StoreError> {
        let idx = self
            .nodes
            .iter()
            .position(|n| n.id == id)
            .ok_or_else(|| StoreError::invalid(format!("unknown node {id:?}")))?;
        if self.nodes[idx].status != NodeStatus::Interrupted {
            return Err(StoreError::invalid(format!(
                "node {id:?} is not interrupted"
            )));
        }
        if self.nodes[idx].approval_required && self.nodes[idx].approval != ApprovalState::Approved
        {
            return Err(StoreError::invalid(format!(
                "node {id:?} requires approval before resuming"
            )));
        }
        self.nodes[idx].status = NodeStatus::Pending;
        self.updated_at = now.max(self.created_at).max(self.updated_at);
        Ok(())
    }

    /// Node prompt including optional role assignment (bounded).
    pub fn node_prompt(node: &WorkflowNode, workflow_title: &str) -> String {
        let body = node.prompt.as_deref().unwrap_or(&node.title);
        let mut prompt = String::new();
        if let Some(role) = &node.role {
            prompt.push_str(&format!("[role: {role}] "));
        }
        prompt.push_str(workflow_title);
        prompt.push_str(" / ");
        prompt.push_str(&node.id);
        prompt.push_str(": ");
        prompt.push_str(body);
        bound_utf8(&prompt, MAX_NODE_TITLE_BYTES + MAX_ROLE_BYTES + 64)
    }
}

fn bound_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn bound_artifacts(artifacts: Vec<String>) -> Vec<String> {
    artifacts
        .into_iter()
        .take(MAX_ARTIFACTS)
        .map(|a| bound_utf8(&a, MAX_ARTIFACT_BYTES))
        .collect()
}

/// Persistent file-backed workflow store rooted at a directory.
#[derive(Debug, Clone)]
pub struct WorkflowStore {
    root: PathBuf,
}

impl WorkflowStore {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = dir.into();
        ensure_dir_700(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn read_workflow(&self, id: &str) -> Result<Workflow, StoreError> {
        validate_id_generic(id, "workflow", MAX_WORKFLOW_ID_BYTES)?;
        let path = self.path_for(id);
        let bytes = read_file_capped(&path, MAX_WORKFLOW_FILE_BYTES + 1)?;
        if bytes.len() > MAX_WORKFLOW_FILE_BYTES {
            return Err(StoreError::invalid(format!(
                "workflow file exceeds {MAX_WORKFLOW_FILE_BYTES} bytes"
            )));
        }
        let workflow: Workflow = serde_json::from_slice(&bytes).map_err(|e| {
            StoreError::corruption(format!("workflow {id:?} is not valid JSON: {e}"))
        })?;
        workflow.validate().map_err(|e| {
            StoreError::corruption(format!("workflow {id:?} failed validation: {e}"))
        })?;
        if workflow.id != id {
            return Err(StoreError::corruption(format!(
                "workflow file {id:?} contains mismatched id {:?}",
                workflow.id
            )));
        }
        Ok(workflow)
    }

    fn count(&self) -> usize {
        fs::read_dir(&self.root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        let path = entry.path();
                        path.extension().and_then(|e| e.to_str()) == Some("json")
                            && path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .is_some_and(|stem| {
                                    validate_id_generic(stem, "workflow", MAX_WORKFLOW_ID_BYTES)
                                        .is_ok()
                                })
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    /// Validate and atomically persist a workflow (0600). Invalid graphs are
    /// rejected before any file is written.
    pub fn put(&self, workflow: &Workflow) -> Result<(), StoreError> {
        workflow.validate()?;
        let path = self.path_for(&workflow.id);
        if !path.exists() && self.count() >= MAX_WORKFLOWS {
            return Err(StoreError::invalid(format!(
                "workflow store is full: max {MAX_WORKFLOWS}"
            )));
        }
        let bytes = serde_json::to_vec(workflow)?;
        if bytes.len() > MAX_WORKFLOW_FILE_BYTES {
            return Err(StoreError::invalid(format!(
                "workflow serializes to {} bytes, exceeding {MAX_WORKFLOW_FILE_BYTES}",
                bytes.len()
            )));
        }
        ensure_dir_700(&self.root)?;
        atomic_write(&path, &bytes)
    }

    pub fn get(&self, id: &str) -> Result<Workflow, StoreError> {
        self.read_workflow(id)
    }

    /// Apply `f`, re-validate the graph before any write and persist.
    pub fn update<F>(&self, id: &str, f: F) -> Result<Workflow, StoreError>
    where
        F: FnOnce(&mut Workflow),
    {
        let mut workflow = self.get(id)?;
        f(&mut workflow);
        workflow.id = id.to_string();
        workflow.validate()?;
        self.put(&workflow)?;
        Ok(workflow)
    }

    pub fn remove(&self, id: &str) -> Result<(), StoreError> {
        validate_id_generic(id, "workflow", MAX_WORKFLOW_ID_BYTES)?;
        match fs::remove_file(self.path_for(id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Bounded, paged listing for the board (updated_at descending, id asc).
    pub fn list_page(&self, page: usize, page_size: usize) -> WorkflowPage {
        let page = page.min(MAX_WORKFLOW_PAGE);
        let page_size = page_size.clamp(1, MAX_WORKFLOW_PAGE_SIZE);
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(_) => {
                return WorkflowPage {
                    workflows: Vec::new(),
                    page,
                    page_size,
                    total: 0,
                }
            }
        };
        let mut ids: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if validate_id_generic(stem, "workflow", MAX_WORKFLOW_ID_BYTES).is_ok() {
                    ids.push(stem.to_owned());
                }
            }
        }
        ids.sort();
        let mut workflows = Vec::new();
        for id in ids {
            if let Ok(workflow) = self.read_workflow(&id) {
                workflows.push(workflow);
            }
        }
        workflows.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let total = workflows.len();
        let start = page.saturating_mul(page_size).min(total);
        let end = start.saturating_add(page_size).min(total);
        WorkflowPage {
            workflows: workflows[start..end].to_vec(),
            page,
            page_size,
            total,
        }
    }

    /// Restart recovery: mark every `Running` node `Interrupted` and propagate
    /// blocked downstream states. Returns the affected workflows.
    pub fn recover_interrupted(&self) -> Result<Vec<Workflow>, StoreError> {
        let mut recovered = Vec::new();
        let mut all = self.list_page(0, MAX_WORKFLOW_PAGE_SIZE);
        let total = all.total;
        let mut workflows = std::mem::take(&mut all.workflows);
        let pages = total.div_ceil(MAX_WORKFLOW_PAGE_SIZE);
        for page in 1..pages {
            workflows.extend(self.list_page(page, MAX_WORKFLOW_PAGE_SIZE).workflows);
        }
        for mut workflow in workflows {
            let changed = workflow.mark_interrupted();
            if changed > 0 {
                self.put(&workflow)?;
                recovered.push(workflow);
            }
        }
        recovered.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(recovered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, WorkflowStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = WorkflowStore::new(dir.path().join("workflows")).unwrap();
        (dir, store)
    }

    fn wf(nodes: Vec<WorkflowNode>) -> Workflow {
        Workflow {
            id: "wf".to_string(),
            title: "Workflow".to_string(),
            nodes,
            created_at: 100,
            updated_at: 100,
        }
    }

    #[test]
    fn valid_dag_round_trip_and_paged_listing() {
        let (_dir, store) = store();
        let workflow = Workflow::chain(
            "deploy",
            "Deploy",
            &[
                ("research", "Research"),
                ("implementation", "Implementation"),
                ("review", "Review"),
            ],
            100,
        );
        store.put(&workflow).unwrap();
        let loaded = store.get("deploy").unwrap();
        assert_eq!(loaded, workflow);
        assert_eq!(loaded.status(), WorkflowStatus::Pending);
        let ready = loaded.eligible_nodes(MAX_WORKFLOW_PARALLEL);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, "research");

        for i in 0..(MAX_WORKFLOW_PAGE_SIZE + 3) {
            let mut w = Workflow::chain(
                format!("wf-{i:03}"),
                format!("W{i}"),
                &[("a", "A")],
                100 + i as u64,
            );
            w.updated_at = 100 + i as u64;
            store.put(&w).unwrap();
        }
        let page0 = store.list_page(0, MAX_WORKFLOW_PAGE_SIZE);
        assert_eq!(page0.total, MAX_WORKFLOW_PAGE_SIZE + 4);
        assert_eq!(page0.workflows.len(), MAX_WORKFLOW_PAGE_SIZE);
        // Requested page size is capped.
        let capped = store.list_page(0, 10_000);
        assert_eq!(capped.page_size, MAX_WORKFLOW_PAGE_SIZE);
        let page1 = store.list_page(1, MAX_WORKFLOW_PAGE_SIZE);
        assert_eq!(page1.workflows.len(), 4);
        // Out-of-range page is empty and bounded.
        let empty = store.list_page(MAX_WORKFLOW_PAGE, MAX_WORKFLOW_PAGE_SIZE);
        assert!(empty.workflows.is_empty());
    }

    #[test]
    fn cyclic_and_invalid_graphs_are_rejected_before_any_effect() {
        let (_dir, store) = store();
        let cyclic = wf(vec![
            WorkflowNode::new("a", "A").with_dep("c"),
            WorkflowNode::new("b", "B").with_dep("a"),
            WorkflowNode::new("c", "C").with_dep("b"),
        ]);
        assert!(store.put(&cyclic).is_err());
        assert!(store.get("wf").is_err());
        assert_eq!(store.list_page(0, 10).total, 0);

        let self_dep = wf(vec![WorkflowNode::new("a", "A").with_dep("a")]);
        assert!(store.put(&self_dep).is_err());

        let unknown = wf(vec![WorkflowNode::new("a", "A").with_dep("missing")]);
        assert!(store.put(&unknown).is_err());

        let dup_ids = wf(vec![
            WorkflowNode::new("a", "A"),
            WorkflowNode::new("a", "A2"),
        ]);
        assert!(store.put(&dup_ids).is_err());

        let mut empty_title = wf(vec![WorkflowNode::new("a", "A")]);
        empty_title.title = "   ".to_string();
        assert!(store.put(&empty_title).is_err());

        let dup_dep = wf(vec![
            WorkflowNode::new("a", "A"),
            WorkflowNode::new("b", "B").with_dep("a").with_dep("a"),
        ]);
        assert!(store.put(&dup_dep).is_err());
        assert_eq!(store.list_page(0, 10).total, 0);
    }

    #[test]
    fn node_edge_and_depth_limits_are_enforced() {
        let (_dir, store) = store();
        // Node limit: max accepted, max+1 rejected.
        let max_nodes: Vec<WorkflowNode> = (0..MAX_WORKFLOW_NODES)
            .map(|i| WorkflowNode::new(format!("n{i:02}"), format!("N{i}")))
            .collect();
        let mut ok = wf(max_nodes.clone());
        store.put(&ok).unwrap();
        ok.id = "too-many".to_string();
        ok.nodes.push(WorkflowNode::new("extra", "Extra"));
        assert!(store.put(&ok).is_err());

        // Depth limit: a chain of MAX_WORKFLOW_DEPTH accepted, +1 rejected.
        let mut chain = Vec::new();
        for i in 0..=MAX_WORKFLOW_DEPTH {
            let mut node = WorkflowNode::new(format!("d{i}"), format!("D{i}"));
            if i > 0 {
                node = node.with_dep(format!("d{}", i - 1));
            }
            chain.push(node);
        }
        let mut deep = wf(chain.clone());
        deep.id = "deep".to_string();
        assert!(store.put(&deep).is_err(), "exceeds depth");
        chain.remove(0);
        // Rebuild with exactly MAX_WORKFLOW_DEPTH nodes.
        let mut exact = Vec::new();
        for i in 0..MAX_WORKFLOW_DEPTH {
            let mut node = WorkflowNode::new(format!("e{i}"), format!("E{i}"));
            if i > 0 {
                node = node.with_dep(format!("e{}", i - 1));
            }
            exact.push(node);
        }
        let mut ok_depth = wf(exact);
        ok_depth.id = "ok-depth".to_string();
        store.put(&ok_depth).unwrap();

        // Edge limit: 33 nodes each depending on n00 is 32 edges <= 64; build
        // many deps on a 32-node graph to exceed MAX_WORKFLOW_EDGES.
        let mut edges = vec![WorkflowNode::new("root", "Root")];
        for i in 0..(MAX_WORKFLOW_NODES - 1) {
            edges.push(WorkflowNode::new(format!("c{i:02}"), format!("C{i}")).with_dep("root"));
        }
        let mut edge_ok = wf(edges);
        edge_ok.id = "edges-ok".to_string();
        store.put(&edge_ok).unwrap();
        let mut many = vec![WorkflowNode::new("r", "R")];
        for i in 1..MAX_WORKFLOW_NODES {
            let mut node = WorkflowNode::new(format!("m{i:02}"), format!("M{i}"));
            for d in 0..3 {
                if d < i {
                    node = node.with_dep(format!("m{d:02}"));
                }
            }
            many.push(node);
        }
        let mut over = wf(many);
        over.id = "edges-over".to_string();
        let edge_count: usize = over.nodes.iter().map(|n| n.depends_on.len()).sum();
        assert!(edge_count > MAX_WORKFLOW_EDGES);
        assert!(store.put(&over).is_err());
    }

    #[test]
    fn parallel_batch_is_bounded() {
        let mut nodes = vec![
            WorkflowNode::new("a", "A"),
            WorkflowNode::new("b", "B"),
            WorkflowNode::new("c", "C"),
            WorkflowNode::new("d", "D"),
        ];
        for node in &mut nodes {
            node.depends_on.clear();
        }
        let workflow = wf(nodes);
        assert_eq!(workflow.eligible_nodes(10).len(), MAX_WORKFLOW_PARALLEL);
        assert_eq!(workflow.eligible_nodes(1).len(), 1);
    }

    #[test]
    fn workflow_runs_research_implementation_review_with_dependencies() {
        let (_dir, store) = store();
        let mut workflow = Workflow::chain(
            "ship",
            "Ship feature",
            &[
                ("research", "Research"),
                ("implementation", "Implementation"),
                ("review", "Review"),
            ],
            100,
        );
        store.put(&workflow).unwrap();

        // Only research is initially eligible.
        assert_eq!(workflow.eligible_nodes(4)[0].id, "research");
        assert!(workflow.start_node("implementation", 101).is_err());
        workflow.start_node("research", 101).unwrap();
        assert_eq!(workflow.status(), WorkflowStatus::Running);
        workflow
            .complete_node("research", "notes", vec!["session:research".into()], 102)
            .unwrap();
        // Implementation now eligible; review still blocked by dependency.
        assert_eq!(workflow.eligible_nodes(4)[0].id, "implementation");
        assert!(workflow.start_node("review", 103).is_err());
        workflow.start_node("implementation", 103).unwrap();
        workflow
            .complete_node(
                "implementation",
                "diff ready",
                vec!["artifact:patch".into()],
                104,
            )
            .unwrap();
        workflow.start_node("review", 105).unwrap();
        workflow
            .complete_node("review", "approved", vec![], 106)
            .unwrap();
        assert_eq!(workflow.status(), WorkflowStatus::Done);
        let saved = workflow;
        store.put(&saved).unwrap();
        assert_eq!(store.get("ship").unwrap().status(), WorkflowStatus::Done);
    }

    #[test]
    fn failed_dependency_blocks_downstream_steps() {
        let mut workflow = Workflow::chain(
            "fail-chain",
            "Chain",
            &[("a", "A"), ("b", "B"), ("c", "C")],
            100,
        );
        workflow.start_node("a", 101).unwrap();
        workflow.fail_node("a", "boom", 102).unwrap();
        assert_eq!(workflow.status(), WorkflowStatus::Failed);
        let b = workflow.find("b").unwrap();
        let c = workflow.find("c").unwrap();
        assert_eq!(b.status, NodeStatus::Blocked);
        assert_eq!(c.status, NodeStatus::Blocked);
        assert!(b.blocked_reason.as_deref().unwrap().contains("a"));
        assert!(workflow.eligible_nodes(4).is_empty());
        // Unblocking downstream does not bypass the failed prerequisite.
        assert!(workflow.unblock_node("b", 103).is_err());
        assert!(workflow.start_node("b", 103).is_err());
    }

    #[test]
    fn manual_block_and_unblock_round_trip() {
        let mut workflow = wf(vec![
            WorkflowNode::new("a", "A"),
            WorkflowNode::new("b", "B").with_dep("a"),
        ]);
        workflow.block_node("a", "waiting for owner", 101).unwrap();
        assert_eq!(workflow.find("a").unwrap().status, NodeStatus::Blocked);
        assert_eq!(workflow.find("b").unwrap().status, NodeStatus::Blocked);
        assert!(workflow.eligible_nodes(4).is_empty());
        workflow.unblock_node("a", 102).unwrap();
        assert_eq!(workflow.find("a").unwrap().status, NodeStatus::Pending);
        // b remains blocked until the graph is re-evaluated by unblocking it
        // (its dependency is no longer failed/blocked).
        workflow.unblock_node("b", 102).unwrap();
        assert_eq!(workflow.find("b").unwrap().status, NodeStatus::Pending);
        assert_eq!(workflow.eligible_nodes(4)[0].id, "a");
        workflow.start_node("a", 103).unwrap();
        workflow.complete_node("a", "ok", vec![], 104).unwrap();
        assert_eq!(workflow.eligible_nodes(4)[0].id, "b");
    }

    #[test]
    fn approval_gates_cannot_be_bypassed_by_retry_or_resume() {
        let mut workflow = wf(vec![
            WorkflowNode::new("a", "A"),
            WorkflowNode::new("b", "B").with_dep("a").with_approval(),
        ]);
        // b is not eligible before approval even though a is pending.
        workflow.start_node("a", 101).unwrap();
        workflow.complete_node("a", "ok", vec![], 102).unwrap();
        assert!(workflow.eligible_nodes(4).is_empty());
        assert_eq!(workflow.status(), WorkflowStatus::WaitingApproval);
        // Retry/resume/start cannot bypass the gate.
        assert!(workflow.start_node("b", 103).is_err());
        assert!(workflow.resume_node("b", 103).is_err());
        // Denied approval blocks; retry still cannot run.
        workflow.decide_approval("b", false, 104).unwrap();
        assert_eq!(workflow.find("b").unwrap().approval, ApprovalState::Denied);
        assert_eq!(workflow.find("b").unwrap().status, NodeStatus::Blocked);
        assert!(workflow.start_node("b", 105).is_err());
        assert!(workflow.unblock_node("b", 105).is_err());
        // Approve, run and fail; retry keeps the approval but still requires it.
        workflow.decide_approval("b", true, 106).unwrap();
        assert_eq!(
            workflow.find("b").unwrap().approval,
            ApprovalState::Approved
        );
        workflow.start_node("b", 107).unwrap();
        workflow.fail_node("b", "transient", 108).unwrap();
        assert_eq!(workflow.find("b").unwrap().status, NodeStatus::Failed);
        // A fresh retry (reset to pending) still sees the required approval
        // field, and an unapproved node can never become eligible.
        let mut retry = workflow.clone();
        retry.nodes[1].status = NodeStatus::Pending;
        retry.nodes[1].approval = ApprovalState::Pending;
        assert!(retry.start_node("b", 109).is_err());
        assert!(retry.eligible_nodes(4).is_empty());
    }

    #[test]
    fn restart_recovery_marks_running_interrupted_and_resumes_eligible() {
        let (_dir, store) = store();
        let mut workflow = Workflow::chain("resume-me", "Resume", &[("a", "A"), ("b", "B")], 100);
        workflow.start_node("a", 101).unwrap();
        store.put(&workflow).unwrap();
        let recovered = store.recover_interrupted().unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, "resume-me");
        let loaded = store.get("resume-me").unwrap();
        assert_eq!(loaded.find("a").unwrap().status, NodeStatus::Interrupted);
        assert_eq!(loaded.find("a").unwrap().attempts, 1);
        assert_eq!(loaded.status(), WorkflowStatus::Interrupted);
        // Interrupted eligible node resumes durably through the same runner.
        let mut resumed = loaded.clone();
        assert_eq!(resumed.eligible_nodes(4)[0].id, "a");
        resumed.resume_node("a", 102).unwrap();
        resumed.start_node("a", 103).unwrap();
        assert_eq!(resumed.find("a").unwrap().attempts, 2);
        resumed.complete_node("a", "done", vec![], 104).unwrap();
        assert_eq!(resumed.eligible_nodes(4)[0].id, "b");
        store.put(&resumed).unwrap();
        assert_eq!(
            store.get("resume-me").unwrap().find("a").unwrap().status,
            NodeStatus::Done
        );
        // Second recovery is a no-op for non-running workflows.
        assert!(store.recover_interrupted().unwrap().is_empty());
    }

    #[test]
    fn node_prompt_includes_role_and_is_bounded() {
        let mut node = WorkflowNode::new("research", "Research the topic").with_role("researcher");
        let prompt = Workflow::node_prompt(&node, "Ship it");
        assert!(prompt.contains("[role: researcher]"), "{prompt}");
        assert!(prompt.contains("Research the topic"), "{prompt}");
        node.title = "x".repeat(MAX_NODE_TITLE_BYTES);
        let bounded = Workflow::node_prompt(&node, "Ship it");
        assert!(bounded.len() <= MAX_NODE_TITLE_BYTES + MAX_ROLE_BYTES + 64);
    }

    #[cfg(unix)]
    #[test]
    fn files_have_0600_permissions_and_dir_0700() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, store) = store();
        store
            .put(&Workflow::chain("perm", "Perm", &[("a", "A")], 100))
            .unwrap();
        let mode = fs::metadata(store.root().join("perm.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(store.root()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
    }
}
