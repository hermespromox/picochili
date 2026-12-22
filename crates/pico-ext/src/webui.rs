//! Optional single-page web chat UI served through `pico_wire::webhook`.
//!
//! The UI is a single self-contained HTML page (inline CSS and JavaScript,
//! no CDN and no external requests). The webhook server enforces
//! authentication (`x-pico-secret` header or `?secret=` query); the page reads
//! `?secret=` from the current location, keeps it in a JavaScript variable,
//! and sends it as the `x-pico-secret` header on chat requests.
//!
//! Plain HTTP on loopback is for local use only; expose this through a
//! TLS-terminating reverse proxy if it must reach beyond the local machine.
//!
//! Routes handled by [`WebUi`] (relative to [`WebUiConfig::path`]):
//!
//! * `GET {path}` — the chat page (200 `text/html`);
//! * `POST {path}api/chat` — JSON `{ "prompt": "..." }` → 200
//!   `{ "reply": "..." }` (502 on backend error, 413 prompt too large,
//!   400 bad JSON or empty prompt);
//! * anything else — 404, or 405 for an unsupported method/route combination.

use std::fmt;
use std::sync::Arc;

use pico_wire::webhook::{WebhookConfig, WebhookHandler, WebhookRequest, WebhookResponse};
use serde_json::Value;

/// Default listen address (loopback only).
pub const DEFAULT_BIND: &str = "127.0.0.1:8790";
/// Default mount path.
pub const DEFAULT_PATH: &str = "/";
/// Default page title.
pub const DEFAULT_TITLE: &str = "PicoHermes";
/// Default accepted prompt size in bytes.
pub const DEFAULT_MAX_PROMPT_BYTES: usize = 4096;
/// Default accepted reply size in bytes.
pub const DEFAULT_MAX_REPLY_BYTES: usize = 32_768;
/// Upper bound on the rendered single-page UI HTML (24 KiB).
pub const MAX_PAGE_BYTES: usize = 24 * 1024;

/// Configuration for [`WebUi`].
#[derive(Clone, PartialEq, Eq)]
pub struct WebUiConfig {
    /// Whether the daemon should serve the web UI.
    pub enabled: bool,
    /// Listen address, e.g. `127.0.0.1:8790`.
    pub bind: String,
    /// Base path, e.g. `/` (the chat API lives at `{path}api/chat`).
    pub path: String,
    /// Shared secret required by the webhook server.
    pub secret: String,
    /// Page title shown in the browser tab and header.
    pub title: String,
    /// Maximum accepted prompt size in bytes.
    pub max_prompt_bytes: usize,
    /// Maximum reply size in bytes (longer replies are truncated with a marker).
    pub max_reply_bytes: usize,
}

impl Default for WebUiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: DEFAULT_BIND.to_owned(),
            path: DEFAULT_PATH.to_owned(),
            secret: String::new(),
            title: DEFAULT_TITLE.to_owned(),
            max_prompt_bytes: DEFAULT_MAX_PROMPT_BYTES,
            max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
        }
    }
}

impl fmt::Debug for WebUiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebUiConfig")
            .field("enabled", &self.enabled)
            .field("bind", &self.bind)
            .field("path", &self.path)
            .field("secret", &"<redacted>")
            .field("title", &self.title)
            .field("max_prompt_bytes", &self.max_prompt_bytes)
            .field("max_reply_bytes", &self.max_reply_bytes)
            .finish()
    }
}

/// Chat backend invoked for each accepted prompt.
pub trait WebChatBackend: Send + Sync {
    /// Produce a reply for `prompt` or return an error message.
    fn reply(&self, prompt: &str) -> Result<String, String>;
}

/// Web UI handler implementing [`WebhookHandler`].
pub struct WebUi {
    config: WebUiConfig,
    backend: Arc<dyn WebChatBackend>,
}

impl WebUi {
    /// Build a web UI handler from a configuration and a chat backend.
    pub fn new(config: WebUiConfig, backend: Arc<dyn WebChatBackend>) -> Self {
        Self { config, backend }
    }

    /// The configuration this UI was built with.
    pub fn config(&self) -> &WebUiConfig {
        &self.config
    }

    /// Path of the chat API endpoint (`{path}api/chat`).
    pub fn chat_path(&self) -> String {
        format!("{}api/chat", self.config.path)
    }

