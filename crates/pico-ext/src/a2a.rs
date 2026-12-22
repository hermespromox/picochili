//! Minimal Agent-to-Agent (A2A) protocol types, task state machine and HTTP-style
//! request handler.
//!
//! This module is deliberately transport-agnostic: [`handle_a2a_request`] takes
//! a method, path and raw body and returns a status code plus JSON bytes, so it
//! can later be plugged into `pico_wire::webhook::WebhookHandler`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Maximum number of tasks retained by a [`TaskStore`].
pub const MAX_TASKS: usize = 256;
/// Maximum accepted request body size in bytes.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Maximum accepted identifier length in bytes.
const MAX_ID_LEN: usize = 128;
/// Maximum number of message parts accepted in a single request.
const MAX_PARTS: usize = 64;

/// A single skill advertised by an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSkill {
    pub id: String,
    pub name: String,
    pub description: String,
}

impl AgentSkill {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "description": self.description,
        })
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "skill must be a JSON object".to_string())?;
        let id = required_string(object, "skill", "id")?;
        let name = required_string(object, "skill", "name")?;
        let description = required_string(object, "skill", "description")?;
        Ok(Self {
            id,
            name,
            description,
        })
    }
}

/// A2A agent card, advertised at `/.well-known/agent.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCard {
    pub name: String,
    pub description: String,
    pub url: String,
    pub version: String,
    pub capabilities: Vec<String>,
    pub default_input_modes: Vec<String>,
    pub default_output_modes: Vec<String>,
    pub skills: Vec<AgentSkill>,
}

impl AgentCard {
    /// Serialize the card as compact JSON bytes.
    pub fn to_json(&self) -> Vec<u8> {
        let value = json!({
            "name": self.name,
            "description": self.description,
            "url": self.url,
            "version": self.version,
            "capabilities": self.capabilities,
            "defaultInputModes": self.default_input_modes,
            "defaultOutputModes": self.default_output_modes,
            "skills": self.skills.iter().map(AgentSkill::to_json).collect::<Vec<_>>(),
        });
        serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec())
    }

    /// Parse and validate an agent card from JSON bytes.
    ///
    /// `name`, `description`, `url` and `version` are required non-empty
    /// strings. Mode/capability lists and skills default to empty when omitted;
    /// provided skill entries must contain non-empty `id`, `name` and
    /// `description`.
    pub fn from_json(bytes: &[u8]) -> Result<Self, String> {
        let value: Value =
            serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))?;
        let object = value
            .as_object()
            .ok_or_else(|| "agent card must be a JSON object".to_string())?;

        let name = required_string(object, "agent card", "name")?;
        let description = required_string(object, "agent card", "description")?;
        let url = required_string(object, "agent card", "url")?;
        let version = required_string(object, "agent card", "version")?;
        let capabilities = string_array(object, "capabilities")?;
        let default_input_modes = string_array(object, "defaultInputModes")?;
        let default_output_modes = string_array(object, "defaultOutputModes")?;

        let skills = match object.get("skills") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut skills = Vec::with_capacity(items.len());
                for item in items {
                    skills.push(AgentSkill::from_value(item)?);
                }
                skills
            }
            Some(_) => return Err("field 'skills' must be an array".to_string()),
        };

        Ok(Self {
            name,
            description,
            url,
            version,
            capabilities,
            default_input_modes,
            default_output_modes,
            skills,
        })
    }
}

fn required_string(
    object: &serde_json::Map<String, Value>,
    context: &str,
    field: &str,
) -> Result<String, String> {
    match object.get(field) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.clone()),
        Some(Value::String(_)) => Err(format!("{context}: field '{field}' must not be empty")),
        Some(_) => Err(format!("{context}: field '{field}' must be a string")),
        None => Err(format!("{context}: missing required field '{field}'")),
    }
}

fn string_array(
    object: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Vec<String>, String> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    _ => return Err(format!("field '{field}' must contain only strings")),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("field '{field}' must be an array")),
    }
}

/// Lifecycle state of an A2A task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskState {
    Submitted,
    Working,
    InputRequired,
    Completed,
    Canceled,
    Failed,
}

