//! LLM drafting protocol: **deterministic** prompts and parsers.
//!
//! This module makes no network call: it builds the prompt texts to send to
//! the model and transforms the model's text response (JSON, tolerant to
//! ```json ...``` blocks) into validated engine types (`AskQuestion`,
//! `Contract`, `Ticket`). Final validation is always the engine's
//! (`contract::validate_contract`, `graph::validate_graph`).

use std::fmt;

use pico_aidv::contract::new_contract;
use pico_aidv::graph::validate_graph;
use pico_aidv::model::{
    AskAnswer, AskQuestion, Contract, Criterion, Decision, RequiredCheck, Ticket, TicketState,
};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftError {
    /// Empty or blank response.
    EmptyResponse,
    /// The text contains no usable JSON.
    InvalidJson(String),
    /// Valid JSON but shape/expectations not met (missing field, wrong type...).
    Schema(String),
    /// Shape OK but rejected by engine validation.
    Validation(String),
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DraftError::EmptyResponse => write!(f, "empty response"),
            DraftError::InvalidJson(d) => write!(f, "invalid JSON: {d}"),
            DraftError::Schema(d) => write!(f, "invalid schema: {d}"),
            DraftError::Validation(d) => write!(f, "validation rejected: {d}"),
        }
    }
}
impl std::error::Error for DraftError {}

/// Context of a feature request provided to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftContext {
    pub mission_id: String,
    pub repo: String,
    /// Raw user request.
    pub request: String,
    /// Repository summary (tree, README, languages...) built by the caller.
    pub repo_summary: String,
}

const ASK_SCHEMA: &str = r#"{"questions":[{"id":"Q1","text":"..."}]}"#;

const CONTRACT_SCHEMA: &str = r#"{"goal":"...","decisions":[{"id":"D1","text":"..."}],"exclusions":["..."],"assumptions":["..."],"criteria":[{"id":"AC-01","text":"..."}],"required_checks":[{"id":"tests","description":"...","command":"cargo test"}]}"#;

const TICKETS_SCHEMA: &str =
    r#"{"tickets":[{"id":"T1","title":"...","depends_on":[],"criteria_ids":["AC-01"]}]}"#;

/// Extracts the content of a fenced ``` ... ``` block (the first fence opens,
/// the last closes; an eventual `json` label is ignored).
fn fenced_block(text: &str) -> Option<String> {
    let first = text.find("```")?;
    let after = &text[first + 3..];
    let body_start = match after.find('\n') {
        Some(nl) => &after[nl + 1..],
        None => return None,
    };
    let end = body_start.rfind("```")?;
    let block = body_start[..end].trim();
    if block.is_empty() {
        None
    } else {
        Some(block.to_string())
    }
}

/// Cleans a model response and returns the first usable JSON value.
///
/// Order: eventual fenced ``` block, raw text, then substring from the first
/// `{` to the last `}`. Empty/blank → `EmptyResponse`; no valid JSON →
/// `InvalidJson`.
fn extract_json(response: &str) -> Result<Value, DraftError> {
    if response.trim().is_empty() {
        return Err(DraftError::EmptyResponse);
    }
    let trimmed = response.trim();
    let mut candidates: Vec<String> = Vec::new();
    if let Some(block) = fenced_block(trimmed) {
        candidates.push(block);
    }
    candidates.push(trimmed.to_string());
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            candidates.push(trimmed[start..=end].to_string());
        }
    }

    let mut last_error = String::new();
    for candidate in &candidates {
        match serde_json::from_str::<Value>(candidate.trim()) {
            Ok(value) => return Ok(value),
            Err(error) => last_error = error.to_string(),
        }
    }
    Err(DraftError::InvalidJson(last_error))
}

/// Fields present in a root object; requires the root to be an object.
fn root_object(root: &Value) -> Result<&serde_json::Map<String, Value>, DraftError> {
    root.as_object()
        .ok_or_else(|| DraftError::Schema("a JSON root object is expected".to_string()))
}

