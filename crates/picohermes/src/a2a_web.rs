//! Daemon A2A endpoint wired into `pico_wire::webhook::WebhookHandler`.
//!
//! Path mapping from the configured webhook base path `{path}` (default
//! `/a2a`) to the transport-agnostic A2A routes:
//!
//! * `GET {path}` (or `{path}/`, `{path}/api/agent.json`) -> `GET /.well-known/agent.json`
//! * `POST {path}/tasks` (also `{path}tasks`) -> `POST /tasks`
//! * `GET {path}/tasks/{id}` (also `{path}tasks/{id}`) -> `GET /tasks/{id}`
//!
//! When `[a2a] run_turn = true`, task creation runs a bounded, read-only model
//! turn for the incoming message and completes the task with the reply.

use std::sync::{Arc, Mutex};

use pico_ext::a2a::{
    handle_a2a_request_with_store, A2aTask, AgentCard, AgentSkill, Message, TaskState, TaskStore,
};
use pico_wire::webhook::{WebhookHandler, WebhookRequest, WebhookResponse};
use serde_json::Value;

use crate::config::{A2aConfig, Config};
use crate::turn_runner::ReadOnlyTurnRunner;

/// Maximum reply bytes stored on a completed A2A task.
pub const MAX_A2A_REPLY_BYTES: usize = 32 * 1024;

/// Build the advertised A2A agent card from `[a2a]` config.
pub fn agent_card(cfg: &A2aConfig) -> AgentCard {
    AgentCard {
        name: cfg.name.clone(),
        description: cfg.description.clone(),
        url: cfg.url.clone(),
        version: cfg.version.clone(),
        capabilities: Vec::new(),
        default_input_modes: vec!["text/plain".to_string()],
        default_output_modes: vec!["text/plain".to_string()],
        skills: cfg
            .skills
            .iter()
            .map(|skill| AgentSkill {
                id: skill.id.clone(),
                name: skill.name.clone(),
                description: skill.description.clone(),
            })
            .collect(),
    }
}

/// Webhook handler serving A2A card/task routes.
pub struct A2aWebhookHandler {
    card: AgentCard,
    path: String,
    store: Mutex<TaskStore>,
    runner: Option<Arc<dyn ReadOnlyTurnRunner>>,
}

impl A2aWebhookHandler {
    pub fn new(config: &Config, runner: Option<Arc<dyn ReadOnlyTurnRunner>>) -> Self {
        Self::with_parts(
            agent_card(&config.a2a),
            config.a2a.path.clone(),
            TaskStore::new(),
            runner,
        )
    }

    pub fn with_parts(
        card: AgentCard,
        path: String,
        store: TaskStore,
        runner: Option<Arc<dyn ReadOnlyTurnRunner>>,
    ) -> Self {
        Self {
            card,
            path,
            store: Mutex::new(store),
            runner,
        }
    }

    pub fn card(&self) -> &AgentCard {
        &self.card
    }

    /// Map an inbound webhook path to an A2A protocol path.
    pub fn route(&self, request_path: &str) -> Option<String> {
        let base = self.path.trim_end_matches('/');
        let route_path = request_path
            .split(['?', '#'])
            .next()
            .unwrap_or(request_path);
        if route_path == base
            || route_path == format!("{base}/")
            || route_path == format!("{base}/.well-known/agent.json")
            || route_path == format!("{base}api/agent.json")
            || route_path == format!("{base}/api/agent.json")
        {
            return Some("/.well-known/agent.json".to_string());
        }
        if route_path == format!("{base}/tasks") || route_path == format!("{base}tasks") {
            return Some("/tasks".to_string());
        }
        for prefix in [format!("{base}/tasks/"), format!("{base}tasks/")] {
            if let Some(id) = route_path.strip_prefix(&prefix) {
                if !id.is_empty() {
                    return Some(format!("/tasks/{id}"));
                }
            }
        }
        None
    }

    fn response_from_json(status: u16, body: &[u8]) -> WebhookResponse {
        match serde_json::from_slice::<Value>(body) {
            Ok(value) => WebhookResponse::json_body(status, &value),
            Err(_) => WebhookResponse::text(status, String::from_utf8_lossy(body).into_owned()),
        }
    }

    fn handle_route(&self, req: &WebhookRequest) -> WebhookResponse {
        let Some(route) = self.route(&req.path) else {
            return WebhookResponse::json(404);
        };
        let method = req.method.trim().to_ascii_uppercase();
        let (status, body) = {
            let mut store = self
                .store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            handle_a2a_request_with_store(&method, &route, &req.body, &self.card, &mut store)
        };
        let mut response = Self::response_from_json(status, &body);

        if status == 201 && route == "/tasks" && method == "POST" {
            if let Some(runner) = &self.runner {
                let task: A2aTask = match serde_json::from_slice(&body) {
                    Ok(task) => task,
                    Err(_) => return response,
                };
                let prompt = task_prompt(&task);
                let result = if prompt.trim().is_empty() {
                    Err("task message is empty".to_string())
                } else {
                    runner.run(&prompt)
                };
                if let Some(updated) = self.complete_task(&task.id, result) {
                    if let Ok(bytes) = serde_json::to_vec(&updated) {
                        response = Self::response_from_json(status, &bytes);
                    }
                }
            }
        }
        response
    }

