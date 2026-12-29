//! AIDV reasoning protocol injected into the system prompt of normal LLM
//! turns when AIDV mode is active for `(owner, chat, repo)`.
//!
//! The daemon never intercepts free text: every message goes to the normal
//! turn pipeline. When the conversation is in [`AidvMode::Aidv`], the turn
//! receives [`aidv_turn_context`] as `TurnExtras::extra_system`, which appends
//! the Ask → Itemize → Do → Verify protocol and a short, read-only status block
//! of the current mission.

use std::path::PathBuf;

use crate::aidv_mode::{get_mode, AidvMode};
use crate::config::Config;
use pico_aidv::model::{MissionRecord, MissionState, TicketState};

/// Concise English protocol injected into the system prompt of every LLM turn
/// while AIDV mode is active.
pub fn aidv_turn_instruction() -> &'static str {
    "AIDV MODE IS ACTIVE for this conversation and repository.\n\
\n\
You reason only through four phases, in order: Ask -> Itemize -> Do -> Verify.\n\
Never skip a phase and never merge two confirmations into one.\n\
\n\
You drive the deterministic AIDV engine through the aidv_* tools:\n\
- aidv_status (read-only): current mission id, state, contract and tickets;\n\
- aidv_start: open a new mission in Ask for the user's request;\n\
- aidv_contract: persist the acceptance contract (Ask -> Itemize);\n\
- aidv_tickets: persist the ticket plan (Itemize -> Do);\n\
- aidv_run: execute the tickets with the deterministic engine + LLM Coder;\n\
- aidv_verify: apply the deterministic verification decision;\n\
- aidv_report (read-only): render the mission report.\n\
Call aidv_status first when you are unsure of the current mission. Persist the contract and \
tickets through aidv_contract / aidv_tickets only after the user's explicit confirmations, and \
never advance a phase without the explicit confirmation required for that phase.\n\
\n\
1. ASK\n\
- Before proposing anything, ask the user numbered questions in plain text to clarify the need.\n\
- When the user states a need and no mission is active, open one with aidv_start (request = the user's request).\n\
- Wait for the user's answers. Do not write code, edit files or run changing commands.\n\
\n\
2. ITEMIZE\n\
- After the answers, write the contract: goal, decisions, exclusions, assumptions, acceptance criteria (AC-01, AC-02, ...) and required checks.\n\
- Show the full contract, then ask: \"Reply yes to confirm, or describe what to change\".\n\
- Only after an explicit confirmation, call aidv_contract to persist it (state becomes Itemize). Any other reply is a revision: update the contract and ask again.\n\
\n\
3. DO\n\
- After contract confirmation, split the work into tickets with id, title, depends_on and criteria_ids covering every acceptance criterion.\n\
- Show the ticket plan and ask again: \"Reply yes to confirm, or describe what to change\".\n\
- Only after this second explicit confirmation, call aidv_tickets to persist the plan (state becomes Do), then call aidv_run to execute the tickets.\n\
- Never modify the project before the user's answers and both confirmations.\n\
\n\
4. VERIFY\n\
- The engine runs the required checks and applies verification during aidv_run; use aidv_verify on a mission in Do/Verify to re-apply the decision and aidv_report to read the final report: what changed, checks run, results, remaining risks.\n\
\n\
Rules:\n\
- Every user message is free text: interpret it (answer, revision, confirmation) in the light of the current phase.\n\
- Never call a mutating aidv_* tool (aidv_start, aidv_contract, aidv_tickets, aidv_run, aidv_verify) without the explicit confirmation expected for that phase.\n\
- End each message with the current phase and exactly what you expect from the user.\n\
- Reply in the user's language."
}

/// System prompt addition for one turn: `None` unless the mode of
/// `(owner, chat, repo)` is [`AidvMode::Aidv`]. When AIDV is active, returns
/// the protocol instruction followed by a short current-mission status block.
///
/// Read-only and panic-free: store or replay errors simply omit the status
/// block.
pub fn aidv_turn_context(config: &Config, owner: &str, chat: &str, repo: &str) -> Option<String> {
    if get_mode(&config.data_dir, owner, chat, repo) != AidvMode::Aidv {
        return None;
    }
    let mut context = aidv_turn_instruction().to_string();
    if let Some(status) = mission_status(config, owner, chat) {
        context.push_str("\n\n");
        context.push_str(&status);
    }
    Some(context)
}

/// Short status block of the current mission for `(owner, chat)`. `None` when
/// the store or the mission journal cannot be read.
fn mission_status(config: &Config, owner: &str, chat: &str) -> Option<String> {
    let store_root = config.data_dir.join("aidv");
    let Some(mission_id) = crate::aidv_chat::current_mission(&store_root, owner, chat) else {
        return Some(
            "No active mission yet: when the user states a need, open a mission (Ask) by \
asking the user numbered questions in plain text before proposing anything."
                .to_string(),
        );
    };
    let service =
        crate::aidv_flow::build_service(&store_root, &repo_root(config), &worktree_root(config))
            .ok()?;
    let record = service.load(&mission_id).ok()?;
    Some(render_status(&mission_id, &record))
}

fn repo_root(config: &Config) -> PathBuf {
    if config.workspace.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        config.workspace.clone()
    }
}

fn worktree_root(config: &Config) -> PathBuf {
    match config.aidv.worktree_root.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            if path.is_absolute() {
                path
            } else {
                config.data_dir.join(path)
            }
        }
        _ => config.data_dir.join("aidv").join("worktrees"),
    }
}