/// Extracts a non-empty string field (after trim).
fn required_string(value: &Value, field: &str) -> Result<String, DraftError> {
    match value.get(field) {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(DraftError::Schema(format!("field \"{field}\" is empty")))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Some(_) => Err(DraftError::Schema(format!(
            "field \"{field}\" must be a string"
        ))),
        None => Err(DraftError::Schema(format!("missing field \"{field}\""))),
    }
}

/// Optional string array (absent or null → empty).
fn optional_string_array(value: &Value, field: &str) -> Result<Vec<String>, DraftError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => Ok(text.trim().to_string()),
                _ => Err(DraftError::Schema(format!(
                    "\"{field}\" must be an array of strings"
                ))),
            })
            .collect(),
        Some(_) => Err(DraftError::Schema(format!(
            "\"{field}\" must be an array"
        ))),
    }
}

/// Required array of objects (the key must exist and contain objects).
fn required_object_items<'a>(
    root: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<Vec<&'a Value>, DraftError> {
    match root.get(field) {
        Some(Value::Array(items)) => {
            for item in items {
                if !item.is_object() {
                    return Err(DraftError::Schema(format!(
                        "\"{field}\" must be an array of objects"
                    )));
                }
            }
            Ok(items.iter().collect())
        }
        Some(_) => Err(DraftError::Schema(format!(
            "\"{field}\" must be an array"
        ))),
        None => Err(DraftError::Schema(format!("missing field \"{field}\" "))),
    }
}

/// Optional array of objects (absent or null → empty).
fn optional_object_items<'a>(
    root: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<Vec<&'a Value>, DraftError> {
    match root.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            for item in items {
                if !item.is_object() {
                    return Err(DraftError::Schema(format!(
                        "\"{field}\" must be an array of objects"
                    )));
                }
            }
            Ok(items.iter().collect())
        }
        Some(_) => Err(DraftError::Schema(format!(
            "\"{field}\" must be an array"
        ))),
    }
}

/// "Ask" prompt: ask the model for 1 to 5 questions whose answers
/// change the behavior. Expected response (strict JSON, nothing else):
/// `{"questions":[{"id":"Q1","text":"..."}]}`.
pub fn ask_questions_prompt(ctx: &DraftContext) -> String {
    format!(
        "You are the Ask agent of the AIDV protocol. Your task: clarify the request before writing the contract.\n\
         \n\
         Mission: {mission_id}\n\
         Repository: {repo}\n\
         \n\
         User request:\n{request}\n\
         \n\
         Repository summary:\n{repo_summary}\n\
         \n\
         Ask between 1 and 5 questions (maximum 5) whose answers really change the expected behavior \
         (scope, output format, constraints, API choices...). You may include a recommendation in the question \
         text. Do not ask a question whose answer is already obvious, and never use the same \
         identifier twice.\n\
         \n\
         Respond ONLY with a strict JSON object, no surrounding text or code block, in the exact format:\n\
         {schema}\n",
        mission_id = ctx.mission_id,
        repo = ctx.repo,
        request = ctx.request,
        repo_summary = ctx.repo_summary,
        schema = ASK_SCHEMA,
    )
}

/// Parses the Ask response. Tolerates a ```json ...``` block. Requires 1..=8
/// questions, unique non-empty ids, non-empty texts. Returns the `AskQuestion`s
/// in response order. Error mapping: empty → `EmptyResponse`, no JSON →
/// `InvalidJson`, incorrect shape → `Schema` (empty values/duplicate id
/// included).
pub fn parse_questions(response: &str) -> Result<Vec<AskQuestion>, DraftError> {
    let root = extract_json(response)?;
    let object = root_object(&root)?;
    let items = required_object_items(object, "questions")?;
    if items.is_empty() || items.len() > 8 {
        return Err(DraftError::Schema(format!(
            "1 to 8 questions expected, found {}",
            items.len()
        )));
    }

    let mut questions: Vec<AskQuestion> = Vec::with_capacity(items.len());
    let mut seen_ids: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let id = required_string(item, "id")?;
        let text = required_string(item, "text")?;
        if seen_ids.contains(&id) {
            return Err(DraftError::Schema(format!(
                "duplicate question identifier: {id}"
            )));
        }
        seen_ids.push(id.clone());
        questions.push(AskQuestion { id, text });
    }
    Ok(questions)
}

