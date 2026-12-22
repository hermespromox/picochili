//! `[tools.browser]`: loopback Chrome DevTools Protocol tools
//! (`browser_navigate` / `browser_eval`) built on `pico_ext::cdp::CdpClient`.
//!
//! `ToolExecutor` is synchronous, so each tool call resolves the HTTP CDP
//! endpoint to a WebSocket debugger URL and drives the blocking CDP client on
//! a worker thread.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::str::FromStr;
use std::time::Duration;

use pico_agent::{ToolOutcome, ToolSpec};
use pico_ext::automation::{parse_script, run_steps, Limits};
use pico_ext::cdp::{parse_targets, parse_version, CdpClient};
use serde_json::json;

use crate::config::BrowserToolsConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CDP_HTTP_BYTES: usize = 1024 * 1024;
const MAX_URL_BYTES: usize = 8192;
const MAX_EXPRESSION_BYTES: usize = 64 * 1024;
const MAX_SCRIPT_BYTES: usize = 8192;

/// Chromium CDP tools configuration wrapper.
#[derive(Debug, Clone)]
pub struct BrowserTools {
    config: BrowserToolsConfig,
}

impl BrowserTools {
    pub fn new(config: BrowserToolsConfig) -> Self {
        Self { config }
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec::new(
                "browser_navigate",
                "Navigate a loopback Chrome DevTools page and return its visible text.",
                json!({
                    "type": "object",
                    "properties": {
                        "url": {"type": "string", "description": "URL to navigate to"}
                    },
                    "required": ["url"],
                    "additionalProperties": false
                }),
            ),
            ToolSpec::new(
                "browser_eval",
                "Evaluate a JavaScript expression in the loopback Chrome DevTools page.",
                json!({
                    "type": "object",
                    "properties": {
                        "expression": {"type": "string", "description": "JavaScript expression"}
                    },
                    "required": ["expression"],
                    "additionalProperties": false
                }),
            ),
            ToolSpec::new(
                "browser_run",
                "Run a bounded multi-step browser automation script over the loopback Chrome DevTools page.",
                json!({
                    "type": "object",
                    "properties": {
                        "steps": {
                            "description": "JSON array of steps or {\"steps\":[...]} (string or inline JSON, <= 8 KiB)"
                        }
                    },
                    "required": ["steps"],
                    "additionalProperties": false
                }),
            ),
        ]
    }

    pub fn execute(&self, name: &str, arguments_json: &str) -> ToolOutcome {
        if !self.config.enabled {
            return ToolOutcome::Denied("browser tools are not enabled".to_string());
        }
        match name {
            "browser_navigate" => self.execute_navigate(arguments_json),
            "browser_eval" => self.execute_eval(arguments_json),
            "browser_run" => self.execute_run(arguments_json),
            other => ToolOutcome::Err(format!("unknown browser tool `{other}`")),
        }
    }

    fn execute_navigate(&self, arguments_json: &str) -> ToolOutcome {
        let url = match parse_navigate_args(arguments_json) {
            Ok(url) => url,
            Err(err) => return ToolOutcome::Err(err),
        };
        let cdp_url = self.config.cdp_url.clone();
        let max_bytes = self.config.max_text_bytes;
        match run_on_worker(move || {
            let ws = resolve_ws_url(&cdp_url)?;
            let mut client = CdpClient::connect(&ws)?;
            let result = (|| {
                client.page_navigate(&url)?;
                let evaluated = client.runtime_evaluate("document.body.innerText")?;
                extract_eval_text(&evaluated)
            })();
            let _ = client.close();
            let text = result?;
            Ok(bound_utf8(&text, max_bytes))
        }) {
            Ok(text) => ToolOutcome::Ok(text),
            Err(err) => ToolOutcome::Err(format!("browser_navigate failed: {err}")),
        }
    }

    fn execute_eval(&self, arguments_json: &str) -> ToolOutcome {
        let expression = match parse_eval_args(arguments_json) {
            Ok(expression) => expression,
            Err(err) => return ToolOutcome::Err(err),
        };
        let cdp_url = self.config.cdp_url.clone();
        let max_bytes = self.config.max_text_bytes;
        match run_on_worker(move || {
            let ws = resolve_ws_url(&cdp_url)?;
            let mut client = CdpClient::connect(&ws)?;
            let result = (|| {
                let evaluated = client.runtime_evaluate(&expression)?;
                extract_eval_text(&evaluated)
            })();
            let _ = client.close();
            let text = result?;
            Ok(bound_utf8(&text, max_bytes))
        }) {
            Ok(text) => ToolOutcome::Ok(text),
            Err(err) => ToolOutcome::Err(format!("browser_eval failed: {err}")),
        }
    }

    fn execute_run(&self, arguments_json: &str) -> ToolOutcome {
        let script = match parse_run_args(arguments_json) {
            Ok(script) => script,
            Err(err) => return ToolOutcome::Err(err),
        };
        let steps = match parse_script(&script) {
            Ok(steps) => steps,
            Err(err) => return ToolOutcome::Err(format!("browser_run invalid script: {err}")),
        };
        let cdp_url = self.config.cdp_url.clone();
        let limits = Limits {
            max_text_bytes: self.config.max_text_bytes,
            ..Limits::default()
        };
        match run_on_worker(move || {
            let ws = resolve_ws_url(&cdp_url)?;
            let mut client = CdpClient::connect(&ws)?;
            let results = run_steps(&mut client, &steps, &limits);
            let _ = client.close();
            Ok(results)
        }) {
            Ok(results) => {
                let ok = results.iter().all(|result| result.ok);
                let output = json!({"ok": ok, "results": results});
                ToolOutcome::Ok(output.to_string())
            }
            Err(err) => ToolOutcome::Err(format!("browser_run failed: {err}")),
        }
    }
}

