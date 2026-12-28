//! Protocole de drafting LLM : prompts et parsers **déterministes**.
//!
//! Ce module ne fait aucun appel réseau : il construit les textes de prompt à
//! envoyer au modèle et transforme la réponse texte du modèle (JSON, tolérant
//! aux blocs ```json …```) en types validés du moteur (`AskQuestion`,
//! `Contract`, `Ticket`). La validation finale est toujours celle du moteur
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
    /// Réponse vide ou blanche.
    EmptyResponse,
    /// Le texte ne contient aucun JSON exploitable.
    InvalidJson(String),
    /// JSON valide mais forme/attendus non respectés (champ manquant, mauvais type…).
    Schema(String),
    /// Forme OK mais rejetée par la validation du moteur.
    Validation(String),
}

impl fmt::Display for DraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DraftError::EmptyResponse => write!(f, "réponse vide"),
            DraftError::InvalidJson(d) => write!(f, "JSON invalide: {d}"),
            DraftError::Schema(d) => write!(f, "schéma invalide: {d}"),
            DraftError::Validation(d) => write!(f, "validation refusée: {d}"),
        }
    }
}
impl std::error::Error for DraftError {}

/// Contexte d'une demande de feature fourni au modèle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftContext {
    pub mission_id: String,
    pub repo: String,
    /// Demande brute de l'utilisateur.
    pub request: String,
    /// Résumé du dépôt (arborescence, README, langages…) construit par l'appelant.
    pub repo_summary: String,
}

const ASK_SCHEMA: &str = r#"{"questions":[{"id":"Q1","text":"..."}]}"#;

const CONTRACT_SCHEMA: &str = r#"{"goal":"...","decisions":[{"id":"D1","text":"..."}],"exclusions":["..."],"assumptions":["..."],"criteria":[{"id":"AC-01","text":"..."}],"required_checks":[{"id":"tests","description":"...","command":"cargo test"}]}"#;

const TICKETS_SCHEMA: &str =
    r#"{"tickets":[{"id":"T1","title":"...","depends_on":[],"criteria_ids":["AC-01"]}]}"#;

/// Extrait le contenu d'un bloc fencé ``` … ``` (la première fence ouvre,
/// la dernière ferme ; l'étiquette éventuelle `json` est ignorée).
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
///
/// Ordre : bloc fencé ``` éventuel, texte brut, puis sous-chaîne du premier
/// `{` au dernier `}`. Vide/blanc → `EmptyResponse` ; aucun JSON valide →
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

/// Champs présents dans un objet racine ; exige que la racine soit un objet.
fn root_object(root: &Value) -> Result<&serde_json::Map<String, Value>, DraftError> {
    root.as_object()
        .ok_or_else(|| DraftError::Schema("un objet JSON racine est attendu".to_string()))
}

/// Extrait un champ chaîne non vide (après trim).
fn required_string(value: &Value, field: &str) -> Result<String, DraftError> {
    match value.get(field) {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(DraftError::Schema(format!("champ « {field} » vide")))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Some(_) => Err(DraftError::Schema(format!(
            "champ « {field} » doit être une chaîne"
        ))),
        None => Err(DraftError::Schema(format!("champ « {field} » manquant"))),
    }
}

/// Tableau optionnel de chaînes (absent ou null → vide).
fn optional_string_array(value: &Value, field: &str) -> Result<Vec<String>, DraftError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => Ok(text.trim().to_string()),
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

/// Tableau d'objets obligatoire (la clé doit exister et contenir des objets).
fn required_object_items<'a>(
    root: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<Vec<&'a Value>, DraftError> {
    match root.get(field) {
        Some(Value::Array(items)) => {
            for item in items {
                if !item.is_object() {
                    return Err(DraftError::Schema(format!(
                        "« {field} » doit être un tableau d'objets"
                    )));
                }
            }
            Ok(items.iter().collect())
        }
        Some(_) => Err(DraftError::Schema(format!(
            "« {field} » doit être un tableau"
        ))),
        None => Err(DraftError::Schema(format!("champ « {field} » manquant"))),
    }
}