impl TaskState {
    /// Whether a transition from `self` to `to` is allowed.
    ///
    /// `Submitted` may move to any non-terminal or terminal state. `Working`
    /// may move to `InputRequired` or any terminal state. `InputRequired` may
    /// move to `Working` or any terminal state. Terminal states
    /// (`Completed`, `Canceled`, `Failed`) cannot change. Re-entering the same
    /// state is a legal no-op.
    pub fn can_transition_to(self, to: TaskState) -> bool {
        if self == to {
            return true;
        }
        match self {
            TaskState::Submitted => matches!(
                to,
                TaskState::Working
                    | TaskState::InputRequired
                    | TaskState::Completed
                    | TaskState::Canceled
                    | TaskState::Failed
            ),
            TaskState::Working => matches!(
                to,
                TaskState::InputRequired
                    | TaskState::Completed
                    | TaskState::Canceled
                    | TaskState::Failed
            ),
            TaskState::InputRequired => matches!(
                to,
                TaskState::Working | TaskState::Completed | TaskState::Canceled | TaskState::Failed
            ),
            TaskState::Completed | TaskState::Canceled | TaskState::Failed => false,
        }
    }
}

/// A single message attached to a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub parts: Vec<String>,
}

/// An A2A task tracked by a [`TaskStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct A2aTask {
    pub id: String,
    pub session_id: String,
    pub state: TaskState,
    pub messages: Vec<Message>,
}

impl A2aTask {
    /// Attempt a state transition, rejecting illegal changes.
    pub fn transition(&mut self, to: TaskState) -> Result<(), String> {
        if self.state.can_transition_to(to) {
            self.state = to;
            Ok(())
        } else {
            Err(format!(
                "illegal task transition {:?} -> {:?}",
                self.state, to
            ))
        }
    }
}

/// Bounded in-memory task store (at most [`MAX_TASKS`] tasks).
#[derive(Debug, Clone)]
pub struct TaskStore {
    tasks: BTreeMap<String, A2aTask>,
    limit: usize,
}

impl Default for TaskStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskStore {
    /// Create an empty store with the maximum capacity of [`MAX_TASKS`].
    pub fn new() -> Self {
        Self {
            tasks: BTreeMap::new(),
            limit: MAX_TASKS,
        }
    }

    /// Create an empty store with a custom capacity, clamped to `1..=MAX_TASKS`.
    pub fn with_limit(limit: usize) -> Self {
        Self {
            tasks: BTreeMap::new(),
            limit: limit.clamp(1, MAX_TASKS),
        }
    }

    /// Look up a task by id.
    pub fn get(&self, id: &str) -> Option<&A2aTask> {
        self.tasks.get(id)
    }

    /// Insert or replace a task. Rejects new ids once the store is full.
    pub fn put(&mut self, task: A2aTask) -> Result<(), String> {
        if !self.tasks.contains_key(&task.id) && self.tasks.len() >= self.limit {
            return Err(format!("task store is full (limit {} tasks)", self.limit));
        }
        self.tasks.insert(task.id.clone(), task);
        Ok(())
    }

    /// List all stored tasks, ordered by id.
    pub fn list(&self) -> Vec<&A2aTask> {
        self.tasks.values().collect()
    }

    /// Number of stored tasks.
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}

fn default_store() -> &'static Mutex<TaskStore> {
    static STORE: OnceLock<Mutex<TaskStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(TaskStore::new()))
}

fn next_task_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("task-{n}")
}

fn error_response(status: u16, message: &str) -> (u16, Vec<u8>) {
    let body = serde_json::to_vec(&json!({ "error": message })).unwrap_or_default();
    (status, body)
}

/// Handle an A2A HTTP request using a process-global bounded [`TaskStore`].
///
/// Routes:
/// - `GET /.well-known/agent.json` -> `200` agent card JSON
/// - `POST /tasks` with `{ "id"?, "sessionId"?, "message" }` -> `201` task in
///   `Submitted` state
/// - `GET /tasks/{id}` -> `200` task or `404`
///
/// Unknown routes return `404`, wrong methods return `405`, malformed bodies
/// return `400` and oversized bodies return `413`.
pub fn handle_a2a_request(
    method: &str,
    path: &str,
    body: &[u8],
    card: &AgentCard,
) -> (u16, Vec<u8>) {
    let mut store = default_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    handle_a2a_request_with_store(method, path, body, card, &mut store)
}

/// Same as [`handle_a2a_request`] but operating on a caller-provided store.
pub fn handle_a2a_request_with_store(
    method: &str,
    path: &str,
    body: &[u8],
    card: &AgentCard,
    store: &mut TaskStore,
) -> (u16, Vec<u8>) {
    let route = path.split(['?', '#']).next().unwrap_or(path);
    let method_upper = method.trim().to_ascii_uppercase();

    if route == "/.well-known/agent.json" {
        return match method_upper.as_str() {
            "GET" => (200, card.to_json()),
            _ => error_response(405, "method not allowed"),
        };
    }

    if route == "/tasks" {
        return match method_upper.as_str() {
            "POST" => create_task(body, store),
            _ => error_response(405, "method not allowed"),
        };
    }

    if let Some(id) = route.strip_prefix("/tasks/") {
        if id.is_empty() || id.contains('/') {
            return error_response(404, "task not found");
        }
        return match method_upper.as_str() {
            "GET" => match store.get(id) {
                Some(task) => match serde_json::to_vec(task) {
                    Ok(bytes) => (200, bytes),
                    Err(_) => error_response(500, "failed to serialize task"),
                },
                None => error_response(404, "task not found"),
            },
            _ => error_response(405, "method not allowed"),
        };
    }

    error_response(404, "not found")
}