fn run_on_worker<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let handle = std::thread::spawn(work);
    handle
        .join()
        .map_err(|_| "browser worker thread panicked".to_string())?
}

fn parse_single_string_arg(
    arguments_json: &str,
    field: &str,
    max_bytes: usize,
    empty_message: &str,
) -> Result<String, String> {
    if arguments_json.len() > pico_tools::schema::MAX_ARGS_BYTES {
        return Err(format!(
            "arguments are {} bytes, limit is {}",
            arguments_json.len(),
            pico_tools::schema::MAX_ARGS_BYTES
        ));
    }
    let value: serde_json::Value = serde_json::from_str(arguments_json)
        .map_err(|err| format!("invalid JSON arguments: {err}"))?;
    let Some(object) = value.as_object() else {
        return Err("arguments must be a JSON object".to_string());
    };
    for key in object.keys() {
        if key != field {
            return Err(format!("unknown field `{key}`"));
        }
    }
    let Some(raw) = object.get(field).and_then(serde_json::Value::as_str) else {
        return Err(format!("missing string field `{field}`"));
    };
    if raw.trim().is_empty() {
        return Err(empty_message.to_string());
    }
    if raw.contains('\0') {
        return Err(format!("`{field}` must not contain NUL"));
    }
    if raw.len() > max_bytes {
        return Err(format!(
            "`{field}` is {} bytes, limit is {max_bytes}",
            raw.len()
        ));
    }
    Ok(raw.to_string())
}

pub fn parse_navigate_args(arguments_json: &str) -> Result<String, String> {
    parse_single_string_arg(
        arguments_json,
        "url",
        MAX_URL_BYTES,
        "browser_navigate `url` must not be empty",
    )
}

pub fn parse_eval_args(arguments_json: &str) -> Result<String, String> {
    parse_single_string_arg(
        arguments_json,
        "expression",
        MAX_EXPRESSION_BYTES,
        "browser_eval `expression` must not be empty",
    )
}

