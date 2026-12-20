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
use std::fmt;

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
    (bytes + CONSERVATIVE_BYTES_PER_TOKEN - 1) / CONSERVATIVE_BYTES_PER_TOKEN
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl Message {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_call_id: None,
            tool_name: None,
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
    /// Included complete turns in chronological (oldest to newest) order.
    pub turns: Vec<Turn>,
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
            summary: summary_out,
            turns: selected_rev,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn identity() -> StableIdentity {
        StableIdentity {
            id: "owner".into(),
            instructions: "You are PicoHermes.".into(),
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
        assert_eq!(ctx.total_token_estimate() <= 2500, true);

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
        assert!(estimate_tokens_str(&"é".repeat(1000)) >= ("é".repeat(1000).len() + 2) / 3);
    }
}
