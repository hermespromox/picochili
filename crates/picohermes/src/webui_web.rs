//! Web UI daemon wiring: adapts [`ReadOnlyTurnRunner`] to
//! `pico_ext::webui::WebChatBackend` and builds the configured `WebUi`.

use std::sync::Arc;

use pico_ext::webui::{WebChatBackend, WebUi, WebUiConfig};

use crate::config::Config;
use crate::turn_runner::ReadOnlyTurnRunner;

/// Default prompt cap used by the web UI (matches the v12 contract).
pub const DEFAULT_MAX_PROMPT_BYTES: usize = 4096;
/// Default reply cap used by the web UI (matches the v12 contract).
pub const DEFAULT_MAX_REPLY_BYTES: usize = 32_768;

/// `WebChatBackend` implementation running a bounded one-shot read-only turn.
pub struct TurnWebChatBackend {
    runner: Arc<dyn ReadOnlyTurnRunner>,
}

impl TurnWebChatBackend {
    pub fn new(runner: Arc<dyn ReadOnlyTurnRunner>) -> Self {
        Self { runner }
    }
}

impl WebChatBackend for TurnWebChatBackend {
    fn reply(&self, prompt: &str) -> Result<String, String> {
        self.runner.run(prompt)
    }
}

/// Translate `[webui]` config + resolved secret into the crate config.
pub fn webui_config(config: &Config, secret: String) -> WebUiConfig {
    WebUiConfig {
        enabled: config.webui.enabled,
        bind: config.webui.bind.clone(),
        path: config.webui.path.clone(),
        secret,
        title: config.webui.title.clone(),
        max_prompt_bytes: DEFAULT_MAX_PROMPT_BYTES,
        max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
    }
}

/// Build the `WebUi` handler backed by a read-only one-shot turn runner.
pub fn build_webui(config: &Config, secret: String, runner: Arc<dyn ReadOnlyTurnRunner>) -> WebUi {
    let backend: Arc<dyn WebChatBackend> = Arc::new(TurnWebChatBackend::new(runner));
    WebUi::new(webui_config(config, secret), backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pico_wire::webhook::{WebhookHandler, WebhookRequest};
    use serde_json::Value;
    use std::path::Path;

    struct FakeRunner;

    impl ReadOnlyTurnRunner for FakeRunner {
        fn run(&self, prompt: &str) -> Result<String, String> {
            if prompt == "fail" {
                Err("backend failed".to_string())
            } else {
                Ok(format!("fake reply: {prompt}"))
            }
        }
    }

    fn config() -> Config {
        let root = Path::new("/tmp/pico-webui-test");
        let text = format!(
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
[webui]
enabled = true
secret_file = "/etc/webui-secret"
title = "Test UI"
"#,
            root.join("data").display(),
            root.join("work").display()
        );
        Config::parse_str(&text).expect("config")
    }

    #[test]
    fn backend_adapter_delegates_to_runner() {
        let backend = TurnWebChatBackend::new(Arc::new(FakeRunner));
        assert_eq!(backend.reply("hello").unwrap(), "fake reply: hello");
        assert!(backend.reply("fail").is_err());
    }

    #[test]
    fn webui_config_maps_fields_and_defaults() {
        let config = config();
        let ui = webui_config(&config, "top-secret".to_string());
        assert!(ui.enabled);
        assert_eq!(ui.bind, "127.0.0.1:8790");
        assert_eq!(ui.path, "/");
        assert_eq!(ui.title, "Test UI");
        assert_eq!(ui.secret, "top-secret");
        assert_eq!(ui.max_prompt_bytes, 4096);
        assert_eq!(ui.max_reply_bytes, 32768);
    }

    #[test]
    fn fake_backend_wired_through_webui_respond() {
        let config = config();
        let ui = build_webui(&config, "secret".to_string(), Arc::new(FakeRunner));
        let req = WebhookRequest {
            method: "POST".to_string(),
            path: "/api/chat".to_string(),
            headers: Vec::new(),
            body: br#"{"prompt":"ping"}"#.to_vec(),
        };
        let response = ui.respond(&req);
        assert_eq!(response.status, 200);
        let value: Value = serde_json::from_slice(&response.body).expect("json");
        assert_eq!(value["reply"], "fake reply: ping");
    }
}
