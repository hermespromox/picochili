//! Bounded context assembly planner (Phase 2 P2.4).
//!
//! The planner selects a deterministic prefix and recent complete turns under
//! two independent budgets: a model token budget (with output reservation) and
//! a serialized byte budget. Optional sections that do not fit are omitted
//! visibly; mandatory prefix overflow and oversized capped inputs are rejected
//! visibly rather than truncated.
//!
//! # Conservative token estimate
//!
//! Token counts are provider-specific and exact tokenization would require the
//! model's vocabulary. This planner deliberately over-estimates:
//!
//! * every text/JSON section costs `ceil(utf8_bytes / 3)` tokens, because a
//!   common tokenizer averages roughly 4 bytes/token for English while denser
//!   scripts (CJK, punctuation-heavy JSON) can approach 1 token per 2-3 bytes;
//! * each message adds 4 tokens of framing overhead;
//! * each tool schema adds 8 tokens of framing overhead.
//!
//! The estimate is therefore never lower than `ceil(bytes / 3)` for a section
//! and is documented here so limits can be adjusted consciously.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt;
use std::ops::Range;

/// Cap for each approved memory document (MEMORY.md and USER.md separately).
pub const MAX_MEMORY_BYTES: usize = 8 * 1024;
/// Cap for an active skill body.
pub const MAX_SKILL_BODY_BYTES: usize = 32 * 1024;
/// Cap for the skill catalog excerpt.
pub const MAX_CATALOG_BYTES: usize = 8 * 1024;
/// Cap for serialized request bytes.
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;
/// Cap for one user input/current request.
pub const MAX_USER_INPUT_BYTES: usize = 16 * 1024;
/// Conservative bytes-per-token divisor documented in the module docs.
pub const CONSERVATIVE_BYTES_PER_TOKEN: usize = 3;

/// Conservative token estimate for a string section.
pub fn estimate_tokens_str(text: &str) -> usize {
    bytes_to_tokens(text.len()) + 4
}

/// Conservative token estimate for a JSON section.
pub fn estimate_tokens_json<T: Serialize>(value: &T) -> usize {
    let bytes = serde_json::to_vec(value).map(|v| v.len()).unwrap_or(0);
    bytes_to_tokens(bytes) + 8
}

fn bytes_to_tokens(bytes: usize) -> usize {
    bytes.div_ceil(CONSERVATIVE_BYTES_PER_TOKEN)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StableIdentity {
    pub id: String,
    pub instructions: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedMemory {
    pub memory_md: String,
    pub user_md: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveSkill {
    pub name: String,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// One assistant tool call preserved for replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Assistant tool calls preserved for replay. Empty for other roles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

impl Message {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: Vec::new(),
        }
    }

    /// Assistant message carrying one or more replayable tool calls.
    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_call_id: None,
            tool_name: None,
            tool_calls,
        }
    }

    /// Tool-role result bound to the originating call id.
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: None,
            tool_calls: Vec::new(),
        }
    }
}

/// One complete (or incomplete) historical turn. Only complete turns are
/// eligible for context; a turn is never split to make it fit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub id: String,
    pub messages: Vec<Message>,
    pub completed: bool,
}

impl Turn {
    /// Whether assistant tool calls and tool-role results in this turn form a
    /// complete, unique one-to-one pairing replayable by a provider.
    pub fn pairing_valid(&self) -> bool {
        let mut calls: HashSet<&str> = HashSet::new();
        for message in &self.messages {
            if message.role == Role::Assistant {
                for call in &message.tool_calls {
                    if !calls.insert(call.id.as_str()) {
                        return false;
                    }
                }
            }
        }
        let mut answered: HashSet<&str> = HashSet::new();
        for message in &self.messages {
            if message.role == Role::Tool {
                let Some(id) = message.tool_call_id.as_deref() else {
                    return false;
                };
                if !calls.contains(id) || !answered.insert(id) {
                    return false;
                }
            }
        }
        calls.len() == answered.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextLimits {
    pub context_tokens: usize,
    pub reserve_output_tokens: usize,
    pub max_request_bytes: usize,
    pub max_memory_bytes: usize,
    pub max_skill_body_bytes: usize,
    pub max_catalog_bytes: usize,
    pub max_user_input_bytes: usize,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self::new(8192, 1024)
    }
}

impl ContextLimits {
    pub fn new(context_tokens: usize, reserve_output_tokens: usize) -> Self {
        Self {
            context_tokens,
            reserve_output_tokens,
            max_request_bytes: MAX_REQUEST_BYTES,
            max_memory_bytes: MAX_MEMORY_BYTES,
            max_skill_body_bytes: MAX_SKILL_BODY_BYTES,
            max_catalog_bytes: MAX_CATALOG_BYTES,
            max_user_input_bytes: MAX_USER_INPUT_BYTES,
        }
    }
}

/// Input to the planner. Borrowed to avoid cloning history before selection.
#[derive(Debug, Clone)]
pub struct ContextRequest<'a> {
    pub identity: &'a StableIdentity,
    pub tools: &'a [ToolSchema],
    pub memory: Option<&'a ApprovedMemory>,
    pub active_skill: Option<&'a ActiveSkill>,
    pub catalog_excerpt: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub turns: &'a [Turn],
    pub current_request: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextError {
    InvalidBudget {
        context_tokens: usize,
        reserve_output_tokens: usize,
    },
    CurrentRequestTooLarge {
        bytes: usize,
        limit: usize,
    },
    MemoryTooLarge {
        which: &'static str,
        bytes: usize,
        limit: usize,
    },
    SkillBodyTooLarge {
        bytes: usize,
        limit: usize,
    },
    CatalogTooLarge {
        bytes: usize,
        limit: usize,
    },
    OversizedMandatoryPrefix {
        prefix_bytes: usize,
        byte_limit: usize,
        prefix_tokens: usize,
        token_limit: usize,
    },
}

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBudget {
                context_tokens,
                reserve_output_tokens,
            } => write!(
                f,
                "invalid context budget: context_tokens={context_tokens} must exceed reserve_output_tokens={reserve_output_tokens}"
            ),
            Self::CurrentRequestTooLarge { bytes, limit } => write!(
                f,
                "current request is {bytes} bytes, exceeds user input limit of {limit} bytes"
            ),
            Self::MemoryTooLarge { which, bytes, limit } => write!(
                f,
                "approved memory {which} is {bytes} bytes, exceeds cap of {limit} bytes; refusing to truncate"
            ),
            Self::SkillBodyTooLarge { bytes, limit } => write!(
                f,
                "active skill body is {bytes} bytes, exceeds cap of {limit} bytes"
            ),
            Self::CatalogTooLarge { bytes, limit } => write!(
                f,
                "skill catalog excerpt is {bytes} bytes, exceeds cap of {limit} bytes"
            ),
            Self::OversizedMandatoryPrefix {
                prefix_bytes,
                byte_limit,
                prefix_tokens,
                token_limit,
            } => write!(
                f,
                "mandatory context prefix is oversized: {prefix_bytes}/{byte_limit} bytes and {prefix_tokens}/{token_limit} tokens (identity + tool schemas + current request)"
            ),
        }
    }
}