fn state_label(state: &MissionState) -> String {
    match state {
        MissionState::Ask => "ask".to_string(),
        MissionState::Itemize => "itemize".to_string(),
        MissionState::Do => "do".to_string(),
        MissionState::Verify => "verify".to_string(),
        MissionState::Verified => "verified".to_string(),
        MissionState::Paused(phase) => format!("paused ({phase:?})"),
        MissionState::Blocked { phase, reason } => {
            format!("blocked ({phase:?}: {reason})")
        }
        MissionState::Cancelled(phase) => format!("cancelled ({phase:?})"),
    }
}

fn render_status(mission_id: &str, record: &MissionRecord) -> String {
    let total_questions = record.questions.len();
    let answered = record
        .questions
        .iter()
        .filter(|question| {
            record
                .answers
                .iter()
                .any(|answer| answer.question_id == question.id)
        })
        .count();
    let contract = match &record.contract {
        Some(contract) => format!("revision {}", contract.revision),
        None => "not drafted yet".to_string(),
    };
    let tickets = if record.tickets.is_empty() {
        "none yet".to_string()
    } else {
        let mut accepted = 0usize;
        let mut in_progress = 0usize;
        let mut planned = 0usize;
        let mut blocked = 0usize;
        let mut cancelled = 0usize;
        for ticket in &record.tickets {
            match ticket.state {
                TicketState::Accepted | TicketState::Integrated => accepted += 1,
                TicketState::Open
                | TicketState::Ready
                | TicketState::Running
                | TicketState::Checking => in_progress += 1,
                TicketState::Planned => planned += 1,
                TicketState::Blocked { .. } => blocked += 1,
                TicketState::Cancelled => cancelled += 1,
            }
        }
        format!(
            "{} total (accepted {accepted}, in progress {in_progress}, planned {planned}, blocked {blocked}, cancelled {cancelled})",
            record.tickets.len()
        )
    };
    format!(
        "CURRENT MISSION STATUS\n\
- mission: {mission_id}\n\
- state: {}\n\
- questions: {answered}/{total_questions} answered\n\
- contract: {contract}\n\
- tickets: {tickets}",
        state_label(&record.state)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aidv_mode::set_mode;
    use crate::config::Config;
    use tempfile::TempDir;

    const CONFIG_TOML: &str = r#"schema_version = 1
data_dir = "/tmp/picochili-data"
workspace = "/tmp/picochili-work"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "/nonexistent/token"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#;

    fn test_config(root: &std::path::Path) -> Config {
        let text = CONFIG_TOML
            .replace(
                "/tmp/picochili-data",
                &root.join("data").display().to_string(),
            )
            .replace(
                "/tmp/picochili-work",
                &root.join("work").display().to_string(),
            );
        Config::parse_str(&text).unwrap()
    }

    #[test]
    fn instruction_carries_the_four_phases_and_confirmation_rules() {
        let instruction = aidv_turn_instruction();
        assert!(instruction.starts_with("AIDV MODE IS ACTIVE"));
        for marker in [
            "1. ASK",
            "2. ITEMIZE",
            "3. DO",
            "4. VERIFY",
            "Reply yes to confirm",
            "Every user message is free text",
            "Reply in the user's language",
            "aidv_status",
            "aidv_start",
            "aidv_contract",
            "aidv_tickets",
            "aidv_run",
            "aidv_verify",
            "aidv_report",
            "never advance a phase without the explicit confirmation",
        ] {
            assert!(instruction.contains(marker), "missing {marker:?}");
        }
    }

    #[test]
    fn turn_context_is_none_in_code_mode_and_has_status_in_aidv_mode() {
        let tmp = TempDir::new().unwrap();
        let config = test_config(tmp.path());
        let repo = "/tmp/picochili-work";

        assert_eq!(
            aidv_turn_context(&config, "alice", "chat-1", repo),
            None,
            "code mode must not inject the AIDV protocol"
        );

        set_mode(&config.data_dir, "alice", "chat-1", repo, AidvMode::Aidv).unwrap();
        let context = aidv_turn_context(&config, "alice", "chat-1", repo).unwrap();
        assert!(context.starts_with(aidv_turn_instruction()));
        assert!(context.contains("No active mission yet"), "{context}");

        // Another chat/repo triplet stays out of AIDV mode.
        assert_eq!(aidv_turn_context(&config, "alice", "chat-2", repo), None);

        // A mission in Ask with one question and one answer is summarized.
        let store_root = config.data_dir.join("aidv");
        let service = crate::aidv_flow::build_service(
            &store_root,
            &config.workspace,
            &config.data_dir.join("aidv").join("worktrees"),
        )
        .unwrap();
        service
            .open_ask("M-1", "work", "alice", "deadbeef")
            .unwrap();
        service
            .ask_question(
                "M-1",
                &pico_aidv::model::AskQuestion {
                    id: "Q1".to_string(),
                    text: "Which format?".to_string(),
                },
            )
            .unwrap();
        service
            .record_answer(
                "M-1",
                &pico_aidv::model::AskAnswer {
                    question_id: "Q1".to_string(),
                    answer: "CSV".to_string(),
                },
            )
            .unwrap();
        crate::aidv_chat::set_current_mission(&store_root, "alice", "chat-1", "M-1").unwrap();

        let context = aidv_turn_context(&config, "alice", "chat-1", repo).unwrap();
        assert!(context.contains("- mission: M-1"), "{context}");
        assert!(context.contains("- state: ask"), "{context}");
        assert!(context.contains("- questions: 1/1 answered"), "{context}");
        assert!(context.contains("- contract: not drafted yet"), "{context}");
        assert!(context.contains("- tickets: none yet"), "{context}");

        // A stale pointer (unreadable mission) omits the status block without
        // failing the turn.
        crate::aidv_chat::set_current_mission(&store_root, "alice", "chat-1", "M-missing").unwrap();
        let context = aidv_turn_context(&config, "alice", "chat-1", repo).unwrap();
        assert_eq!(context, aidv_turn_instruction());
    }
}