pub fn parse_run_args(arguments_json: &str) -> Result<String, String> {
    if arguments_json.len() > pico_tools::schema::MAX_ARGS_BYTES {
        return Err(format!(
            "arguments are {} bytes, limit is {}",
            arguments_json.len(),
            pico_tools::schema::MAX_ARGS_BYTES
        ));
    }
    let value: serde_json::Value = serde_json::from_str(arguments_json)
        .map_err(|err| format!("invalid JSON arguments: {err}"))?;
    let Some(object) = value.as_object() else {
        return Err("arguments must be a JSON object".to_string());
    };
    for key in object.keys() {
        if key != "steps" {
            return Err(format!("unknown field `{key}`"));
        }
    }
    let Some(raw) = object.get("steps") else {
        return Err("missing required field `steps`".to_string());
    };
    let script = match raw {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => raw.to_string(),
        _ => return Err("`steps` must be a JSON string, array or object".to_string()),
    };
    if script.trim().is_empty() {
        return Err("browser_run `steps` must not be empty".to_string());
    }
    if script.contains('\0') {
        return Err("`steps` must not contain NUL".to_string());
    }
    if script.len() > MAX_SCRIPT_BYTES {
        return Err(format!(
            "`steps` is {} bytes, limit is {MAX_SCRIPT_BYTES}",
            script.len()
        ));
    }
    Ok(script)
}

fn bound_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const MARKER: char = '…';
    let budget = max_bytes.saturating_sub(MARKER.len_utf8());
    if budget == 0 {
        return String::new();
    }
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push(MARKER);
    out
}

fn extract_eval_text(result: &serde_json::Value) -> Result<String, String> {
    if let Some(exception) = result.get("exceptionDetails") {
        let message = exception
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("JavaScript evaluation threw");
        return Err(format!("JavaScript exception: {message}"));
    }
    let remote = result.get("result").unwrap_or(result);
    match remote.get("value") {
        Some(serde_json::Value::String(text)) => Ok(text.clone()),
        Some(other) => Ok(other.to_string()),
        None => match remote.get("type").and_then(serde_json::Value::as_str) {
            Some("undefined") => Ok(String::new()),
            _ => Ok(remote.to_string()),
        },
    }
}

struct HttpUrl {
    host: String,
    port: u16,
    base_path: String,
}

fn parse_loopback_http_url(url: &str) -> Result<HttpUrl, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "CDP URL must be http:// or ws://".to_string())?;
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid CDP URL authority".to_string());
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(close) = after_bracket.find(']') else {
            return Err("unterminated IPv6 host in CDP URL".to_string());
        };
        let host = after_bracket[..close].to_string();
        let remainder = &after_bracket[close + 1..];
        let port = if remainder.is_empty() {
            80
        } else if let Some(port) = remainder.strip_prefix(':') {
            port.parse::<u16>()
                .map_err(|_| format!("invalid CDP port '{port}'"))?
        } else {
            return Err("invalid authority in CDP URL".to_string());
        };
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err("IPv6 hosts must be enclosed in brackets".to_string());
        }
        (
            host.to_string(),
            port.parse::<u16>()
                .map_err(|_| format!("invalid CDP port '{port}'"))?,
        )
    } else {
        (authority.to_string(), 80)
    };
    if port == 0 {
        return Err("CDP port 0 is invalid".to_string());
    }
    let is_loopback_host = host.eq_ignore_ascii_case("localhost")
        || IpAddr::from_str(&host)
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);
    if !is_loopback_host {
        return Err(format!(
            "refusing non-loopback CDP host '{host}' (loopback only)"
        ));
    }
    let host = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1".to_string()
    } else {
        host
    };
    Ok(HttpUrl {
        host,
        port,
        base_path,
    })
}