impl std::error::Error for ContextError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledContext {
    pub identity: StableIdentity,
    pub tools: Vec<ToolSchema>,
    pub memory_md: Option<String>,
    pub user_md: Option<String>,
    pub active_skill: Option<ActiveSkill>,
    pub catalog_excerpt: Option<String>,
    pub summary: Option<String>,
    /// True when the caller-supplied summary was included in this context.
    pub summary_used: bool,
    /// Included complete turns in chronological (oldest to newest) order.
    pub turns: Vec<Turn>,
    /// Number of historical turns dropped from `turns`.
    pub omitted_turns: usize,
    pub current_request: String,
    /// Identifiers omitted from `turns` (incomplete, too large, or older).
    pub omitted_turn_ids: Vec<String>,
    /// Human-readable reasons for optional sections that were not included.
    pub omissions: Vec<String>,
    /// Conservative estimate of all included sections, including reserved
    /// output tokens.
    pub token_estimate: usize,
    pub reserved_output_tokens: usize,
    pub context_tokens: usize,
    /// Serialized byte size of the selected context (excluding reserved output).
    pub bytes: usize,
    pub byte_limit: usize,
}

impl AssembledContext {
    /// Tokens available for input (context minus output reservation).
    pub fn input_token_budget(&self) -> usize {
        self.context_tokens
            .saturating_sub(self.reserved_output_tokens)
    }

    /// Total tokens including the output reservation.
    pub fn total_token_estimate(&self) -> usize {
        self.token_estimate + self.reserved_output_tokens
    }

    /// Render the selected sections as provider-neutral chat messages without
    /// cloning history.
    pub fn to_messages(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        let mut system = self.identity.instructions.clone();
        if let Some(memory) = &self.memory_md {
            system.push_str("\n\n## Memory\n");
            system.push_str(memory);
        }
        if let Some(user) = &self.user_md {
            system.push_str("\n\n## User\n");
            system.push_str(user);
        }
        if let Some(skill) = &self.active_skill {
            system.push_str("\n\n## Skill: ");
            system.push_str(&skill.name);
            system.push('\n');
            system.push_str(&skill.body);
        }
        if let Some(catalog) = &self.catalog_excerpt {
            system.push_str("\n\n## Skill catalog\n");
            system.push_str(catalog);
        }
        if let Some(summary) = &self.summary {
            system.push_str("\n\n## Summary\n");
            system.push_str(summary);
        }
        messages.push(Message::text(Role::System, system));
        if self.omitted_turns > 0 {
            messages.push(Message::text(
                Role::System,
                format!(
                    "Context notice: {} earlier turn(s) were omitted to fit the context budget.",
                    self.omitted_turns
                ),
            ));
        }
        for turn in &self.turns {
            messages.extend(turn.messages.iter().cloned());
        }
        messages.push(Message::text(Role::User, self.current_request.clone()));
        messages
    }
}

#[derive(Debug, Default)]
pub struct ContextPlanner {
    limits: ContextLimits,
}

impl ContextPlanner {
    pub fn new(limits: ContextLimits) -> Self {
        Self { limits }
    }

    pub fn limits(&self) -> ContextLimits {
        self.limits
    }

    fn component_bytes<T: Serialize>(value: &T) -> usize {
        serde_json::to_vec(value).map(|v| v.len()).unwrap_or(0)
    }