fn create_task(body: &[u8], store: &mut TaskStore) -> (u16, Vec<u8>) {
    if body.len() > MAX_BODY_BYTES {
        return error_response(413, "request body too large");
    }
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(e) => return error_response(400, &format!("invalid JSON body: {e}")),
    };
    let object = match value.as_object() {
        Some(object) => object,
        None => return error_response(400, "request body must be a JSON object"),
    };

    let id = match object.get("id") {
        None | Some(Value::Null) => next_task_id(),
        Some(Value::String(id)) => {
            if id.trim().is_empty() || id.len() > MAX_ID_LEN || id.contains('/') {
                return error_response(400, "invalid task id");
            }
            id.clone()
        }
        Some(_) => return error_response(400, "field 'id' must be a string"),
    };

    let session_id = match object.get("sessionId").or_else(|| object.get("session_id")) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if s.len() <= MAX_ID_LEN => s.clone(),
        Some(Value::String(_)) => return error_response(400, "session id too long"),
        Some(_) => return error_response(400, "field 'sessionId' must be a string"),
    };

    let message = match object.get("message") {
        Some(value) => match parse_message(value) {
            Ok(message) => message,
            Err(err) => return error_response(400, &err),
        },
        None => return error_response(400, "missing required field 'message'"),
    };

    let task = A2aTask {
        id,
        session_id,
        state: TaskState::Submitted,
        messages: vec![message],
    };
    if let Err(err) = store.put(task.clone()) {
        return error_response(507, &err);
    }
    match serde_json::to_vec(&task) {
        Ok(bytes) => (201, bytes),
        Err(_) => error_response(500, "failed to serialize task"),
    }
}