    /// Render the single-page HTML chat UI.
    pub fn page_html(&self) -> String {
        render_page(&self.config.title, &self.chat_path())
    }

    /// Webhook server configuration matching this UI (bind, path, secret and a
    /// body limit large enough for a maximum-size prompt plus JSON overhead).
    pub fn webhook_config(&self) -> WebhookConfig {
        WebhookConfig {
            bind: self.config.bind.clone(),
            path: self.config.path.clone(),
            secret: self.config.secret.clone(),
            max_body: self.config.max_prompt_bytes.saturating_add(1024).max(1024),
            ..WebhookConfig::default()
        }
    }

    fn error(status: u16, message: &str) -> WebhookResponse {
        WebhookResponse::json_body(status, &serde_json::json!({ "error": message }))
    }

    fn handle_chat(&self, req: &WebhookRequest) -> WebhookResponse {
        let value: Value = match serde_json::from_slice(&req.body) {
            Ok(value) => value,
            Err(_) => return Self::error(400, "invalid JSON body"),
        };
        let Some(prompt) = value.get("prompt").and_then(Value::as_str) else {
            return Self::error(400, "missing string field 'prompt'");
        };
        if prompt.len() > self.config.max_prompt_bytes {
            return Self::error(413, "prompt too large");
        }
        if prompt.trim().is_empty() {
            return Self::error(400, "prompt must not be empty");
        }
        match self.backend.reply(prompt) {
            Ok(reply) => {
                let reply = truncate_with_marker(&reply, self.config.max_reply_bytes);
                WebhookResponse::json_body(200, &serde_json::json!({ "reply": reply }))
            }
            Err(message) => {
                let message = truncate_with_marker(&message, self.config.max_reply_bytes);
                WebhookResponse::json_body(502, &serde_json::json!({ "error": message }))
            }
        }
    }
}

impl WebhookHandler for WebUi {
    fn handle(&self, _req: &WebhookRequest) -> Result<u16, String> {
        // Routing is handled in `respond`; callers should not rely on this.
        Ok(404)
    }

    fn respond(&self, req: &WebhookRequest) -> WebhookResponse {
        let method = req.method.as_str();
        if method != "GET" && method != "POST" {
            return Self::error(405, "method not allowed");
        }
        let chat_path = self.chat_path();
        if req.path == self.config.path {
            if method == "GET" {
                return WebhookResponse::html(200, self.page_html());
            }
            return Self::error(405, "method not allowed");
        }
        if req.path == chat_path {
            if method == "POST" {
                return self.handle_chat(req);
            }
            return Self::error(405, "method not allowed");
        }
        Self::error(404, "not found")
    }
}

/// Escape text for safe inclusion in HTML element content or a quoted
/// attribute value.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Truncate `text` to at most `max_bytes` bytes on a UTF-8 boundary, appending
/// a `[truncated]` marker when the text had to be cut.
pub fn truncate_with_marker(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const MARKER: &str = "\n[truncated]";
    if max_bytes <= MARKER.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let mut end = max_bytes - MARKER.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(MARKER);
    out
}