    /// Assemble context or return a visible error. Section order is:
    /// mandatory prefix (identity, tools, current request), optional summary,
    /// memory documents, active skill, catalog excerpt, then recent complete
    /// turns from newest to oldest while the whole turn fits.
    pub fn assemble(&self, request: &ContextRequest<'_>) -> Result<AssembledContext, ContextError> {
        let limits = self.limits;
        if limits.context_tokens <= limits.reserve_output_tokens {
            return Err(ContextError::InvalidBudget {
                context_tokens: limits.context_tokens,
                reserve_output_tokens: limits.reserve_output_tokens,
            });
        }
        let input_token_limit = limits.context_tokens - limits.reserve_output_tokens;

        if request.current_request.len() > limits.max_user_input_bytes {
            return Err(ContextError::CurrentRequestTooLarge {
                bytes: request.current_request.len(),
                limit: limits.max_user_input_bytes,
            });
        }
        if let Some(memory) = request.memory {
            if memory.memory_md.len() > limits.max_memory_bytes {
                return Err(ContextError::MemoryTooLarge {
                    which: "MEMORY.md",
                    bytes: memory.memory_md.len(),
                    limit: limits.max_memory_bytes,
                });
            }
            if memory.user_md.len() > limits.max_memory_bytes {
                return Err(ContextError::MemoryTooLarge {
                    which: "USER.md",
                    bytes: memory.user_md.len(),
                    limit: limits.max_memory_bytes,
                });
            }
        }
        if let Some(skill) = request.active_skill {
            if skill.body.len() > limits.max_skill_body_bytes {
                return Err(ContextError::SkillBodyTooLarge {
                    bytes: skill.body.len(),
                    limit: limits.max_skill_body_bytes,
                });
            }
        }
        if let Some(catalog) = request.catalog_excerpt {
            if catalog.len() > limits.max_catalog_bytes {
                return Err(ContextError::CatalogTooLarge {
                    bytes: catalog.len(),
                    limit: limits.max_catalog_bytes,
                });
            }
        }

        // Mandatory prefix: identity, tool schemas, current request.
        let identity_bytes = Self::component_bytes(request.identity);
        let identity_tokens = estimate_tokens_json(request.identity);
        let mut prefix_bytes = identity_bytes;
        let mut prefix_tokens = identity_tokens;
        let tool_bytes: Vec<usize> = request
            .tools
            .iter()
            .map(|tool| {
                let bytes = Self::component_bytes(tool);
                prefix_bytes += bytes;
                prefix_tokens += estimate_tokens_json(tool);
                bytes
            })
            .collect();
        let request_bytes = Self::component_bytes(&request.current_request);
        prefix_bytes += request_bytes;
        prefix_tokens += estimate_tokens_str(request.current_request);

        if prefix_bytes > limits.max_request_bytes || prefix_tokens > input_token_limit {
            return Err(ContextError::OversizedMandatoryPrefix {
                prefix_bytes,
                byte_limit: limits.max_request_bytes,
                prefix_tokens,
                token_limit: input_token_limit,
            });
        }

        let mut remaining_bytes = limits.max_request_bytes - prefix_bytes;
        let mut remaining_tokens = input_token_limit - prefix_tokens;
        let mut omissions = Vec::new();

        let mut summary_out = None;
        if let Some(summary) = request.summary.filter(|s| !s.is_empty()) {
            let bytes = summary.len();
            let tokens = estimate_tokens_str(summary);
            if bytes <= remaining_bytes && tokens <= remaining_tokens {
                remaining_bytes -= bytes;
                remaining_tokens -= tokens;
                summary_out = Some(summary.to_string());
            } else {
                omissions.push("summary omitted: does not fit remaining budget".into());
            }
        }

        let (mut memory_md_out, mut user_md_out) = (None, None);
        if let Some(memory) = request.memory {
            if !memory.memory_md.is_empty() {
                let bytes = memory.memory_md.len();
                let tokens = estimate_tokens_str(&memory.memory_md);
                if bytes <= remaining_bytes && tokens <= remaining_tokens {
                    remaining_bytes -= bytes;
                    remaining_tokens -= tokens;
                    memory_md_out = Some(memory.memory_md.clone());
                } else {
                    omissions.push("MEMORY.md omitted: does not fit remaining budget".into());
                }
            }
            if !memory.user_md.is_empty() {
                let bytes = memory.user_md.len();
                let tokens = estimate_tokens_str(&memory.user_md);
                if bytes <= remaining_bytes && tokens <= remaining_tokens {
                    remaining_bytes -= bytes;
                    remaining_tokens -= tokens;
                    user_md_out = Some(memory.user_md.clone());
                } else {
                    omissions.push("USER.md omitted: does not fit remaining budget".into());
                }
            }
        }

        let mut active_skill_out = None;
        if let Some(skill) = request.active_skill {
            let bytes = skill.body.len() + skill.name.len();
            let tokens = estimate_tokens_str(&skill.body) + estimate_tokens_str(&skill.name);
            if bytes <= remaining_bytes && tokens <= remaining_tokens {
                remaining_bytes -= bytes;
                remaining_tokens -= tokens;
                active_skill_out = Some(skill.clone());
            } else {
                omissions.push("active skill omitted: does not fit remaining budget".into());
            }
        }

        let mut catalog_out = None;
        if let Some(catalog) = request.catalog_excerpt.filter(|s| !s.is_empty()) {
            let bytes = catalog.len();
            let tokens = estimate_tokens_str(catalog);
            if bytes <= remaining_bytes && tokens <= remaining_tokens {
                remaining_bytes -= bytes;
                remaining_tokens -= tokens;
                catalog_out = Some(catalog.to_string());
            } else {
                omissions.push("skill catalog omitted: does not fit remaining budget".into());
            }
        }

        let mut selected_rev = Vec::new();
        let mut omitted_rev = Vec::new();
        let mut stopped = false;
        for turn in request.turns.iter().rev() {
            if !turn.completed {
                omitted_rev.push(turn.id.clone());
                continue;
            }
            if stopped {
                omitted_rev.push(turn.id.clone());
                continue;
            }
            let bytes = Self::component_bytes(turn);
            let tokens = estimate_tokens_json(turn);
            if bytes <= remaining_bytes && tokens <= remaining_tokens {
                remaining_bytes -= bytes;
                remaining_tokens -= tokens;
                selected_rev.push(turn.clone());
            } else {
                // Keep the recent window contiguous: once a newer complete
                // turn does not fit, stop including older turns as well.
                stopped = true;
                omitted_rev.push(turn.id.clone());
            }
        }
        selected_rev.reverse();
        omitted_rev.reverse();
        let omitted_turns = omitted_rev.len();
        if omitted_turns > 0 {
            omissions.push(format!("{omitted_turns} turn(s) omitted from context"));
        }

        // Final accounting: prefix + all included sections + estimated
        // framing. The estimate uses conservative per-section formulas.
        let mut bytes = prefix_bytes;
        let mut tokens = prefix_tokens;
        if let Some(summary) = &summary_out {
            bytes += summary.len();
            tokens += estimate_tokens_str(summary);
        }
        if let Some(memory) = &memory_md_out {
            bytes += memory.len();
            tokens += estimate_tokens_str(memory);
        }
        if let Some(user) = &user_md_out {
            bytes += user.len();
            tokens += estimate_tokens_str(user);
        }
        if let Some(skill) = &active_skill_out {
            bytes += skill.body.len() + skill.name.len();
            tokens += estimate_tokens_str(&skill.body) + estimate_tokens_str(&skill.name);
        }
        if let Some(catalog) = &catalog_out {
            bytes += catalog.len();
            tokens += estimate_tokens_str(catalog);
        }
        for turn in &selected_rev {
            bytes += Self::component_bytes(turn);
            tokens += estimate_tokens_json(turn);
        }
        debug_assert!(bytes <= limits.max_request_bytes);
        debug_assert!(tokens <= input_token_limit);

        let tools = request.tools.to_vec();
        debug_assert_eq!(
            tools.len(),
            tool_bytes.len(),
            "tool byte accounting stays aligned"
        );

        Ok(AssembledContext {
            identity: request.identity.clone(),
            tools,
            memory_md: memory_md_out,
            user_md: user_md_out,
            active_skill: active_skill_out,
            catalog_excerpt: catalog_out,
            summary_used: summary_out.is_some(),
            summary: summary_out,
            turns: selected_rev,
            omitted_turns,
            current_request: request.current_request.to_string(),
            omitted_turn_ids: omitted_rev,
            omissions,
            token_estimate: tokens,
            reserved_output_tokens: limits.reserve_output_tokens,
            context_tokens: limits.context_tokens,
            bytes,
            byte_limit: limits.max_request_bytes,
        })
    }
}