/// Tableau d'objets optionnel (absent ou null → vide).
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
                        "« {field} » doit être un tableau d'objets"
                    )));
                }
            }
            Ok(items.iter().collect())
        }
        Some(_) => Err(DraftError::Schema(format!(
            "« {field} » doit être un tableau"
        ))),
    }
}

/// Prompt « Ask » : demander au modèle 1 à 5 questions dont les réponses
/// changent le comportement. Réponse attendue (JSON strict, rien d'autre) :
/// `{"questions":[{"id":"Q1","text":"…"}]}`.
pub fn ask_questions_prompt(ctx: &DraftContext) -> String {
    format!(
        "Tu es l'agent Ask du protocole AIDV. Ta tâche : clarifier la demande avant de rédiger le contrat.\n\
         \n\
         Mission : {mission_id}\n\
         Dépôt : {repo}\n\
         \n\
         Demande de l'utilisateur :\n{request}\n\
         \n\
         Résumé du dépôt :\n{repo_summary}\n\
         \n\
         Pose entre 1 et 5 questions (maximum 5) dont les réponses changent réellement le comportement attendu \
         (périmètre, format de sortie, contraintes, choix d'API…). Tu peux inclure une recommandation dans le texte \
         de la question. Ne pose pas de question dont la réponse est déjà évidente, et n'utilise jamais deux fois \
         le même identifiant.\n\
         \n\
         Réponds UNIQUEMENT par un objet JSON strict, sans texte autour ni bloc de code, au format exact :\n\
         {schema}\n",
        mission_id = ctx.mission_id,
        repo = ctx.repo,
        request = ctx.request,
        repo_summary = ctx.repo_summary,
        schema = ASK_SCHEMA,
    )
}

/// Parse la réponse Ask. Tolère un bloc ```json …```. Exige 1..=8 questions,
/// ids uniques non vides, textes non vides. Retourne les `AskQuestion` dans
/// l'ordre de la réponse. Mapping des erreurs : vide → `EmptyResponse`, pas de
/// JSON → `InvalidJson`, forme incorrecte → `Schema` (valeurs vides/id
/// dupliqué inclus).
pub fn parse_questions(response: &str) -> Result<Vec<AskQuestion>, DraftError> {
    let root = extract_json(response)?;
    let object = root_object(&root)?;
    let items = required_object_items(object, "questions")?;
    if items.is_empty() || items.len() > 8 {
        return Err(DraftError::Schema(format!(
            "1 à 8 questions attendues, trouvé {}",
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
                "identifiant de question dupliqué: {id}"
            )));
        }
        seen_ids.push(id.clone());
        questions.push(AskQuestion { id, text });
    }
    Ok(questions)
}

/// Prompt « contrat » : à partir de la demande, des questions et des réponses
/// utilisateur, produire le contrat JSON. Réponse attendue :
/// `{"goal":"…","decisions":[{"id":"D1","text":"…"}],"exclusions":["…"],
/// "assumptions":["…"],"criteria":[{"id":"AC-01","text":"…"}],
/// "required_checks":[{"id":"tests","description":"…","command":"cargo test"}]}`
/// (`command` optionnel ; au moins un critère et un required_check).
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
            .unwrap_or("(pas de réponse)");
        qa.push_str(&format!(
            "- {} → {}\n  Question : {}\n",
            question.id, answer, question.text
        ));
    }
    if qa.is_empty() {
        qa.push_str("(aucune question posée)\n");
    }

    format!(
        "Tu es l'agent Ask du protocole AIDV. Ta tâche : rédiger le contrat d'acceptation de la mission \
         à partir de la demande, du résumé du dépôt et des réponses de l'utilisateur.\n\
         \n\
         Mission : {mission_id}\n\
         Dépôt : {repo}\n\
         \n\
         Demande de l'utilisateur :\n{request}\n\
         \n\
         Résumé du dépôt :\n{repo_summary}\n\
         \n\
         Questions et réponses de l'utilisateur :\n{qa}\n\
         Règles du contrat :\n\
         - « goal » : objectif unique, clair et vérifiable ;\n\
         - « decisions » : décisions prises, identifiants uniques (D1, D2…) ;\n\
         - « exclusions » et « assumptions » : listes de chaînes (tableaux vides si aucune) ;\n\
         - « criteria » : au moins un critère observable, identifiant au format AC-01, AC-02…, jamais dupliqué ;\n\
         - « required_checks » : au moins un contrôle obligatoire avec identifiant unique et description ; \
         « command » est optionnel (chaîne omise ou null si aucun contrôle exécutable).\n\
         \n\
         Réponds UNIQUEMENT par un objet JSON strict, sans texte autour ni bloc de code, au format exact :\n\
         {schema}\n",
        mission_id = ctx.mission_id,
        repo = ctx.repo,
        request = ctx.request,
        repo_summary = ctx.repo_summary,
        qa = qa,
        schema = CONTRACT_SCHEMA,
    )
}