fn cdp_http_get(url: &HttpUrl, path: &str) -> Result<Vec<u8>, String> {
    let ip = IpAddr::from_str(&url.host).map_err(|e| format!("invalid CDP host: {e}"))?;
    let addr = SocketAddr::new(ip, url.port);
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("failed to connect to CDP endpoint {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(CONNECT_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECT_TIMEOUT));
    let host_header = if url.host.contains(':') {
        format!("[{}]:{}", url.host, url.port)
    } else {
        format!("{}:{}", url.host, url.port)
    };
    let target = format!("{}{}", url.base_path, path);
    let request = format!(
        "GET {target} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("failed to write CDP discovery request: {e}"))?;
    let _ = stream.flush();
    let mut buf = Vec::new();
    stream
        .take((MAX_CDP_HTTP_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read CDP discovery response: {e}"))?;
    if buf.len() > MAX_CDP_HTTP_BYTES {
        return Err("CDP discovery response exceeds 1 MiB".to_string());
    }
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed CDP discovery response (missing headers)".to_string())?;
    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| "malformed CDP discovery response headers".to_string())?;
    let status_ok = head
        .lines()
        .next()
        .map(|line| {
            let mut parts = line.split(' ');
            let _ = parts.next();
            parts
                .next()
                .and_then(|code| code.parse::<u16>().ok())
                .map(|code| (200..300).contains(&code))
                .unwrap_or(false)
        })
        .unwrap_or(false);
    if !status_ok {
        return Err("CDP discovery request returned a non-2xx status".to_string());
    }
    let content_length = head.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    let body = &buf[header_end + 4..];
    match content_length {
        Some(len) if body.len() >= len => Ok(body[..len].to_vec()),
        Some(len) => Err(format!(
            "truncated CDP discovery response: expected {len} bytes, got {}",
            body.len()
        )),
        None => Ok(body.to_vec()),
    }
}

/// Resolve a configured CDP endpoint (`ws://...` or loopback `http://...`) to a
/// WebSocket debugger URL.
pub fn resolve_ws_url(cdp_url: &str) -> Result<String, String> {
    let trimmed = cdp_url.trim();
    if trimmed.starts_with("ws://") {
        return Ok(trimmed.to_string());
    }
    if trimmed.starts_with("wss://") {
        return Err("wss:// CDP endpoints are not supported (loopback ws:// only)".to_string());
    }
    let http = parse_loopback_http_url(trimmed)?;
    if let Ok(body) = cdp_http_get(&http, "/json/list") {
        let targets = parse_targets(&body);
        if let Some(target) = targets
            .into_iter()
            .find(|target| !target.web_socket_debugger_url.trim().is_empty())
        {
            return Ok(target.web_socket_debugger_url);
        }
    }
    let body = cdp_http_get(&http, "/json/version")?;
    let version = parse_version(&body)?;
    Ok(version.web_socket_debugger_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(enabled: bool) -> BrowserToolsConfig {
        BrowserToolsConfig {
            enabled,
            cdp_url: "http://127.0.0.1:9222".to_string(),
            max_text_bytes: 16_384,
        }
    }

    #[test]
    fn arg_parsing_accepts_valid_and_rejects_bad_arguments() {
        assert_eq!(
            parse_navigate_args(r#"{"url":"https://example.com"}"#).unwrap(),
            "https://example.com"
        );
        assert_eq!(
            parse_eval_args(r#"{"expression":"1 + 1"}"#).unwrap(),
            "1 + 1"
        );
        for bad in [
            r#"{}"#,
            r#"{"url":""}"#,
            r#"{"url":"x","extra":1}"#,
            r#"{"url":7}"#,
            r#"not json"#,
            r#"[]"#,
        ] {
            assert!(parse_navigate_args(bad).is_err(), "accepted {bad}");
        }
        assert!(parse_eval_args(r#"{"expression":"   "}"#).is_err());
        assert!(parse_eval_args(r#"{"url":"x"}"#).is_err());
    }

    #[test]
    fn disabled_browser_tool_denies_execution() {
        let tools = BrowserTools::new(cfg(false));
        match tools.execute("browser_navigate", r#"{"url":"https://example.com"}"#) {
            ToolOutcome::Denied(reason) => assert!(reason.contains("not enabled"), "{reason}"),
            other => panic!("expected denial, got {other:?}"),
        }
        match tools.execute("browser_eval", r#"{"expression":"1"}"#) {
            ToolOutcome::Denied(reason) => assert!(reason.contains("not enabled"), "{reason}"),
            other => panic!("expected denial, got {other:?}"),
        }
        // Specs are still advertised statically, but AgentTools hides them when disabled.
        assert_eq!(tools.specs().len(), 3);
    }

    #[test]
    fn run_args_accept_string_and_inline_json_and_reject_bad_shapes() {
        assert_eq!(
            parse_run_args(r#"{"steps":"[{\"extract_text\":null}]"}"#).unwrap(),
            "[{\"extract_text\":null}]"
        );
        assert_eq!(
            parse_run_args(r#"{"steps":[{"extract_text":null}]}"#).unwrap(),
            r#"[{"extract_text":null}]"#
        );
        assert_eq!(
            parse_run_args(r#"{"steps":{"steps":[{"extract_text":null}]}}"#).unwrap(),
            r#"{"steps":[{"extract_text":null}]}"#
        );
        for bad in [
            r#"{}"#,
            r#"{"steps":""}"#,
            r#"{"steps":"   "}"#,
            r#"{"steps":5}"#,
            r#"{"steps":true}"#,
            r#"{"steps":[],"extra":1}"#,
            r#"{"steps":null}"#,
            r#"not json"#,
            r#"[]"#,
        ] {
            assert!(parse_run_args(bad).is_err(), "accepted {bad}");
        }
        let huge = format!(r#"{{"steps":"{}"}}"#, "x".repeat(8193));
        assert!(parse_run_args(&huge).is_err());
    }

    #[test]
    fn run_rejects_invalid_script_without_network() {
        // Point at an unreachable loopback port: argument/script validation must
        // fail before any connection attempt.
        let mut config = cfg(true);
        config.cdp_url = "ws://127.0.0.1:1/devtools/page/1".to_string();
        let tools = BrowserTools::new(config);
        let outcome = tools.execute("browser_run", r#"{"steps":"[{\"bogus\":{}}]"}"#);
        match outcome {
            ToolOutcome::Err(reason) => {
                assert!(reason.contains("invalid script"), "{reason}")
            }
            other => panic!("expected script error, got {other:?}"),
        }
        let outcome = tools.execute("browser_run", r#"{"steps":"not json"}"#);
        assert!(matches!(outcome, ToolOutcome::Err(_)), "{outcome:?}");
        let outcome = tools.execute("browser_run", r#"{"steps":"[]","extra":1}"#);
        assert!(matches!(outcome, ToolOutcome::Err(_)), "{outcome:?}");
    }

    #[test]
    fn resolve_ws_url_rejects_non_loopback_and_keeps_ws() {
        assert_eq!(
            resolve_ws_url("ws://127.0.0.1:9222/devtools/page/1").unwrap(),
            "ws://127.0.0.1:9222/devtools/page/1"
        );
        assert!(resolve_ws_url("http://example.com:9222").is_err());
        assert!(resolve_ws_url("https://127.0.0.1:9222").is_err());
        assert!(resolve_ws_url("wss://127.0.0.1:9222/x").is_err());
        let parsed = parse_loopback_http_url("http://localhost:9222/base/").unwrap();
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 9222);
        assert_eq!(parsed.base_path, "/base");
    }

    #[test]
    fn eval_result_extraction_and_text_bound() {
        let result = json!({"result": {"type": "string", "value": "hello"}});
        assert_eq!(extract_eval_text(&result).unwrap(), "hello");
        let number = json!({"result": {"type": "number", "value": 42}});
        assert_eq!(extract_eval_text(&number).unwrap(), "42");
        let exception = json!({"exceptionDetails": {"text": "boom"}});
        assert!(extract_eval_text(&exception).is_err());
        let bounded = bound_utf8("abcdef", 4);
        assert!(bounded.len() <= 4);
        assert!(bounded.ends_with('…'));
    }
}