fn render_page(title: &str, chat_path: &str) -> String {
    let title_html = escape_html(title);
    let chat_path_js =
        serde_json::to_string(chat_path).unwrap_or_else(|_| "\"/api/chat\"".to_owned());
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title_html}</title>
<style>
*{{box-sizing:border-box}}
body{{margin:0;font-family:system-ui,-apple-system,"Segoe UI",sans-serif;background:#0f1115;color:#e6e8ee;display:flex;flex-direction:column;min-height:100vh}}
header{{padding:.75rem 1rem;border-bottom:1px solid #262b36;font-weight:600}}
header h1{{margin:0;font-size:1.05rem}}
#log{{flex:1;overflow-y:auto;padding:1rem;display:flex;flex-direction:column;gap:.6rem}}
.msg{{max-width:80%;padding:.55rem .75rem;border-radius:.6rem;white-space:pre-wrap;word-wrap:break-word;line-height:1.4}}
.msg.user{{align-self:flex-end;background:#2b5cd9;color:#fff}}
.msg.bot{{align-self:flex-start;background:#1c2029;border:1px solid #2a3040}}
.msg.error{{align-self:flex-start;background:#3a1d1d;border:1px solid #6b2b2b;color:#f3b4b4}}
#composer{{display:flex;gap:.5rem;padding:.75rem 1rem;border-top:1px solid #262b36}}
#prompt{{flex:1;resize:vertical;min-height:2.4rem;max-height:10rem;padding:.55rem .7rem;border-radius:.5rem;border:1px solid #2a3040;background:#151922;color:inherit;font:inherit}}
#send{{padding:.55rem 1rem;border:0;border-radius:.5rem;background:#2b5cd9;color:#fff;font:inherit;cursor:pointer}}
#send:disabled{{opacity:.5;cursor:default}}
</style>
</head>
<body>
<header><h1>{title_html}</h1></header>
<main id="log" aria-live="polite"></main>
<form id="composer">
<textarea id="prompt" rows="2" placeholder="Message..." autocomplete="off"></textarea>
<button id="send" type="submit">Send</button>
</form>
<script>
(function () {{
  'use strict';
  var API = {chat_path_js};
  var SECRET = new URLSearchParams(location.search).get('secret') || '';
  var MAX_HISTORY = 50;
  var log = document.getElementById('log');
  var form = document.getElementById('composer');
  var input = document.getElementById('prompt');
  var send = document.getElementById('send');

  function esc(text) {{
    return String(text).replace(/[&<>"']/g, function (ch) {{
      return {{ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }}[ch];
    }});
  }}

  function add(role, text) {{
    while (log.children.length >= MAX_HISTORY) {{
      log.removeChild(log.firstChild);
    }}
    var item = document.createElement('div');
    item.className = 'msg ' + role;
    item.innerHTML = esc(text).replace(/\n/g, '<br>');
    log.appendChild(item);
    log.scrollTop = log.scrollHeight;
  }}

  form.addEventListener('submit', function (event) {{
    event.preventDefault();
    var prompt = input.value.trim();
    if (!prompt) {{ return; }}
    add('user', prompt);
    input.value = '';
    send.disabled = true;
    fetch(API, {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/json', 'x-pico-secret': SECRET }},
      body: JSON.stringify({{ prompt: prompt }})
    }}).then(function (response) {{
      return response.json().catch(function () {{
        return {{ error: 'HTTP ' + response.status }};
      }});
    }}).then(function (data) {{
      if (data && typeof data.reply === 'string') {{
        add('bot', data.reply);
      }} else {{
        add('error', (data && data.error) ? String(data.error) : 'Request failed');
      }}
    }}).catch(function () {{
      add('error', 'Network error');
    }}).then(function () {{
      send.disabled = false;
      input.focus();
    }});
  }});
}})();
</script>
</body>
</html>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeBackend {
        reply: Result<String, String>,
        seen: Mutex<Vec<String>>,
    }

    impl FakeBackend {
        fn ok(text: &str) -> Self {
            Self {
                reply: Ok(text.to_owned()),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn err(message: &str) -> Self {
            Self {
                reply: Err(message.to_owned()),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn prompts(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl WebChatBackend for FakeBackend {
        fn reply(&self, prompt: &str) -> Result<String, String> {
            self.seen.lock().unwrap().push(prompt.to_owned());
            self.reply.clone()
        }
    }

    fn ui_with(backend: FakeBackend, config: WebUiConfig) -> WebUi {
        WebUi::new(config, Arc::new(backend))
    }

    fn request(method: &str, path: &str, body: &[u8]) -> WebhookRequest {
        WebhookRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            headers: Vec::new(),
            body: body.to_vec(),
        }
    }

    fn json(response: &WebhookResponse) -> Value {
        serde_json::from_slice(&response.body).unwrap()
    }

    #[test]
    fn config_defaults_and_secret_debug_redaction() {
        let config = WebUiConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.bind, "127.0.0.1:8790");
        assert_eq!(config.path, "/");
        assert_eq!(config.secret, "");
        assert_eq!(config.title, "PicoHermes");
        assert_eq!(config.max_prompt_bytes, 4096);
        assert_eq!(config.max_reply_bytes, 32768);

        let with_secret = WebUiConfig {
            secret: "hide-me".to_owned(),
            ..WebUiConfig::default()
        };
        let text = format!("{with_secret:?}");
        assert!(!text.contains("hide-me"));
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn html_contains_title_and_has_no_external_references() {
        let config = WebUiConfig {
            title: "My <Chat>".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("hi"), config);
        let html = ui.page_html();

        assert!(html.contains("<title>My &lt;Chat&gt;</title>"));
        assert!(html.contains("<h1>My &lt;Chat&gt;</h1>"));
        assert!(html.contains("<!doctype html>"));
        assert!(html.len() < MAX_PAGE_BYTES, "page is {} bytes", html.len());

        for forbidden in [
            "http://",
            "https://",
            "//cdn",
            "<link",
            "<script src",
            "@import",
            "url(",
        ] {
            assert!(
                !html.contains(forbidden),
                "page must not contain {forbidden:?}"
            );
        }

        // The page keeps the secret in a JS variable and posts to the chat API
        // with the x-pico-secret header.
        assert!(html.contains("var SECRET = new URLSearchParams(location.search).get('secret')"));
        assert!(html.contains("var API = \"/api/chat\""));
        assert!(html.contains("'x-pico-secret': SECRET"));
        assert!(html.contains("MAX_HISTORY = 50"));
        assert!(html.contains("function esc("));
    }

    #[test]
    fn html_escapes_malicious_title() {
        let config = WebUiConfig {
            title: "<script>alert(1)</script>".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("hi"), config);
        let html = ui.page_html();
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[test]
    fn escape_html_covers_all_special_characters() {
        assert_eq!(
            escape_html("a & b < c > d \" e ' f"),
            "a &amp; b &lt; c &gt; d &quot; e &#39; f"
        );
        assert_eq!(escape_html("plain"), "plain");
        assert_eq!(escape_html(""), "");
    }

    #[test]
    fn get_path_serves_html() {
        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let resp = ui.respond(&request("GET", "/", &[]));
        assert_eq!(resp.status, 200);
        assert!(resp.content_type.starts_with("text/html"));
        assert_eq!(resp.body, ui.page_html().into_bytes());
    }

    #[test]
    fn post_chat_returns_reply_and_passes_prompt_to_backend() {
        let backend = Arc::new(FakeBackend::ok("hello back"));
        let ui = WebUi::new(WebUiConfig::default(), backend.clone());
        let resp = ui.respond(&request("POST", "/api/chat", br#"{"prompt":"hello"}"#));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(json(&resp)["reply"], "hello back");
        assert_eq!(backend.prompts(), vec!["hello".to_owned()]);
    }

    #[test]
    fn chat_path_follows_configured_mount_path() {
        let config = WebUiConfig {
            path: "/ui/".to_owned(),
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("ok"), config);
        assert_eq!(ui.chat_path(), "/ui/api/chat");
        let resp = ui.respond(&request("GET", "/ui/", &[]));
        assert_eq!(resp.status, 200);
        let resp = ui.respond(&request("POST", "/ui/api/chat", br#"{"prompt":"x"}"#));
        assert_eq!(resp.status, 200);
        let resp = ui.respond(&request("POST", "/ui/", br#"{"prompt":"x"}"#));
        assert_eq!(resp.status, 405);
    }

    #[test]
    fn bad_json_and_empty_prompt_get_400() {
        let backend = Arc::new(FakeBackend::ok("never"));
        let ui = WebUi::new(WebUiConfig::default(), backend.clone());
        for body in [
            &b"not json"[..],
            &b"[]"[..],
            &b"{}"[..],
            &br#"{"prompt":7}"#[..],
            &br#"{"prompt":"   "}"#[..],
            &br#"{"prompt":""}"#[..],
            &b""[..],
        ] {
            let resp = ui.respond(&request("POST", "/api/chat", body));
            assert_eq!(
                resp.status,
                400,
                "body: {:?}",
                String::from_utf8_lossy(body)
            );
            assert!(json(&resp).get("error").is_some());
        }
        assert!(backend.prompts().is_empty());
    }

    #[test]
    fn oversized_prompt_gets_413_without_calling_backend() {
        let backend = Arc::new(FakeBackend::ok("never"));
        let config = WebUiConfig {
            max_prompt_bytes: 8,
            ..WebUiConfig::default()
        };
        let ui = WebUi::new(config, backend.clone());

        let body = serde_json::json!({ "prompt": "123456789" }).to_string();
        let resp = ui.respond(&request("POST", "/api/chat", body.as_bytes()));
        assert_eq!(resp.status, 413);
        assert!(json(&resp).get("error").is_some());

        // Exactly at the limit is accepted.
        let body = serde_json::json!({ "prompt": "12345678" }).to_string();
        let resp = ui.respond(&request("POST", "/api/chat", body.as_bytes()));
        assert_eq!(resp.status, 200);
        assert!(backend.prompts().is_empty() || backend.prompts().len() == 1);
    }

    #[test]
    fn backend_error_becomes_502_json() {
        let ui = ui_with(
            FakeBackend::err("upstream exploded"),
            WebUiConfig::default(),
        );
        let resp = ui.respond(&request("POST", "/api/chat", br#"{"prompt":"hi"}"#));
        assert_eq!(resp.status, 502);
        assert_eq!(resp.content_type, "application/json");
        assert_eq!(json(&resp)["error"], "upstream exploded");
    }

    #[test]
    fn unknown_paths_get_404_and_bad_methods_get_405() {
        let ui = ui_with(FakeBackend::ok("hi"), WebUiConfig::default());
        let resp = ui.respond(&request("GET", "/nope", &[]));
        assert_eq!(resp.status, 404);
        let resp = ui.respond(&request("POST", "/nope", &[]));
        assert_eq!(resp.status, 404);
        let resp = ui.respond(&request("DELETE", "/", &[]));
        assert_eq!(resp.status, 405);
        let resp = ui.respond(&request("PUT", "/api/chat", &[]));
        assert_eq!(resp.status, 405);
        let resp = ui.respond(&request("POST", "/", br#"{"prompt":"x"}"#));
        assert_eq!(resp.status, 405);
        let resp = ui.respond(&request("GET", "/api/chat", &[]));
        assert_eq!(resp.status, 405);
    }

    #[test]
    fn long_reply_is_truncated_with_marker_within_cap() {
        let config = WebUiConfig {
            max_reply_bytes: 32,
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok(&"a".repeat(1000)), config);
        let resp = ui.respond(&request("POST", "/api/chat", br#"{"prompt":"hi"}"#));
        assert_eq!(resp.status, 200);
        let reply = json(&resp)["reply"].as_str().unwrap().to_owned();
        assert!(reply.len() <= 32, "reply len {}", reply.len());
        assert!(reply.ends_with("[truncated]"));
        assert!(reply.starts_with("aaaa"));
    }

    #[test]
    fn truncate_helper_respects_utf8_boundaries() {
        assert_eq!(truncate_with_marker("short", 10), "short");
        let text = "é".repeat(40);
        let cut = truncate_with_marker(&text, 33);
        assert!(cut.len() <= 33);
        assert!(cut.ends_with("[truncated]"));
        assert!(std::str::from_utf8(cut.as_bytes()).is_ok());
        let tiny = truncate_with_marker(&text, 3);
        assert!(tiny.len() <= 3);
        assert!(std::str::from_utf8(tiny.as_bytes()).is_ok());
    }

    #[test]
    fn long_error_is_bounded_too() {
        let config = WebUiConfig {
            max_reply_bytes: 32,
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::err(&"e".repeat(1000)), config);
        let resp = ui.respond(&request("POST", "/api/chat", br#"{"prompt":"hi"}"#));
        assert_eq!(resp.status, 502);
        let message = json(&resp)["error"].as_str().unwrap().to_owned();
        assert!(message.len() <= 32);
        assert!(message.ends_with("[truncated]"));
    }

    #[test]
    fn webhook_config_matches_ui_config() {
        let config = WebUiConfig {
            bind: "127.0.0.1:9999".to_owned(),
            path: "/chat".to_owned(),
            secret: "s".to_owned(),
            max_prompt_bytes: 2048,
            ..WebUiConfig::default()
        };
        let ui = ui_with(FakeBackend::ok("hi"), config);
        let hook = ui.webhook_config();
        assert_eq!(hook.bind, "127.0.0.1:9999");
        assert_eq!(hook.path, "/chat");
        assert_eq!(hook.secret, "s");
        assert!(hook.max_body >= 2048);
    }
}