fn parse_message(value: &Value) -> Result<Message, String> {
    match value {
        Value::String(text) => Ok(Message {
            role: "user".to_string(),
            parts: vec![text.clone()],
        }),
        Value::Array(items) => {
            if items.len() > MAX_PARTS {
                return Err("message has too many parts".to_string());
            }
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => parts.push(s.clone()),
                    _ => return Err("message parts must be strings".to_string()),
                }
            }
            if parts.is_empty() {
                return Err("message must contain at least one part".to_string());
            }
            Ok(Message {
                role: "user".to_string(),
                parts,
            })
        }
        Value::Object(object) => {
            let role = match object.get("role") {
                None | Some(Value::Null) => "user".to_string(),
                Some(Value::String(role)) if !role.trim().is_empty() => role.clone(),
                Some(_) => {
                    return Err("field 'message.role' must be a non-empty string".to_string())
                }
            };
            let parts = if let Some(parts) = object.get("parts") {
                let items = parts
                    .as_array()
                    .ok_or_else(|| "field 'message.parts' must be an array".to_string())?;
                if items.is_empty() || items.len() > MAX_PARTS {
                    return Err("field 'message.parts' must contain 1..=64 items".to_string());
                }
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::String(s) => out.push(s.clone()),
                        Value::Object(part) => match part.get("text") {
                            Some(Value::String(text)) => out.push(text.clone()),
                            _ => {
                                return Err("message part object requires string 'text'".to_string())
                            }
                        },
                        _ => {
                            return Err(
                                "message parts must be strings or {text} objects".to_string()
                            )
                        }
                    }
                }
                out
            } else if let Some(text) = object.get("text").and_then(Value::as_str) {
                vec![text.to_string()]
            } else {
                return Err("message object requires 'parts' or 'text'".to_string());
            };
            Ok(Message { role, parts })
        }
        _ => Err("field 'message' must be a string, array or object".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_card() -> AgentCard {
        AgentCard {
            name: "Pico".into(),
            description: "Test agent".into(),
            url: "http://127.0.0.1:8080".into(),
            version: "0.1.0".into(),
            capabilities: vec!["streaming".into()],
            default_input_modes: vec!["text/plain".into()],
            default_output_modes: vec!["text/plain".into()],
            skills: vec![AgentSkill {
                id: "echo".into(),
                name: "Echo".into(),
                description: "Repeats input".into(),
            }],
        }
    }

    #[test]
    fn card_json_roundtrip() {
        let card = sample_card();
        let bytes = card.to_json();
        let parsed = AgentCard::from_json(&bytes).unwrap();
        assert_eq!(parsed, card);
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["defaultInputModes"][0], "text/plain");
        assert_eq!(value["skills"][0]["id"], "echo");
    }

    #[test]
    fn card_from_json_defaults_optional_lists() {
        let json = br#"{"name":"A","description":"D","url":"http://x","version":"1"}"#;
        let card = AgentCard::from_json(json).unwrap();
        assert!(card.capabilities.is_empty());
        assert!(card.skills.is_empty());
    }

    #[test]
    fn card_from_json_rejects_missing_or_bad_fields() {
        let cases = [
            br#"{"description":"D","url":"http://x","version":"1"}"#.as_slice(),
            br#"{"name":"","description":"D","url":"http://x","version":"1"}"#,
            br#"{"name":"A","description":"D","url":"http://x","version":"1","capabilities":[1]}"#,
            br#"{"name":"A","description":"D","url":"http://x","version":"1","skills":[{"id":"a"}]}"#,
            br#"[]"#,
            br#"not json"#,
        ];
        for case in cases {
            assert!(
                AgentCard::from_json(case).is_err(),
                "case: {:?}",
                String::from_utf8_lossy(case)
            );
        }
    }

    #[test]
    fn state_transitions_follow_rules() {
        for state in [
            TaskState::Submitted,
            TaskState::Working,
            TaskState::InputRequired,
        ] {
            for to in [
                TaskState::Submitted,
                TaskState::Working,
                TaskState::InputRequired,
                TaskState::Completed,
                TaskState::Canceled,
                TaskState::Failed,
            ] {
                let mut task = A2aTask {
                    id: "t".into(),
                    session_id: "s".into(),
                    state,
                    messages: Vec::new(),
                };
                let expected = match (state, to) {
                    (s, t) if s == t => true,
                    (TaskState::Submitted, _) => true,
                    (TaskState::Working, TaskState::Submitted) => false,
                    (TaskState::Working, _) => true,
                    (TaskState::InputRequired, TaskState::Submitted) => false,
                    (TaskState::InputRequired, _) => true,
                    _ => false,
                };
                assert_eq!(task.transition(to).is_ok(), expected, "{state:?} -> {to:?}");
                if expected {
                    assert_eq!(task.state, to);
                } else {
                    assert_eq!(task.state, state);
                }
            }
        }
        for terminal in [TaskState::Completed, TaskState::Canceled, TaskState::Failed] {
            for to in [
                TaskState::Submitted,
                TaskState::Working,
                TaskState::InputRequired,
                TaskState::Completed,
                TaskState::Canceled,
                TaskState::Failed,
            ] {
                let mut task = A2aTask {
                    id: "t".into(),
                    session_id: "s".into(),
                    state: terminal,
                    messages: Vec::new(),
                };
                if to == terminal {
                    assert!(task.transition(to).is_ok());
                } else {
                    assert!(task.transition(to).is_err(), "{terminal:?} -> {to:?}");
                    assert_eq!(task.state, terminal);
                }
            }
        }
    }

    #[test]
    fn store_bounds_put_and_lists_sorted() {
        let mut store = TaskStore::with_limit(2);
        for id in ["b", "a"] {
            store
                .put(A2aTask {
                    id: id.into(),
                    session_id: String::new(),
                    state: TaskState::Submitted,
                    messages: Vec::new(),
                })
                .unwrap();
        }
        // Replacing an existing id is allowed at capacity.
        store
            .put(A2aTask {
                id: "a".into(),
                session_id: "updated".into(),
                state: TaskState::Working,
                messages: Vec::new(),
            })
            .unwrap();
        assert!(store
            .put(A2aTask {
                id: "c".into(),
                session_id: String::new(),
                state: TaskState::Submitted,
                messages: Vec::new(),
            })
            .is_err());
        let ids: Vec<_> = store.list().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"]);
        assert_eq!(store.get("a").unwrap().session_id, "updated");
        assert_eq!(store.len(), 2);

        let default = TaskStore::new();
        assert_eq!(default.limit, MAX_TASKS);
        assert!(TaskStore::with_limit(10_000).limit == MAX_TASKS);
    }

    #[test]
    fn handler_serves_card_and_task_lifecycle() {
        let card = sample_card();
        let mut store = TaskStore::new();

        let (status, body) =
            handle_a2a_request_with_store("GET", "/.well-known/agent.json", &[], &card, &mut store);
        assert_eq!(status, 200);
        assert_eq!(AgentCard::from_json(&body).unwrap(), card);

        let (status, body) = handle_a2a_request_with_store(
            "POST",
            "/tasks",
            br#"{"id":"t1","sessionId":"s1","message":"hello"}"#,
            &card,
            &mut store,
        );
        assert_eq!(status, 201);
        let task: A2aTask = serde_json::from_slice(&body).unwrap();
        assert_eq!(task.id, "t1");
        assert_eq!(task.session_id, "s1");
        assert_eq!(task.state, TaskState::Submitted);
        assert_eq!(task.messages[0].role, "user");
        assert_eq!(task.messages[0].parts, vec!["hello"]);

        let (status, body) =
            handle_a2a_request_with_store("GET", "/tasks/t1", &[], &card, &mut store);
        assert_eq!(status, 200);
        let fetched: A2aTask = serde_json::from_slice(&body).unwrap();
        assert_eq!(fetched, task);

        let (status, _) =
            handle_a2a_request_with_store("GET", "/tasks/missing", &[], &card, &mut store);
        assert_eq!(status, 404);

        // Generated id, structured message, query string ignored.
        let (status, body) = handle_a2a_request_with_store(
            "POST",
            "/tasks?foo=bar",
            br#"{"message":{"role":"agent","parts":[{"text":"a"},"b"]}}"#,
            &card,
            &mut store,
        );
        assert_eq!(status, 201);
        let generated: A2aTask = serde_json::from_slice(&body).unwrap();
        assert!(generated.id.starts_with("task-"));
        assert_eq!(generated.messages[0].role, "agent");
        assert_eq!(generated.messages[0].parts, vec!["a", "b"]);
    }

    #[test]
    fn handler_rejects_bad_requests() {
        let card = sample_card();
        let mut store = TaskStore::new();

        assert_eq!(
            handle_a2a_request_with_store("POST", "/tasks", b"nope", &card, &mut store).0,
            400
        );
        assert_eq!(
            handle_a2a_request_with_store("POST", "/tasks", b"{}", &card, &mut store).0,
            400
        );
        assert_eq!(
            handle_a2a_request_with_store("POST", "/tasks", br#"{"message":7}"#, &card, &mut store)
                .0,
            400
        );
        assert_eq!(
            handle_a2a_request_with_store(
                "POST",
                "/tasks",
                br#"{"id":"bad/id","message":"x"}"#,
                &card,
                &mut store
            )
            .0,
            400
        );
        let huge = vec![b' '; MAX_BODY_BYTES + 1];
        assert_eq!(
            handle_a2a_request_with_store("POST", "/tasks", &huge, &card, &mut store).0,
            413
        );
        assert_eq!(
            handle_a2a_request_with_store("DELETE", "/tasks", &[], &card, &mut store).0,
            405
        );
        assert_eq!(
            handle_a2a_request_with_store(
                "POST",
                "/.well-known/agent.json",
                &[],
                &card,
                &mut store
            )
            .0,
            405
        );
        assert_eq!(
            handle_a2a_request_with_store("GET", "/other", &[], &card, &mut store).0,
            404
        );

        // Store full -> 507 for a new id.
        let mut tiny = TaskStore::with_limit(1);
        assert_eq!(
            handle_a2a_request_with_store(
                "POST",
                "/tasks",
                br#"{"id":"one","message":"x"}"#,
                &card,
                &mut tiny
            )
            .0,
            201
        );
        assert_eq!(
            handle_a2a_request_with_store(
                "POST",
                "/tasks",
                br#"{"id":"two","message":"x"}"#,
                &card,
                &mut tiny
            )
            .0,
            507
        );
    }

    #[test]
    fn handler_global_store_roundtrips() {
        let card = sample_card();
        let (status, _) = handle_a2a_request(
            "POST",
            "/tasks",
            br#"{"id":"global-task-1","message":"hi"}"#,
            &card,
        );
        assert_eq!(status, 201);
        let (status, body) = handle_a2a_request("GET", "/tasks/global-task-1", &[], &card);
        assert_eq!(status, 200);
        let task: A2aTask = serde_json::from_slice(&body).unwrap();
        assert_eq!(task.id, "global-task-1");
    }

    #[test]
    fn task_state_serializes_kebab_case() {
        let value = serde_json::to_value(TaskState::InputRequired).unwrap();
        assert_eq!(value, json!("input-required"));
        let parsed: TaskState = serde_json::from_value(json!("canceled")).unwrap();
        assert_eq!(parsed, TaskState::Canceled);
    }
}