    fn complete_task(&self, id: &str, result: Result<String, String>) -> Option<A2aTask> {
        let mut store = self
            .store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut task = store.get(id)?.clone();
        let _ = task.transition(TaskState::Working);
        match result {
            Ok(reply) => {
                let reply = truncate_utf8(&reply, MAX_A2A_REPLY_BYTES).to_string();
                task.messages.push(Message {
                    role: "agent".to_string(),
                    parts: vec![reply],
                });
                let _ = task.transition(TaskState::Completed);
            }
            Err(err) => {
                task.messages.push(Message {
                    role: "agent".to_string(),
                    parts: vec![
                        truncate_utf8(&format!("turn failed: {err}"), MAX_A2A_REPLY_BYTES)
                            .to_string(),
                    ],
                });
                let _ = task.transition(TaskState::Failed);
            }
        }
        let _ = store.put(task.clone());
        Some(task)
    }
}

fn task_prompt(task: &A2aTask) -> String {
    let mut parts = Vec::new();
    for message in task.messages.iter().rev() {
        if message.role == "user" || message.role.is_empty() {
            for part in &message.parts {
                parts.push(part.clone());
            }
            if !parts.is_empty() {
                break;
            }
        }
    }
    parts.join("\n")
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl WebhookHandler for A2aWebhookHandler {
    fn handle(&self, req: &WebhookRequest) -> Result<u16, String> {
        let response = self.respond(req);
        if (100..=599).contains(&response.status) {
            Ok(response.status)
        } else {
            Err("A2A handler returned an invalid status code".to_string())
        }
    }

    fn respond(&self, req: &WebhookRequest) -> WebhookResponse {
        self.handle_route(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::path::Path;

    struct EchoRunner;

    impl ReadOnlyTurnRunner for EchoRunner {
        fn run(&self, prompt: &str) -> Result<String, String> {
            if prompt.contains("fail") {
                Err("boom".to_string())
            } else {
                Ok(format!("reply: {prompt}"))
            }
        }
    }

    fn config_text(root: &Path, run_turn: bool) -> String {
        format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/token"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[a2a]
enabled = true
secret_file = "/etc/a2a-secret"
run_turn = {}
[[a2a.skills]]
id = "chat"
name = "Chat"
description = "Answer questions"
"#,
            root.join("data").display(),
            root.join("work").display(),
            run_turn
        )
    }

    fn handler(run_turn: bool, runner: Option<Arc<dyn ReadOnlyTurnRunner>>) -> A2aWebhookHandler {
        let config = Config::parse_str(&config_text(Path::new("/tmp/pico-a2a-test"), run_turn))
            .expect("config");
        assert_eq!(config.a2a.path, "/a2a");
        A2aWebhookHandler::new(&config, runner)
    }

    fn request(method: &str, path: &str, body: &str) -> WebhookRequest {
        WebhookRequest {
            method: method.to_string(),
            path: path.to_string(),
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn json(response: &WebhookResponse) -> Value {
        serde_json::from_slice(&response.body).expect("json body")
    }

    #[test]
    fn routes_card_and_tasks_through_fake_handler() {
        let h = handler(false, None);
        let card = h.respond(&request("GET", "/a2a", ""));
        assert_eq!(card.status, 200);
        let value = json(&card);
        assert_eq!(value["name"], "PicoHermes");
        assert_eq!(value["skills"][0]["id"], "chat");

        let alias = h.respond(&request("GET", "/a2a/api/agent.json", ""));
        assert_eq!(alias.status, 200);

        let created = h.respond(&request(
            "POST",
            "/a2a/tasks",
            r#"{"id":"t1","sessionId":"s1","message":"hello"}"#,
        ));
        assert_eq!(created.status, 201);
        let task = json(&created);
        assert_eq!(task["id"], "t1");
        assert_eq!(task["state"], "submitted");

        let fetched = h.respond(&request("GET", "/a2a/tasks/t1", ""));
        assert_eq!(fetched.status, 200);
        assert_eq!(json(&fetched)["sessionId"], "s1");

        let missing = h.respond(&request("GET", "/a2a/tasks/nope", ""));
        assert_eq!(missing.status, 404);
        let unknown = h.respond(&request("GET", "/other", ""));
        assert_eq!(unknown.status, 404);
        let method = h.respond(&request("GET", "/a2a/tasks", ""));
        assert_eq!(method.status, 405);
        let bad = h.respond(&request("POST", "/a2a/tasks", "not json"));
        assert_eq!(bad.status, 400);
    }

    #[test]
    fn run_turn_completes_task_with_reply() {
        let h = handler(true, Some(Arc::new(EchoRunner)));
        let created = h.respond(&request(
            "POST",
            "/a2a/tasks",
            r#"{"id":"t2","message":["part one","part two"]}"#,
        ));
        assert_eq!(created.status, 201);
        let task = json(&created);
        assert_eq!(task["state"], "completed");
        assert_eq!(task["messages"][1]["role"], "agent");
        assert_eq!(task["messages"][1]["parts"][0], "reply: part one\npart two");

        let failed = h.respond(&request(
            "POST",
            "/a2a/tasks",
            r#"{"id":"t3","message":"please fail"}"#,
        ));
        assert_eq!(failed.status, 201);
        let task = json(&failed);
        assert_eq!(task["state"], "failed");
        assert!(task["messages"][1]["parts"][0]
            .as_str()
            .unwrap()
            .contains("boom"));
    }

    #[test]
    fn handle_fallback_reports_status_only() {
        let h = handler(false, None);
        let status = h.handle(&request("GET", "/a2a", "")).unwrap();
        assert_eq!(status, 200);
        assert_eq!(h.handle(&request("GET", "/other", "")).unwrap(), 404);
    }
}