/// Planning decision for a context window over historical turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPlan {
    /// Index of the first turn kept verbatim (`0..=turns.len()`).
    pub keep_from: usize,
    /// Number of leading turns that should be summarized (equals `keep_from`).
    pub summarize_before: usize,
    /// Index range of turns covered by the summary (`0..keep_from`).
    pub source_range: Range<usize>,
}

impl WindowPlan {
    /// Whether older turns need a summary before replaying the window.
    pub fn needs_summary(&self) -> bool {
        !self.source_range.is_empty()
    }
}

fn role_label(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn push_capped(out: &mut String, text: &str, cap: usize) {
    if out.len() >= cap {
        return;
    }
    let room = cap - out.len();
    let mut end = text.len().min(room);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&text[..end]);
}

fn truncate_bytes(s: &str, max_bytes: usize) -> &str {
    let mut end = s.len().min(max_bytes);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Deterministic, model-free summary of turns bounded to `max_bytes`.
///
/// Each turn becomes one line (`id: role: content | ...`); assistant tool
/// calls and tool result ids are retained. Content is never dropped silently:
/// a line that does not fit is truncated with an ellipsis and iteration stops.
pub fn summarize_turns(turns: &[Turn], max_bytes: usize) -> String {
    if max_bytes == 0 || turns.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for turn in turns {
        let mut line = String::new();
        push_capped(&mut line, &turn.id, max_bytes);
        push_capped(&mut line, ": ", max_bytes);
        for (i, message) in turn.messages.iter().enumerate() {
            if i > 0 {
                push_capped(&mut line, " | ", max_bytes);
            }
            push_capped(&mut line, role_label(message.role), max_bytes);
            if !message.content.is_empty() {
                push_capped(&mut line, ": ", max_bytes);
                push_capped(
                    &mut line,
                    &message.content.replace(['\n', '\r'], " "),
                    max_bytes,
                );
            }
            if !message.tool_calls.is_empty() {
                push_capped(&mut line, " tool_calls=", max_bytes);
                for (j, call) in message.tool_calls.iter().enumerate() {
                    if j > 0 {
                        push_capped(&mut line, ",", max_bytes);
                    }
                    push_capped(&mut line, &call.name, max_bytes);
                }
            }
            if message.role == Role::Tool {
                if let Some(id) = &message.tool_call_id {
                    push_capped(&mut line, " id=", max_bytes);
                    push_capped(&mut line, id, max_bytes);
                }
            }
        }
        let sep = if out.is_empty() { "" } else { "\n" };
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining <= sep.len() {
            break;
        }
        let avail = remaining - sep.len();
        if line.len() <= avail {
            out.push_str(sep);
            out.push_str(&line);
        } else if avail >= 1 {
            out.push_str(sep);
            if avail >= 4 {
                out.push_str(truncate_bytes(&line, avail - 3));
                out.push('…');
            } else {
                out.push_str(truncate_bytes(&line, avail));
            }
            break;
        } else {
            break;
        }
    }
    out
}

/// Cap for extracted pinned facts kept across compaction.
pub const MAX_PINNED_FACTS_BYTES: usize = 2048;

/// Extract bounded pinned facts from MEMORY.md. Lines starting with `PIN:`,
/// `PINNED:` or `!` are treated as pinned facts that must survive compaction.
pub fn extract_pinned_facts(memory_md: &str) -> String {
    let mut out = String::new();
    for line in memory_md.lines() {
        let trimmed = line.trim();
        let fact = if let Some(rest) = trimmed.strip_prefix("PIN:") {
            rest.trim()
        } else if let Some(rest) = trimmed.strip_prefix("PINNED:") {
            rest.trim()
        } else if let Some(rest) = trimmed.strip_prefix('!') {
            rest.trim()
        } else {
            continue;
        };
        if fact.is_empty() {
            continue;
        }
        let sep = if out.is_empty() { "" } else { "\n" };
        if out.len() + sep.len() + fact.len() > MAX_PINNED_FACTS_BYTES {
            break;
        }
        out.push_str(sep);
        out.push_str(fact);
    }
    out
}

/// Result of bounded context compaction: recent complete turns kept whole
/// (with valid tool call/result pairs), older turns summarized, and pinned
/// facts preserved verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionResult {
    pub kept_turns: Vec<Turn>,
    pub dropped_turn_ids: Vec<String>,
    pub dropped_turns: usize,
    pub summary: String,
    pub pinned_facts: String,
    /// Index range of historical turns covered by the summary.
    pub source_range: Range<usize>,
}

/// Deterministically compact historical turns for the configured budget.
///
/// Only complete turns with valid tool-call/result pairing are eligible for
/// replay; incomplete/invalid turns are dropped (never split). Recent eligible
/// turns are kept whole from newest to oldest while they fit the byte and
/// token budget. Older turns are summarized with [`summarize_turns`] and
/// pinned facts are retained at the head of the summary. Repeated compaction
/// is bounded because the kept suffix shrinks monotonically and each summary
/// is capped at `max_summary_bytes`.
pub fn compact_turns(
    limits: &ContextLimits,
    turns: &[Turn],
    pinned_facts: &str,
    max_summary_bytes: usize,
) -> CompactionResult {
    let n = turns.len();
    let input_tokens = limits
        .context_tokens
        .saturating_sub(limits.reserve_output_tokens);
    let mut bytes_left = limits.max_request_bytes;
    let mut tokens_left = input_tokens;
    let mut kept_flags = vec![false; n];
    let mut stopped = false;
    for i in (0..n).rev() {
        let turn = &turns[i];
        if !turn.completed || !turn.pairing_valid() {
            continue;
        }
        if stopped {
            continue;
        }
        let bytes = serde_json::to_vec(turn).map(|v| v.len()).unwrap_or(0);
        let tokens = estimate_tokens_json(turn);
        if bytes <= bytes_left && tokens <= tokens_left {
            bytes_left -= bytes;
            tokens_left -= tokens;
            kept_flags[i] = true;
        } else {
            stopped = true;
        }
    }
    let keep_from = kept_flags.iter().position(|kept| *kept).unwrap_or(n);
    let mut kept_turns = Vec::new();
    let mut dropped_ids = Vec::new();
    let mut to_summarize = Vec::new();
    let mut dropped_turns = 0usize;
    for (i, turn) in turns.iter().enumerate() {
        if kept_flags[i] {
            kept_turns.push(turn.clone());
        } else {
            dropped_ids.push(turn.id.clone());
            dropped_turns += 1;
            if turn.completed && turn.pairing_valid() {
                to_summarize.push(turn.clone());
            }
        }
    }
    let pinned = {
        let mut end = pinned_facts.len().min(MAX_PINNED_FACTS_BYTES);
        while end > 0 && !pinned_facts.is_char_boundary(end) {
            end -= 1;
        }
        pinned_facts[..end].to_string()
    };
    let body = summarize_turns(&to_summarize, max_summary_bytes);
    let summary = if pinned.is_empty() {
        body
    } else {
        let header = format!("Pinned facts: {}", pinned.replace(['\n', '\r'], "; "));
        let mut out = String::new();
        push_capped(&mut out, &header, max_summary_bytes);
        if out.len() < max_summary_bytes {
            push_capped(&mut out, "\n", max_summary_bytes);
            push_capped(&mut out, &body, max_summary_bytes);
        }
        out
    };
    CompactionResult {
        kept_turns,
        dropped_turn_ids: dropped_ids,
        dropped_turns,
        summary,
        pinned_facts: pinned,
        source_range: 0..keep_from,
    }
}

