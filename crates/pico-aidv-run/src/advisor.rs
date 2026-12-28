//! Avis de **vérification** (arbitre LLM indépendant) : protocole de prompt et
//! de parsing déterministes. L'avis est consultatif : la décision finale reste
//! celle du moteur (`evaluate_mission` + `decide`) — un avis « approve » ne
//! remplace jamais des preuves valides sur le SHA intégré.

use pico_aidv::model::{CheckResult, Contract, Evidence};
use serde_json::Value;

use crate::draft::DraftError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyAdvisory {
    /// L'arbitre approuve-t-il le candidat au regard des critères et preuves ?
    pub approve: bool,
    /// Critères revus (ids AC-xx), dans l'ordre de la réponse.
    pub reviewed_criteria: Vec<String>,
    /// Critères jugés non couverts.
    pub uncovered_criteria: Vec<String>,
    /// Risques / réserves.
    pub risks: Vec<String>,
    pub summary: String,
}

const VERIFY_SCHEMA: &str = r#"{"approve":true,"reviewed_criteria":["AC-01"],"uncovered_criteria":[],"risks":["…"],"summary":"…"}"#;

/// Prompt de vérification : contrat (objectif, critères, contrôles), preuves
/// (check_id, sha, résultat), `diff_stat`, SHA candidat ; schéma JSON strict :
/// `{"approve":true,"reviewed_criteria":["AC-01"],"uncovered_criteria":[],
/// "risks":["…"],"summary":"…"}`. Consigne explicite : l'arbitre ne peut
/// approuver que si toutes les preuves sont `Passed` au SHA candidat.
pub fn verify_prompt(
    contract: &Contract,
    evidences: &[Evidence],
    diff_stat: &str,
    candidate_sha: &str,
) -> String {
    let mut criteria = String::new();
    for criterion in &contract.criteria {
        criteria.push_str(&format!("- {} : {}\n", criterion.id, criterion.text));
    }
    if criteria.is_empty() {
        criteria.push_str("(aucun critère)\n");
    }

    let mut checks = String::new();
    for check in &contract.required_checks {
        let command = check.command.as_deref().unwrap_or("(aucune commande)");
        checks.push_str(&format!(
            "- {} : {} (commande : {})\n",
            check.id, check.description, command
        ));
    }
    if checks.is_empty() {
        checks.push_str("(aucun contrôle obligatoire)\n");
    }

    let mut evidences_text = String::new();
    for evidence in evidences {
        let ticket = evidence.ticket_id.as_deref().unwrap_or("(aucun ticket)");
        let result = match &evidence.result {
            CheckResult::Passed => "Passed".to_string(),
            CheckResult::Failed {
                expected,
                observed,
            } => format!("Failed (attendu : {expected}, observé : {observed})"),
            CheckResult::NotRun { reason } => format!("NotRun (raison : {reason})"),
        };
        let criteria_ids = if evidence.criteria_ids.is_empty() {
            "(aucun)".to_string()
        } else {
            evidence.criteria_ids.join(", ")
        };
        evidences_text.push_str(&format!(
            "- preuve {} : check_id={}, sha={}, contract_revision={}, ticket_id={}, résultat={}, critères={}\n",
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
        evidences_text.push_str("(aucune preuve fournie)\n");
    }

    format!(
        "Tu es l'arbitre de vérification du protocole AIDV. Ta mission : donner un avis consultatif \
         sur le candidat au regard du contrat et des preuves. La décision finale reste celle du moteur.\n\
         \n\
         Mission : {mission_id} (révision du contrat : {revision})\n\
         \n\
         Objectif du contrat :\n{goal}\n\
         \n\
         Critères d'acceptation :\n{criteria}\n\
         Contrôles obligatoires du contrat :\n{checks}\n\
         SHA candidat : {candidate_sha}\n\
         \n\
         diff_stat :\n{diff_stat}\n\
         \n\
         Preuves :\n{evidences}\n\
         Règles d'approbation :\n\
         - tu ne peux approuver (\"approve\": true) que si TOUTES les preuves sont Passed ;\n\
         - toutes les preuves doivent concerner la même mission, la même révision de contrat ({revision}) \
         et le même SHA égal au SHA candidat ({candidate_sha}) ;\n\
         - chaque critère d'acceptation doit être couvert par les preuves ; liste dans \
         « uncovered_criteria » les critères non couverts et dans « reviewed_criteria » les critères revus ;\n\
         - dans le doute, refuse l'approbation et explique pourquoi dans « risks » et « summary ».\n\
         \n\
         Réponds UNIQUEMENT par un objet JSON strict, sans texte autour ni bloc de code, au format exact :\n\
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

/// Extrait le contenu d'un bloc fencé ``` … ``` (même approche que `draft`).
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

/// Nettoie une réponse modèle et retourne la première valeur JSON exploitable.
/// Ordre : bloc fencé ``` éventuel, texte brut, puis sous-chaîne du premier
/// `{` au dernier `}`.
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

/// Tableau optionnel de chaînes non vides (absent ou null → vide).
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
                            "« {field} » contient une chaîne vide"
                        )))
                    } else {
                        Ok(trimmed.to_string())
                    }
                }
                _ => Err(DraftError::Schema(format!(
                    "« {field} » doit être un tableau de chaînes"
                ))),
            })
            .collect(),
        Some(_) => Err(DraftError::Schema(format!(
            "« {field} » doit être un tableau"
        ))),
    }
}

/// Parse la réponse de l'arbitre (tolérante aux fences ```json ```, même
/// logique que `draft`) : `approve` booléen obligatoire ; `reviewed_criteria`,
/// `uncovered_criteria`, `risks` : tableaux de chaînes non vides (absents →
/// vec vide ; `uncovered_criteria` peut contenir des ids) ; `summary` chaîne
/// non vide obligatoire. Erreurs : vide → `EmptyResponse`, pas de JSON →
/// `InvalidJson`, forme → `Schema`.
pub fn parse_verify_advisory(response: &str) -> Result<VerifyAdvisory, DraftError> {
    let root = extract_json(response)?;
    let object = root.as_object().ok_or_else(|| {
        DraftError::Schema("un objet JSON racine est attendu".to_string())
    })?;

    let approve = match object.get("approve") {
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(DraftError::Schema(
                "champ « approve » doit être un booléen".to_string(),
            ));
        }
        None => {
            return Err(DraftError::Schema(
                "champ « approve » manquant".to_string(),
            ));
        }
    };

    let summary = match object.get("summary") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(DraftError::Schema("champ « summary » vide".to_string()));
            }
            trimmed.to_string()
        }
        Some(_) => {
            return Err(DraftError::Schema(
                "champ « summary » doit être une chaîne".to_string(),
            ));
        }
        None => {
            return Err(DraftError::Schema(
                "champ « summary » manquant".to_string(),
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