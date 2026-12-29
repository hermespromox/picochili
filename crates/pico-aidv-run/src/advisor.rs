//! **Verification** advisory (independent LLM arbitrator): deterministic
//! prompt and parsing protocol. The advisory is consultative: the final
//! decision remains the engine's (`evaluate_mission` + `decide`) — an "approve"
//! advisory never replaces valid evidences on the integrated SHA.

use pico_aidv::model::{CheckResult, Contract, Evidence};
use serde_json::Value;

use crate::draft::DraftError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyAdvisory {
    /// Does the arbitrator approve the candidate with respect to criteria and evidences?
    pub approve: bool,
    /// Reviewed criteria (ids AC-xx), in response order.
    pub reviewed_criteria: Vec<String>,
    /// Criteria deemed uncovered.
    pub uncovered_criteria: Vec<String>,
    /// Risks / reservations.
    pub risks: Vec<String>,
    pub summary: String,
}

const VERIFY_SCHEMA: &str = r#"{"approve":true,"reviewed_criteria":["AC-01"],"uncovered_criteria":[],"risks":["…"],"summary":"…"}"#;

/// Verification prompt: contract (goal, criteria, checks), evidences
/// (check_id, sha, result), `diff_stat`, candidate SHA; strict JSON schema:
/// `{"approve":true,"reviewed_criteria":["AC-01"],"uncovered_criteria":[],
/// "risks":["..."],"summary":"..."}`. Explicit instruction: the arbitrator may
/// approve only if all evidences are `Passed` at the candidate SHA.
pub fn verify_prompt(
    contract: &Contract,
    evidences: &[Evidence],
    diff_stat: &str,
    candidate_sha: &str,
) -> String {
    let mut criteria = String::new();
    for criterion in &contract.criteria {
        criteria.push_str(&format!("- {}: {}\n", criterion.id, criterion.text));
    }
    if criteria.is_empty() {
        criteria.push_str("(no criterion)\n");
    }

    let mut checks = String::new();
    for check in &contract.required_checks {
        let command = check.command.as_deref().unwrap_or("(no command)");
        checks.push_str(&format!(
            "- {}: {} (command: {})\n",
            check.id, check.description, command
        ));
    }
    if checks.is_empty() {
        checks.push_str("(no mandatory check)\n");
    }

    let mut evidences_text = String::new();
    for evidence in evidences {
        let ticket = evidence.ticket_id.as_deref().unwrap_or("(no ticket)");
        let result = match &evidence.result {
            CheckResult::Passed => "Passed".to_string(),
            CheckResult::Failed {
                expected,
                observed,
            } => format!("Failed (expected: {expected}, observed: {observed})"),
            CheckResult::NotRun { reason } => format!("NotRun (reason: {reason})"),
        };
        let criteria_ids = if evidence.criteria_ids.is_empty() {
            "(none)".to_string()
        } else {
            evidence.criteria_ids.join(", ")
        };
        evidences_text.push_str(&format!(
            "- evidence {}: check_id={}, sha={}, contract_revision={}, ticket_id={}, result={}, criteria={}\n",
            evidence.id,
            evidence.check_id,
            evidence.sha,
            evidence.contract_revision,
            ticket,
            result,
            criteria_ids
        ));
    }
    if evidences_text.is_empty() {
        evidences_text.push_str("(no evidence provided)\n");
    }

    format!(
        "You are the verification arbitrator of the AIDV protocol. Your task: give a consultative advisory \
         on the candidate with respect to the contract and the evidences. The final decision remains the engine's.\n\
         \n\
         Mission: {mission_id} (contract revision: {revision})\n\
         \n\
         Contract goal:\n{goal}\n\
         \n\
         Acceptance criteria:\n{criteria}\n\
         Mandatory contract checks:\n{checks}\n\
         Candidate SHA: {candidate_sha}\n\
         \n\
         diff_stat:\n{diff_stat}\n\
         \n\
         Evidences:\n{evidences}\n\
         Approval rules:\n\
         - you may approve (\"approve\": true) only if ALL evidences are Passed;\n\
         - all evidences must concern the same mission, the same contract revision ({revision}) \
         and the same SHA equal to the candidate SHA ({candidate_sha});\n\
         - each acceptance criterion must be covered by the evidences; list in \
         \"uncovered_criteria\" the uncovered criteria and in \"reviewed_criteria\" the reviewed criteria;\n\
         - when in doubt, refuse approval and explain why in \"risks\" and \"summary\".\n\
         \n\
         Respond ONLY with a strict JSON object, no surrounding text or code block, in the exact format:\n\
         {schema}\n",
        mission_id = contract.mission_id,
        revision = contract.revision,
        goal = contract.goal,
        criteria = criteria,
        checks = checks,
        candidate_sha = candidate_sha,
        diff_stat = diff_stat,
        evidences = evidences_text,
        schema = VERIFY_SCHEMA,
    )
}

/// Extracts the content of a fenced ``` ... ``` block (same approach as `draft`).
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
/// Order: eventual fenced ``` block, raw text, then substring from the first
/// `{` to the last `}`.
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

/// Optional array of non-empty strings (absent or null → empty).
fn optional_non_empty_string_array(value: &Value, field: &str) -> Result<Vec<String>, DraftError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        Err(DraftError::Schema(format!(
                            "\"{field}\" contains an empty string"
                        )))
                    } else {
                        Ok(trimmed.to_string())
                    }
                }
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

/// Parses the arbitrator response (tolerant to ```json ``` fences, same
/// logic as `draft`): `approve` required boolean; `reviewed_criteria`,
/// `uncovered_criteria`, `risks`: arrays of non-empty strings (absent →
/// empty vec; `uncovered_criteria` may contain ids); `summary` required
/// non-empty string. Errors: empty → `EmptyResponse`, no JSON →
/// `InvalidJson`, shape → `Schema`.
pub fn parse_verify_advisory(response: &str) -> Result<VerifyAdvisory, DraftError> {
    let root = extract_json(response)?;
    let object = root.as_object().ok_or_else(|| {
        DraftError::Schema("a JSON root object is expected".to_string())
    })?;

    let approve = match object.get("approve") {
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(DraftError::Schema(
                "field \"approve\" must be a boolean".to_string(),
            ));
        }
        None => {
            return Err(DraftError::Schema(
                "missing field \"approve\"".to_string(),
            ));
        }
    };

    let summary = match object.get("summary") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(DraftError::Schema("field \"summary\" is empty".to_string()));
            }
            trimmed.to_string()
        }
        Some(_) => {
            return Err(DraftError::Schema(
                "field \"summary\" must be a string".to_string(),
            ));
        }
        None => {
            return Err(DraftError::Schema(
                "missing field \"summary\"".to_string(),
            ));
        }
    };

    let reviewed_criteria = optional_non_empty_string_array(&root, "reviewed_criteria")?;
    let uncovered_criteria = optional_non_empty_string_array(&root, "uncovered_criteria")?;
    let risks = optional_non_empty_string_array(&root, "risks")?;

    Ok(VerifyAdvisory {
        approve,
        reviewed_criteria,
        uncovered_criteria,
        risks,
        summary,
    })
}