/// Decide how many recent complete turns fit in the context budget and which
/// leading turns therefore need summarization. Uses the same conservative
/// token and serialized-byte estimates as [`ContextPlanner`].
pub fn plan_window(limits: &ContextLimits, turns: &[Turn]) -> WindowPlan {
    let n = turns.len();
    if n == 0 {
        return WindowPlan {
            keep_from: 0,
            summarize_before: 0,
            source_range: 0..0,
        };
    }
    let input_tokens = limits
        .context_tokens
        .saturating_sub(limits.reserve_output_tokens);
    if input_tokens == 0 || limits.max_request_bytes == 0 {
        return WindowPlan {
            keep_from: n,
            summarize_before: n,
            source_range: 0..n,
        };
    }
    let mut bytes_left = limits.max_request_bytes;
    let mut tokens_left = input_tokens;
    let mut keep_from = n;
    for (i, turn) in turns.iter().enumerate().rev() {
        if !turn.completed {
            continue;
        }
        let bytes = serde_json::to_vec(turn).map(|v| v.len()).unwrap_or(0);
        let tokens = estimate_tokens_json(turn);
        if bytes <= bytes_left && tokens <= tokens_left {
            bytes_left -= bytes;
            tokens_left -= tokens;
            keep_from = i;
        } else {
            break;
        }
    }
    WindowPlan {
        keep_from,
        summarize_before: keep_from,
        source_range: 0..keep_from,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn identity() -> StableIdentity {
        StableIdentity {
            id: "owner".into(),
            instructions: "You are PicoChili.".into(),
        }
    }

    fn tool(name: &str) -> ToolSchema {
        ToolSchema {
            name: name.into(),
            description: format!("{name} tool"),
            parameters: json!({"type": "object", "properties": {"host": {"type": "string"}}}),
        }
    }

    fn turn(id: &str, text: &str, completed: bool) -> Turn {
        Turn {
            id: id.into(),
            messages: vec![Message::text(Role::User, text)],
            completed,
        }
    }

    #[test]
    fn assembles_identity_tools_memory_skills_summary_and_recent_turns() {
        let tools = vec![tool("status")];
        let memory = ApprovedMemory {
            memory_md: "lab host is pve".into(),
            user_md: "owner prefers short answers".into(),
        };
        let skill = ActiveSkill {
            name: "diagnose".into(),
            body: "Check API before power.".into(),
        };
        let turns = vec![
            turn("old", "old message", true),
            turn("incomplete", "unfinished", false),
            turn("recent", "recent message", true),
        ];
        let request = ContextRequest {
            identity: &identity(),
            tools: &tools,
            memory: Some(&memory),
            active_skill: Some(&skill),
            catalog_excerpt: Some("diagnose: diagnose host"),
            summary: Some("Earlier incident resolved."),
            turns: &turns,
            current_request: "What happened?",
        };
        let planner = ContextPlanner::new(ContextLimits::new(8192, 1024));
        let ctx = planner.assemble(&request).unwrap();
        assert_eq!(ctx.tools.len(), 1);
        assert_eq!(ctx.memory_md.as_deref(), Some("lab host is pve"));
        assert_eq!(ctx.user_md.as_deref(), Some("owner prefers short answers"));
        assert_eq!(ctx.active_skill.as_ref().unwrap().name, "diagnose");
        assert_eq!(
            ctx.catalog_excerpt.as_deref(),
            Some("diagnose: diagnose host")
        );
        assert_eq!(ctx.summary.as_deref(), Some("Earlier incident resolved."));
        assert_eq!(ctx.turns.len(), 2);
        assert_eq!(ctx.turns[0].id, "old");
        assert_eq!(ctx.turns[1].id, "recent");
        assert_eq!(ctx.omitted_turn_ids, vec!["incomplete"]);
        assert_eq!(ctx.reserved_output_tokens, 1024);
        assert!(ctx.token_estimate <= 8192 - 1024);
        assert!(ctx.total_token_estimate() <= 8192);
        assert!(ctx.bytes <= MAX_REQUEST_BYTES);
        let messages = ctx.to_messages();
        assert!(messages[0].content.contains("lab host is pve"));
        assert_eq!(messages.last().unwrap().content, "What happened?");
    }

    #[test]
    fn rejects_oversized_mandatory_prefix_visibly() {
        // Byte overflow independent of a generous token budget.
        let mut limits = ContextLimits::new(1_000_000, 1024);
        limits.max_request_bytes = 120;
        let tools = vec![tool("status")];
        let request = ContextRequest {
            identity: &identity(),
            tools: &tools,
            memory: None,
            active_skill: None,
            catalog_excerpt: None,
            summary: None,
            turns: &[],
            current_request: "What happened?",
        };
        let err = ContextPlanner::new(limits).assemble(&request).unwrap_err();
        match &err {
            ContextError::OversizedMandatoryPrefix {
                prefix_bytes,
                byte_limit,
                ..
            } => {
                assert!(*prefix_bytes > 120);
                assert_eq!(*byte_limit, 120);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(err.to_string().contains("mandatory context prefix"));

        // Token overflow independent of a generous byte budget.
        let mut limits = ContextLimits::new(512, 256);
        limits.max_request_bytes = 1_000_000;
        let request = ContextRequest {
            identity: &StableIdentity {
                id: "owner".into(),
                instructions: "x".repeat(4000),
            },
            tools: &[],
            memory: None,
            active_skill: None,
            catalog_excerpt: None,
            summary: None,
            turns: &[],
            current_request: "hi",
        };
        let err = ContextPlanner::new(limits).assemble(&request).unwrap_err();
        assert!(matches!(err, ContextError::OversizedMandatoryPrefix { .. }));
    }

    fn request<'a>(
        identity: &'a StableIdentity,
        tools: &'a [ToolSchema],
        memory: Option<&'a ApprovedMemory>,
        skill: Option<&'a ActiveSkill>,
        catalog: Option<&'a str>,
    ) -> ContextRequest<'a> {
        ContextRequest {
            identity,
            tools,
            memory,
            active_skill: skill,
            catalog_excerpt: catalog,
            summary: None,
            turns: &[],
            current_request: "hi",
        }
    }

    #[test]
    fn enforces_byte_caps_independently_of_tokens_and_never_truncates() {
        let tools = vec![tool("status")];
        let identity = identity();
        let planner = ContextPlanner::new(ContextLimits::new(1_000_000, 1024));

        let too_big_memory = ApprovedMemory {
            memory_md: "m".repeat(MAX_MEMORY_BYTES + 1),
            user_md: String::new(),
        };
        assert!(matches!(
            planner.assemble(&request(
                &identity,
                &tools,
                Some(&too_big_memory),
                None,
                None
            )),
            Err(ContextError::MemoryTooLarge { .. })
        ));
        let too_big_user = ApprovedMemory {
            memory_md: String::new(),
            user_md: "u".repeat(MAX_MEMORY_BYTES + 1),
        };
        assert!(matches!(
            planner.assemble(&request(&identity, &tools, Some(&too_big_user), None, None)),
            Err(ContextError::MemoryTooLarge { .. })
        ));
        let too_big_skill = ActiveSkill {
            name: "s".into(),
            body: "b".repeat(MAX_SKILL_BODY_BYTES + 1),
        };
        assert!(matches!(
            planner.assemble(&request(
                &identity,
                &tools,
                None,
                Some(&too_big_skill),
                None
            )),
            Err(ContextError::SkillBodyTooLarge { .. })
        ));
        let big_catalog = "c".repeat(MAX_CATALOG_BYTES + 1);
        assert!(matches!(
            planner.assemble(&request(&identity, &tools, None, None, Some(&big_catalog))),
            Err(ContextError::CatalogTooLarge { .. })
        ));

        // Exactly at cap is accepted (if budget allows).
        let at_cap = ApprovedMemory {
            memory_md: "m".repeat(MAX_MEMORY_BYTES),
            user_md: String::new(),
        };
        assert!(planner
            .assemble(&request(&identity, &tools, Some(&at_cap), None, None))
            .is_ok());
    }

    #[test]
    fn recent_complete_turn_window_respects_budget_without_splitting_turns() {
        let tools = vec![tool("status")];
        let turns: Vec<Turn> = (0..10)
            .map(|i| turn(&format!("t{i}"), &"word ".repeat(200), true))
            .collect();
        let request = ContextRequest {
            identity: &identity(),
            tools: &tools,
            memory: None,
            active_skill: None,
            catalog_excerpt: None,
            summary: None,
            turns: &turns,
            current_request: "now",
        };
        // Large enough for a few turns but not all ten.
        let planner = ContextPlanner::new(ContextLimits::new(2500, 500));
        let ctx = planner.assemble(&request).unwrap();
        assert!(!ctx.turns.is_empty());
        assert!(ctx.turns.len() < turns.len());
        // Newest selected turn must be the most recent complete turn.
        assert_eq!(ctx.turns.last().unwrap().id, "t9");
        // Selection is a contiguous recent suffix.
        let first_index: usize = ctx.turns[0].id[1..].parse().unwrap();
        assert_eq!(first_index + ctx.turns.len(), 10);
        assert_eq!(ctx.omitted_turn_ids.len(), first_index);
        assert!(ctx.token_estimate <= 2500 - 500);
        assert!(ctx.total_token_estimate() <= 2500);

        // Every selected turn remains whole.
        for selected in &ctx.turns {
            assert!(selected.completed);
            assert_eq!(selected.messages.len(), 1);
        }
    }

    #[test]
    fn rejects_invalid_budget_and_oversized_current_request() {
        let tools = Vec::new();
        let request = ContextRequest {
            identity: &identity(),
            tools: &tools,
            memory: None,
            active_skill: None,
            catalog_excerpt: None,
            summary: None,
            turns: &[],
            current_request: "hi",
        };
        assert!(matches!(
            ContextPlanner::new(ContextLimits::new(1024, 1024)).assemble(&request),
            Err(ContextError::InvalidBudget { .. })
        ));
        let big = "x".repeat(MAX_USER_INPUT_BYTES + 1);
        let request = ContextRequest {
            current_request: &big,
            ..request
        };
        assert!(matches!(
            ContextPlanner::new(ContextLimits::new(8192, 1024)).assemble(&request),
            Err(ContextError::CurrentRequestTooLarge { .. })
        ));
    }

    #[test]
    fn token_estimator_is_conservative_and_documented() {
        let sample = "a".repeat(3000);
        assert!(estimate_tokens_str(&sample) >= 1000);
        assert_eq!(estimate_tokens_str(""), 4);
        assert!(estimate_tokens_str(&"é".repeat(1000)) >= "é".repeat(1000).len().div_ceil(3));
    }

    #[test]
    fn summary_used_and_omission_notice_when_turns_dropped() {
        let turns: Vec<Turn> = (0..10)
            .map(|i| turn(&format!("t{i}"), &"word ".repeat(100), true))
            .collect();
        let request = ContextRequest {
            identity: &identity(),
            tools: &[],
            memory: None,
            active_skill: None,
            catalog_excerpt: None,
            summary: Some("Earlier turns covered the incident."),
            turns: &turns,
            current_request: "now",
        };
        let ctx = ContextPlanner::new(ContextLimits::new(2500, 500))
            .assemble(&request)
            .unwrap();
        assert!(ctx.summary_used);
        assert_eq!(
            ctx.summary.as_deref(),
            Some("Earlier turns covered the incident.")
        );
        assert!(ctx.omitted_turns > 0);
        assert_eq!(ctx.omitted_turns, ctx.omitted_turn_ids.len());
        assert_eq!(ctx.turns.len() + ctx.omitted_turns, turns.len());
        assert!(ctx
            .omissions
            .iter()
            .any(|o| o.contains("turn(s) omitted from context")));

        let messages = ctx.to_messages();
        let notice = messages
            .iter()
            .find(|m| m.content.contains("earlier turn(s) were omitted"))
            .expect("visible omission notice");
        assert_eq!(notice.role, Role::System);
        assert!(notice
            .content
            .contains(&format!("{} earlier turn(s)", ctx.omitted_turns)));
        assert!(messages
            .first()
            .unwrap()
            .content
            .contains("Earlier turns covered the incident."));
    }

    #[test]
    fn summary_over_budget_is_omitted_visibly_with_flag_false() {
        let big_summary = "s".repeat(4000);
        let request = ContextRequest {
            identity: &identity(),
            tools: &[],
            memory: None,
            active_skill: None,
            catalog_excerpt: None,
            summary: Some(&big_summary),
            turns: &[],
            current_request: "hi",
        };
        let ctx = ContextPlanner::new(ContextLimits::new(800, 400))
            .assemble(&request)
            .unwrap();
        assert!(!ctx.summary_used);
        assert!(ctx.summary.is_none());
        assert!(ctx.omissions.iter().any(|o| o.contains("summary omitted")));
        let messages = ctx.to_messages();
        assert!(!messages[0].content.contains("## Summary"));
    }

    #[test]
    fn assistant_tool_calls_and_tool_results_round_trip() {
        let assistant = Message::assistant_tool_calls(
            "",
            vec![ToolCall::new("call_1", "status", "{\"verbose\":true}")],
        );
        let json = serde_json::to_value(&assistant).unwrap();
        assert_eq!(json["role"], "assistant");
        assert_eq!(json["tool_calls"][0]["id"], "call_1");
        assert_eq!(json["tool_calls"][0]["name"], "status");
        assert_eq!(json["tool_calls"][0]["arguments"], "{\"verbose\":true}");
        let decoded: Message = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, assistant);

        let result = Message::tool_result("call_1", "ok");
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["role"], "tool");
        assert_eq!(json["tool_call_id"], "call_1");
        assert_eq!(json["content"], "ok");
        let decoded: Message = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, result);
    }

    #[test]
    fn tool_result_replay_preserves_complete_pairing() {
        let tool_turn = Turn {
            id: "t-tools".into(),
            messages: vec![
                Message::text(Role::User, "check host"),
                Message::assistant_tool_calls(
                    "checking",
                    vec![
                        ToolCall::new("call_a", "status", "{}"),
                        ToolCall::new("call_b", "list_dir", "{\"path\":\"/\"}"),
                    ],
                ),
                Message::tool_result("call_a", "running"),
                Message::tool_result("call_b", "/etc\n/root"),
                Message::text(Role::Assistant, "all green"),
            ],
            completed: true,
        };
        assert!(tool_turn.pairing_valid());

        let round_trip: Turn =
            serde_json::from_str(&serde_json::to_string(&tool_turn).unwrap()).unwrap();
        assert_eq!(round_trip, tool_turn);

        let request = ContextRequest {
            identity: &identity(),
            tools: &[],
            memory: None,
            active_skill: None,
            catalog_excerpt: None,
            summary: None,
            turns: std::slice::from_ref(&tool_turn),
            current_request: "continue",
        };
        let ctx = ContextPlanner::new(ContextLimits::new(8192, 1024))
            .assemble(&request)
            .unwrap();
        assert_eq!(ctx.turns.len(), 1);
        assert_eq!(ctx.omitted_turns, 0);
        assert!(ctx.turns[0].pairing_valid());

        let messages = ctx.to_messages();
        let assistant = messages
            .iter()
            .find(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
            .expect("assistant tool call message replayed");
        assert_eq!(assistant.tool_calls.len(), 2);
        assert_eq!(assistant.tool_calls[0].id, "call_a");
        assert_eq!(assistant.tool_calls[1].name, "list_dir");
        let tools: Vec<&Message> = messages.iter().filter(|m| m.role == Role::Tool).collect();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].tool_call_id.as_deref(), Some("call_a"));
        assert_eq!(tools[0].content, "running");
        assert_eq!(tools[1].tool_call_id.as_deref(), Some("call_b"));
        assert_eq!(tools[1].content, "/etc\n/root");
        assert_eq!(messages.last().unwrap().content, "continue");
    }

    #[test]
    fn invalid_tool_pairing_is_rejected() {
        let orphan = Turn {
            id: "orphan".into(),
            messages: vec![Message::tool_result("missing", "x")],
            completed: true,
        };
        assert!(!orphan.pairing_valid());

        let duplicate = Turn {
            id: "dup".into(),
            messages: vec![
                Message::assistant_tool_calls("", vec![ToolCall::new("c1", "status", "{}")]),
                Message::tool_result("c1", "a"),
                Message::tool_result("c1", "b"),
            ],
            completed: true,
        };
        assert!(!duplicate.pairing_valid());

        let missing = Turn {
            id: "missing".into(),
            messages: vec![Message::assistant_tool_calls(
                "",
                vec![ToolCall::new("c1", "status", "{}")],
            )],
            completed: true,
        };
        assert!(!missing.pairing_valid());
    }

    #[test]
    fn summarize_turns_is_deterministic_and_bounded() {
        let turns = vec![
            turn("t0", "hello world", true),
            Turn {
                id: "t1".into(),
                messages: vec![
                    Message::text(Role::User, "run status"),
                    Message::assistant_tool_calls("", vec![ToolCall::new("c1", "status", "{}")]),
                    Message::tool_result("c1", "running"),
                    Message::text(Role::Assistant, "it is running"),
                ],
                completed: true,
            },
        ];
        let full = summarize_turns(&turns, 1024);
        assert_eq!(full, summarize_turns(&turns, 1024));
        assert!(full.len() <= 1024);
        assert!(full.contains("t0: user: hello world"));
        assert!(full.contains("tool_calls=status"));
        assert!(full.contains("id=c1"));
        assert!(full.contains("it is running"));

        for cap in [1usize, 4, 7, 20, 64, 128] {
            let bounded = summarize_turns(&turns, cap);
            assert!(bounded.len() <= cap, "cap {cap} got {}", bounded.len());
            assert_eq!(bounded, summarize_turns(&turns, cap));
        }
        let tiny = summarize_turns(&turns, 7);
        assert_eq!(tiny.len(), 7);
        assert!(summarize_turns(&turns, 30).ends_with('…'));

        // Multi-byte content never splits a UTF-8 code point.
        let unicode = vec![turn("u0", &"é漢😀".repeat(40), true)];
        for cap in [5usize, 9, 13, 40, 80] {
            let s = summarize_turns(&unicode, cap);
            assert!(s.len() <= cap);
            assert!(std::str::from_utf8(s.as_bytes()).is_ok());
        }
        assert_eq!(summarize_turns(&[], 128), "");
        assert_eq!(summarize_turns(&turns, 0), "");
    }

    #[test]
    fn plan_window_keeps_all_when_budget_allows() {
        let turns: Vec<Turn> = (0..3)
            .map(|i| turn(&format!("t{i}"), "small", true))
            .collect();
        let plan = plan_window(&ContextLimits::new(8192, 1024), &turns);
        assert_eq!(plan.keep_from, 0);
        assert_eq!(plan.summarize_before, 0);
        assert_eq!(plan.source_range, 0..0);
        assert!(!plan.needs_summary());

        let empty = plan_window(&ContextLimits::default(), &[]);
        assert_eq!(empty.keep_from, 0);
        assert_eq!(empty.summarize_before, 0);
        assert_eq!(empty.source_range, 0..0);
    }

    #[test]
    fn plan_window_drops_old_turns_for_summary() {
        let turns: Vec<Turn> = (0..10)
            .map(|i| turn(&format!("t{i}"), &"word ".repeat(100), true))
            .collect();
        let plan = plan_window(&ContextLimits::new(1200, 500), &turns);
        assert!(plan.keep_from > 0 && plan.keep_from < turns.len());
        assert_eq!(plan.summarize_before, plan.keep_from);
        assert_eq!(plan.source_range, 0..plan.keep_from);
        assert!(plan.needs_summary());
        let kept = &turns[plan.keep_from..];
        assert_eq!(kept.last().unwrap().id, "t9");
        assert_eq!(kept.len(), turns.len() - plan.summarize_before);
    }

    #[test]
    fn compact_turns_preserves_tool_pairs_and_pinned_facts() {
        let limits = ContextLimits::new(1400, 300);
        let mut turns: Vec<Turn> = (0..6)
            .map(|i| Turn {
                id: format!("t{i}"),
                messages: vec![
                    Message::text(Role::User, format!("query {i} {}", "x".repeat(80))),
                    Message::assistant_tool_calls(
                        "",
                        vec![ToolCall::new(format!("c{i}"), "status", "{}")],
                    ),
                    Message::tool_result(format!("c{i}"), format!("result {i} {}", "y".repeat(80))),
                    Message::text(Role::Assistant, format!("answer {i}")),
                ],
                completed: true,
            })
            .collect();
        // An incomplete turn must never be kept or split into the replay.
        turns.push(Turn {
            id: "incomplete".into(),
            messages: vec![Message::text(Role::User, "pending")],
            completed: false,
        });
        let pinned = extract_pinned_facts("fact\nPIN: lab host is pve\n! never reboot\n");
        assert_eq!(pinned, "lab host is pve\nnever reboot");
        let result = compact_turns(&limits, &turns, &pinned, 512);
        assert!(!result.kept_turns.is_empty());
        assert!(result.kept_turns.len() < turns.len());
        assert!(result.dropped_turns > 0);
        assert!(result.dropped_turn_ids.iter().any(|id| id == "incomplete"));
        assert!(result.pinned_facts.contains("lab host is pve"));
        assert!(result
            .summary
            .contains("Pinned facts: lab host is pve; never reboot"));
        assert!(result.summary.len() <= 512);
        // Kept turns keep complete tool call/result pairs intact.
        for kept in &result.kept_turns {
            assert!(kept.completed);
            assert!(kept.pairing_valid());
            assert_eq!(kept.messages.len(), 4);
            assert_eq!(kept.messages[1].tool_calls.len(), 1);
            assert_eq!(
                kept.messages[2].tool_call_id.as_deref(),
                Some(kept.messages[1].tool_calls[0].id.as_str())
            );
        }
        // The newest complete turn is always retained when budget allows.
        assert_eq!(result.kept_turns.last().unwrap().id, "t5");
        // Repeated compaction stays bounded and deterministic.
        let again = compact_turns(&limits, &turns, &pinned, 512);
        assert_eq!(result, again);
        let shrunk = compact_turns(&limits, &result.kept_turns, &pinned, 512);
        assert!(shrunk.kept_turns.len() <= result.kept_turns.len());
        assert!(shrunk.summary.len() <= 512);
        // Invalid pairing is dropped rather than replayed.
        let invalid = vec![Turn {
            id: "bad".into(),
            messages: vec![Message::tool_result("missing", "orphan")],
            completed: true,
        }];
        let compacted = compact_turns(&limits, &invalid, "", 256);
        assert!(compacted.kept_turns.is_empty());
        assert_eq!(compacted.dropped_turn_ids, vec!["bad".to_string()]);
    }

    #[test]
    fn compact_turns_keeps_all_when_budget_allows() {
        let turns: Vec<Turn> = (0..2)
            .map(|i| turn(&format!("t{i}"), "small", true))
            .collect();
        let result = compact_turns(&ContextLimits::default(), &turns, "", 256);
        assert_eq!(result.kept_turns.len(), 2);
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.source_range, 0..0);
        assert!(result.summary.is_empty());
    }

    #[test]
    fn plan_window_with_no_input_budget_summarizes_everything() {
        let turns: Vec<Turn> = (0..4).map(|i| turn(&format!("t{i}"), "x", true)).collect();
        let zero_tokens = plan_window(&ContextLimits::new(256, 256), &turns);
        assert_eq!(zero_tokens.keep_from, turns.len());
        assert_eq!(zero_tokens.summarize_before, turns.len());
        assert_eq!(zero_tokens.source_range, 0..turns.len());
        assert!(zero_tokens.needs_summary());

        let mut zero_bytes = ContextLimits::new(8192, 1024);
        zero_bytes.max_request_bytes = 0;
        let plan = plan_window(&zero_bytes, &turns);
        assert_eq!(plan.keep_from, turns.len());
        assert_eq!(plan.source_range, 0..turns.len());
    }
}