/// "contract" prompt: from the request, questions and user answers, produce
/// the JSON contract. Expected response:
/// `{"goal":"...","decisions":[{"id":"D1","text":"..."}],"exclusions":["..."],
/// "assumptions":["..."],"criteria":[{"id":"AC-01","text":"..."}],
/// "required_checks":[{"id":"tests","description":"...","command":"cargo test"}]}`
/// (`command` optional; at least one criterion and one required_check).
pub fn contract_prompt(
    ctx: &DraftContext,
    questions: &[AskQuestion],
    answers: &[AskAnswer],
) -> String {
    let mut qa = String::new();
    for question in questions {
        let answer = answers
            .iter()
            .find(|answer| answer.question_id == question.id)
            .map(|answer| answer.answer.as_str())
            .unwrap_or("(no answer)");
        qa.push_str(&format!(
            "- {} → {}\n  Question: {}\n",
            question.id, answer, question.text
        ));
    }
    if qa.is_empty() {
        qa.push_str("(no question asked)\n");
    }

    format!(
        "You are the Ask agent of the AIDV protocol. Your task: write the mission acceptance contract \
         from the request, the repository summary and the user answers.\n\
         \n\
         Mission: {mission_id}\n\
         Repository: {repo}\n\
         \n\
         User request:\n{request}\n\
         \n\
         Repository summary:\n{repo_summary}\n\
         \n\
         User questions and answers:\n{qa}\n\
         Contract rules:\n\
         - \"goal\": single, clear and verifiable objective;\n\
         - \"decisions\": made decisions, unique identifiers (D1, D2...);\n\
         - \"exclusions\" and \"assumptions\": lists of strings (empty arrays if none);\n\
         - \"criteria\": at least one observable criterion, identifier in the format AC-01, AC-02..., never duplicated;\n\
         - \"required_checks\": at least one mandatory check with unique identifier and description; \
         \"command\" is optional (omitted string or null if no executable check).\n\
         \n\
         Respond ONLY with a strict JSON object, no surrounding text or code block, in the exact format:\n\
         {schema}\n",
        mission_id = ctx.mission_id,
        repo = ctx.repo,
        request = ctx.request,
        repo_summary = ctx.repo_summary,
        qa = qa,
        schema = CONTRACT_SCHEMA,
    )
}

/// Parses the contract response into `Contract` via `pico_aidv::contract::new_contract`
/// (mission_id, goal, decisions, exclusions, assumptions, criteria,
/// required_checks) then `validate_contract`. Any engine refusal
/// (`ContractError`) → `DraftError::Validation(format!("{e:?}"))`. Incorrect shape
/// / missing fields → `Schema`.
pub fn parse_contract(response: &str, mission_id: &str) -> Result<Contract, DraftError> {
    let root = extract_json(response)?;
    let object = root_object(&root)?;
    let goal = required_string(&root, "goal")?;

    let decisions = optional_object_items(object, "decisions")?
        .into_iter()
        .map(|item| -> Result<Decision, DraftError> {
            Ok(Decision {
                id: required_string(item, "id")?,
                text: required_string(item, "text")?,
            })
        })
        .collect::<Result<Vec<_>, DraftError>>()?;

    let exclusions = optional_string_array(&root, "exclusions")?;
    let assumptions = optional_string_array(&root, "assumptions")?;

    let criteria = optional_object_items(object, "criteria")?
        .into_iter()
        .map(|item| -> Result<Criterion, DraftError> {
            Ok(Criterion {
                id: required_string(item, "id")?,
                text: required_string(item, "text")?,
            })
        })
        .collect::<Result<Vec<_>, DraftError>>()?;
    if criteria.is_empty() {
        return Err(DraftError::Schema(
            "at least one acceptance criterion is required".to_string(),
        ));
    }

    let required_checks = optional_object_items(object, "required_checks")?
        .into_iter()
        .map(|item| -> Result<RequiredCheck, DraftError> {
            let id = required_string(item, "id")?;
            let description = required_string(item, "description")?;
            let command = match item.get("command") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                }
                Some(_) => {
                    return Err(DraftError::Schema(
                        "\"command\" must be a string or null".to_string(),
                    ));
                }
            };
            Ok(RequiredCheck {
                id,
                description,
                command,
            })
        })
        .collect::<Result<Vec<_>, DraftError>>()?;
    if required_checks.is_empty() {
        return Err(DraftError::Schema(
            "at least one mandatory check (required_check) is required".to_string(),
        ));
    }

    new_contract(
        mission_id,
        &goal,
        decisions,
        exclusions,
        assumptions,
        criteria,
        required_checks,
    )
    .map_err(|error| DraftError::Validation(format!("{error:?}")))
}