/// Parse la réponse contrat en `Contract` via `pico_aidv::contract::new_contract`
/// (mission_id, goal, decisions, exclusions, assumptions, criteria,
/// required_checks) puis `validate_contract`. Tout refus moteur
/// (`ContractError`) → `DraftError::Validation(format!("{e:?}"))`. Forme
/// incorrecte / champs manquants → `Schema`.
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
            "au moins un critère d'acceptation est requis".to_string(),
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
                        "« command » doit être une chaîne ou null".to_string(),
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
            "au moins un contrôle obligatoire (required_check) est requis".to_string(),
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

/// Prompt « itemize » : à partir du contrat, produire les tickets JSON.
/// Réponse attendue : `{"tickets":[{"id":"T1","title":"…","depends_on":[],
/// "criteria_ids":["AC-01"]}]}`.
pub fn tickets_prompt(ctx: &DraftContext, contract: &Contract) -> String {
    let mut criteria = String::new();
    for criterion in &contract.criteria {
        criteria.push_str(&format!("- {} : {}\n", criterion.id, criterion.text));
    }
    let mut checks = String::new();
    for check in &contract.required_checks {
        let command = check.command.as_deref().unwrap_or("(aucune commande)");
        checks.push_str(&format!(
            "- {} : {} (commande : {})\n",
            check.id, check.description, command
        ));
    }

    format!(
        "Tu es l'agent Itemize du protocole AIDV. Ta tâche : découper le contrat en tickets d'exécution \
         indépendants, avec des titres orientés actions et contrôles vérifiables.\n\
         \n\
         Mission : {mission_id}\n\
         Dépôt : {repo}\n\
         \n\
         Objectif du contrat :\n{goal}\n\
         \n\
         Critères d'acceptation :\n{criteria}\n\
         Contrôles obligatoires :\n{checks}\n\
         Demande d'origine (contexte) :\n{request}\n\
         \n\
         Règles d'itemize :\n\
         - chaque identifiant de ticket est unique et non vide (T1, T2…) ;\n\
         - chaque critère d'acceptation ci-dessus doit être couvert par au moins un ticket via « criteria_ids » ;\n\
         - « depends_on » ne contient que des identifiants de tickets existants, sans cycle ;\n\
         - « criteria_ids » ne contient que des critères du contrat ;\n\
         - un titre décrit une action ou un contrôle vérifiable (pas de titre vague).\n\
         \n\
         Réponds UNIQUEMENT par un objet JSON strict, sans texte autour ni bloc de code, au format exact :\n\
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

/// Parse la réponse itemize en `Vec<Ticket>` : chaque ticket a
/// `mission_id`, `title`, `external_ref: None`, `depends_on`, `criteria_ids`,
/// `state: TicketState::Planned`, `attempt: 0`, `worktree: None`,
/// `candidate_sha: None`. Valide ensuite le graphe complet via
/// `pico_aidv::graph::validate_graph(tickets, contract)` — rejet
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
            "au moins un ticket est requis".to_string(),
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