/// "itemize" prompt: from the contract, produce the JSON tickets.
/// Expected response: `{"tickets":[{"id":"T1","title":"...","depends_on":[],
/// "criteria_ids":["AC-01"]}]}`.
pub fn tickets_prompt(ctx: &DraftContext, contract: &Contract) -> String {
    let mut criteria = String::new();
    for criterion in &contract.criteria {
        criteria.push_str(&format!("- {} : {}\n", criterion.id, criterion.text));
    }
    let mut checks = String::new();
    for check in &contract.required_checks {
        let command = check.command.as_deref().unwrap_or("(no command)");
        checks.push_str(&format!(
            "- {}: {} (command: {})\n",
            check.id, check.description, command
        ));
    }

    format!(
        "You are the Itemize agent of the AIDV protocol. Your task: split the contract into independent \
         execution tickets, with action-oriented titles and verifiable checks.\n\
         \n\
         Mission: {mission_id}\n\
         Repository: {repo}\n\
         \n\
         Contract goal:\n{goal}\n\
         \n\
         Acceptance criteria:\n{criteria}\n\
         Mandatory checks:\n{checks}\n\
         Original request (context):\n{request}\n\
         \n\
         Itemize rules:\n\
         - each ticket identifier is unique and non-empty (T1, T2...);\n\
         - each acceptance criterion above must be covered by at least one ticket via \"criteria_ids\";\n\
         - \"depends_on\" only contains existing ticket identifiers, without cycle;\n\
         - \"criteria_ids\" only contains contract criteria;\n\
         - a title describes an action or a verifiable check (no vague title).\n\
         \n\
         Respond ONLY with a strict JSON object, no surrounding text or code block, in the exact format:\n\
         {schema}\n",
        mission_id = ctx.mission_id,
        repo = ctx.repo,
        goal = contract.goal,
        criteria = criteria,
        checks = checks,
        request = ctx.request,
        schema = TICKETS_SCHEMA,
    )
}

/// Parses the itemize response into `Vec<Ticket>`: each ticket has
/// `mission_id`, `title`, `external_ref: None`, `depends_on`, `criteria_ids`,
/// `state: TicketState::Planned`, `attempt: 0`, `worktree: None`,
/// `candidate_sha: None`. Then validates the complete graph via
/// `pico_aidv::graph::validate_graph(tickets, contract)` — rejection
/// (`GraphError`) → `DraftError::Validation(format!("{e:?}"))`.
pub fn parse_tickets(
    response: &str,
    mission_id: &str,
    contract: &Contract,
) -> Result<Vec<Ticket>, DraftError> {
    let root = extract_json(response)?;
    let object = root_object(&root)?;
    let items = required_object_items(object, "tickets")?;
    if items.is_empty() {
        return Err(DraftError::Schema(
            "at least one ticket is required".to_string(),
        ));
    }

    let mut tickets: Vec<Ticket> = Vec::with_capacity(items.len());
    for item in items {
        let id = required_string(item, "id")?;
        let title = required_string(item, "title")?;
        let depends_on = optional_string_array(item, "depends_on")?;
        let criteria_ids = optional_string_array(item, "criteria_ids")?;
        tickets.push(Ticket {
            id,
            mission_id: mission_id.to_string(),
            title,
            external_ref: None,
            depends_on,
            criteria_ids,
            state: TicketState::Planned,
            attempt: 0,
            worktree: None,
            candidate_sha: None,
        });
    }

    validate_graph(&tickets, contract)
        .map_err(|error| DraftError::Validation(format!("{error:?}")))?;
    Ok(tickets)
}