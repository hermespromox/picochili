//! Multi-step browser automation over [`crate::cdp::CdpClient`].
//!
//! A script is a list of [`Step`]s executed sequentially; the run stops at the
//! first failed step. Step and total timeouts, step count and extracted text
//! size are bounded by [`Limits`].
#![forbid(unsafe_code)]

use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cdp::CdpClient;

/// Maximum number of steps accepted by [`parse_script`] and executed by
/// [`run_steps`].
pub const MAX_STEPS: usize = 16;
/// Maximum selector length in bytes.
pub const MAX_SELECTOR_BYTES: usize = 1024;
/// Maximum typed / matched text length in bytes.
pub const MAX_INPUT_TEXT_BYTES: usize = 1024;
/// Default per-step timeout.
pub const DEFAULT_STEP_TIMEOUT_MS: u64 = 10_000;
/// Default total script timeout.
pub const DEFAULT_TOTAL_TIMEOUT_MS: u64 = 60_000;
/// Default maximum text result size.
pub const DEFAULT_MAX_TEXT_BYTES: usize = 16_384;
/// Interval between `WaitFor` polls.
const WAIT_POLL_MS: u64 = 50;
/// Default wait budget for `WaitFor` selector/text conditions when the step
/// timeout is larger than this.
const DEFAULT_WAIT_FOR_TIMEOUT_MS: u64 = 5_000;

/// One automation step. Serialized with `snake_case` externally tagged
/// variants: `{"navigate":{"url":"https://example.com"}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Navigate {
        url: String,
    },
    Click {
        selector: String,
    },
    Type {
        selector: String,
        text: String,
    },
    WaitFor {
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        ms: Option<u64>,
    },
    Eval {
        expression: String,
    },
    ExtractText,
}

/// Resource limits for a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub max_steps: usize,
    pub step_timeout_ms: u64,
    pub total_timeout_ms: u64,
    pub max_text_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_steps: MAX_STEPS,
            step_timeout_ms: DEFAULT_STEP_TIMEOUT_MS,
            total_timeout_ms: DEFAULT_TOTAL_TIMEOUT_MS,
            max_text_bytes: DEFAULT_MAX_TEXT_BYTES,
        }
    }
}

/// Result of a single executed step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepResult {
    pub index: usize,
    pub ok: bool,
    pub value: Option<String>,
    pub error: Option<String>,
}

fn failure(index: usize, error: impl Into<String>) -> StepResult {
    StepResult {
        index,
        ok: false,
        value: None,
        error: Some(error.into()),
    }
}

fn validate_url(url: &str) -> Result<(), String> {
    if url.trim().is_empty() {
        return Err("navigate url must not be empty".to_string());
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("navigate url must not contain whitespace or control characters".to_string());
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| format!("navigate url must use http:// or https://: {url}"))?;
    if rest.is_empty() || rest.starts_with('/') {
        return Err(format!("navigate url is missing a host: {url}"));
    }
    Ok(())
}

fn validate_selector(selector: &str) -> Result<(), String> {
    if selector.trim().is_empty() {
        return Err("selector must not be empty".to_string());
    }
    if selector.len() > MAX_SELECTOR_BYTES {
        return Err(format!("selector exceeds {MAX_SELECTOR_BYTES} bytes"));
    }
    Ok(())
}

fn validate_wait_text(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("waitFor text must not be empty".to_string());
    }
    if text.len() > MAX_INPUT_TEXT_BYTES {
        return Err(format!("waitFor text exceeds {MAX_INPUT_TEXT_BYTES} bytes"));
    }
    Ok(())
}

fn validate_step(step: &Step) -> Result<(), String> {
    match step {
        Step::Navigate { url } => validate_url(url),
        Step::Click { selector } => validate_selector(selector),
        Step::Type { selector, text } => {
            validate_selector(selector)?;
            if text.len() > MAX_INPUT_TEXT_BYTES {
                return Err(format!("text exceeds {MAX_INPUT_TEXT_BYTES} bytes"));
            }
            Ok(())
        }
        Step::WaitFor { selector, text, ms } => {
            let count = usize::from(selector.is_some())
                + usize::from(text.is_some())
                + usize::from(ms.is_some());
            if count != 1 {
                return Err(
                    "waitFor requires exactly one of 'selector', 'text', or 'ms'".to_string(),
                );
            }
            if let Some(selector) = selector {
                validate_selector(selector)?;
            }
            if let Some(text) = text {
                validate_wait_text(text)?;
            }
            Ok(())
        }
        Step::Eval { expression } => {
            if expression.trim().is_empty() {
                return Err("eval expression must not be empty".to_string());
            }
            Ok(())
        }
        Step::ExtractText => Ok(()),
    }
}

/// Parse and validate a JSON automation script.
///
/// The script is a JSON array of [`Step`]s (or `{"steps": [...]}`). More than
/// [`MAX_STEPS`] steps, unknown fields/variants, empty selectors or
/// expressions, oversized selectors/text, malformed `WaitFor` steps and
/// non-`http(s)` navigate URLs are rejected.
pub fn parse_script(json: &str) -> Result<Vec<Step>, String> {
    let value: Value =
        serde_json::from_str(json).map_err(|e| format!("invalid automation script JSON: {e}"))?;
    let items = match value {
        Value::Array(items) => items,
        Value::Object(mut map) => {
            if map.len() != 1 || !map.contains_key("steps") {
                return Err("script object must contain only a 'steps' array of steps".to_string());
            }
            match map.remove("steps") {
                Some(Value::Array(items)) => items,
                _ => return Err("'steps' must be an array of steps".to_string()),
            }
        }
        _ => return Err("script must be a JSON array of steps".to_string()),
    };
    if items.len() > MAX_STEPS {
        return Err(format!(
            "script has {} steps, maximum is {MAX_STEPS}",
            items.len()
        ));
    }
    let mut steps = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        let step: Step =
            serde_json::from_value(item).map_err(|e| format!("invalid step {index}: {e}"))?;
        validate_step(&step).map_err(|e| format!("invalid step {index}: {e}"))?;
        steps.push(step);
    }
    Ok(steps)
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn min_deadline(a: Instant, b: Instant) -> Instant {
    if a < b {
        a
    } else {
        b
    }
}

fn remaining_until(deadline: Instant) -> Result<Duration, String> {
    let now = Instant::now();
    if now >= deadline {
        Err("timeout exceeded".to_string())
    } else {
        Ok(deadline.saturating_duration_since(now))
    }
}

fn eval_js(client: &mut CdpClient, expression: &str) -> Result<String, String> {
    let result = client.send(
        "Runtime.evaluate",
        json!({
            "expression": expression,
            "awaitPromise": true,
            "returnByValue": true,
        }),
    )?;
    extract_eval_value(&result)
}

fn extract_eval_value(result: &Value) -> Result<String, String> {
    if let Some(details) = result.get("exceptionDetails").filter(|v| !v.is_null()) {
        let description = details
            .get("exception")
            .and_then(|e| e.get("description"))
            .and_then(Value::as_str);
        let text = details.get("text").and_then(Value::as_str);
        let message = description
            .or(text)
            .unwrap_or("evaluation failed")
            .to_string();
        return Err(format!("JavaScript error: {message}"));
    }
    let remote = result.get("result").unwrap_or(&Value::Null);
    if remote.get("subtype").and_then(Value::as_str) == Some("error") {
        let description = remote
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("JavaScript error");
        return Err(format!("JavaScript error: {description}"));
    }
    if let Some(unserializable) = remote.get("unserializableValue").and_then(Value::as_str) {
        return Ok(unserializable.to_string());
    }
    match remote.get("value") {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) => Ok("null".to_string()),
        Some(Value::Bool(b)) => Ok(b.to_string()),
        Some(Value::Number(n)) => Ok(n.to_string()),
        Some(other) => Ok(other.to_string()),
        None => Ok("undefined".to_string()),
    }
}

fn json_string(value: &str) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("failed to escape JavaScript input: {e}"))
}

fn wait_for_condition(
    client: &mut CdpClient,
    expression: &str,
    label: &str,
    step_deadline: Instant,
    total_deadline: Instant,
) -> Result<Option<String>, String> {
    let now = Instant::now();
    let hard_deadline = min_deadline(step_deadline, total_deadline);
    if now >= hard_deadline {
        return Err(format!("waitFor {label} timed out"));
    }
    let requested = now + Duration::from_millis(DEFAULT_WAIT_FOR_TIMEOUT_MS);
    let deadline = min_deadline(requested, hard_deadline);
    loop {
        if Instant::now() >= deadline {
            return Err(format!("waitFor {label} timed out"));
        }
        let value = eval_js(client, expression)?;
        if value == "true" {
            return Ok(Some("true".to_string()));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("waitFor {label} timed out"));
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(Duration::from_millis(WAIT_POLL_MS).min(remaining));
    }
}

fn execute_step(
    client: &mut CdpClient,
    step: &Step,
    limits: &Limits,
    step_deadline: Instant,
    total_deadline: Instant,
) -> Result<Option<String>, String> {
    validate_step(step)?;
    match step {
        Step::Navigate { url } => {
            let result = client.page_navigate(url)?;
            if let Some(error_text) = result
                .get("errorText")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                return Err(format!("navigation failed: {error_text}"));
            }
            Ok(result
                .get("frameId")
                .and_then(Value::as_str)
                .map(str::to_string))
        }
        Step::Click { selector } => {
            let selector = json_string(selector)?;
            let expression = format!(
                "(() => {{ const el = document.querySelector({selector}); \
                 if (!el) throw new Error('element not found for selector'); \
                 el.click(); return 'ok'; }})()"
            );
            eval_js(client, &expression)?;
            Ok(Some("ok".to_string()))
        }
        Step::Type { selector, text } => {
            let selector = json_string(selector)?;
            let text = json_string(text)?;
            let expression = format!(
                "(() => {{ const el = document.querySelector({selector}); \
                 if (!el) throw new Error('element not found for selector'); \
                 const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype; \
                 const descriptor = Object.getOwnPropertyDescriptor(proto, 'value'); \
                 if (descriptor && descriptor.set) {{ descriptor.set.call(el, {text}); }} else {{ el.value = {text}; }} \
                 el.dispatchEvent(new Event('input', {{ bubbles: true }})); \
                 el.dispatchEvent(new Event('change', {{ bubbles: true }})); \
                 return 'ok'; }})()"
            );
            eval_js(client, &expression)?;
            Ok(Some("ok".to_string()))
        }
        Step::WaitFor { selector, text, ms } => {
            let hard_deadline = min_deadline(step_deadline, total_deadline);
            if let Some(ms) = ms {
                let remaining = remaining_until(hard_deadline)?;
                let wanted = Duration::from_millis(*ms);
                if wanted >= remaining {
                    thread::sleep(remaining);
                    return Err("waitFor timeout exceeded".to_string());
                }
                thread::sleep(wanted);
                return Ok(Some("waited".to_string()));
            }
            if let Some(selector) = selector {
                let selector = json_string(selector)?;
                let expression = format!("(() => document.querySelector({selector}) !== null)()");
                return wait_for_condition(
                    client,
                    &expression,
                    "selector",
                    step_deadline,
                    total_deadline,
                );
            }
            if let Some(text) = text {
                let text = json_string(text)?;
                let expression = format!(
                    "(() => {{ const body = document.body; \
                     return body ? body.innerText.includes({text}) : false; }})()"
                );
                return wait_for_condition(
                    client,
                    &expression,
                    "text",
                    step_deadline,
                    total_deadline,
                );
            }
            Err("waitFor requires exactly one of 'selector', 'text', or 'ms'".to_string())
        }
        Step::Eval { expression } => {
            let value = eval_js(client, expression)?;
            Ok(Some(value))
        }
        Step::ExtractText => {
            let value = eval_js(
                client,
                "(() => document.body ? document.body.innerText : '')()",
            )?;
            let _ = limits;
            Ok(Some(value))
        }
    }
}

/// Execute `steps` sequentially against `client`, stopping at the first failed
/// step.
///
/// Returns one [`StepResult`] per executed step. Results are capped at
/// `limits.max_steps`, values at `limits.max_text_bytes` (UTF-8 boundary
/// safe), and both the per-step and total timeouts are enforced.
pub fn run_steps(client: &mut CdpClient, steps: &[Step], limits: &Limits) -> Vec<StepResult> {
    let total_start = Instant::now();
    let total_deadline = total_start + Duration::from_millis(limits.total_timeout_ms);
    let mut results = Vec::new();
    for (index, step) in steps.iter().take(limits.max_steps).enumerate() {
        if Instant::now() >= total_deadline {
            results.push(failure(
                index,
                format!("total timeout of {} ms exceeded", limits.total_timeout_ms),
            ));
            break;
        }
        let step_start = Instant::now();
        let step_deadline = step_start + Duration::from_millis(limits.step_timeout_ms);
        let outcome = execute_step(client, step, limits, step_deadline, total_deadline);
        let result = match outcome {
            Err(error) => failure(index, error),
            Ok(value) => {
                if step_start.elapsed() > Duration::from_millis(limits.step_timeout_ms) {
                    failure(
                        index,
                        format!("step timeout of {} ms exceeded", limits.step_timeout_ms),
                    )
                } else if total_start.elapsed() > Duration::from_millis(limits.total_timeout_ms) {
                    failure(
                        index,
                        format!("total timeout of {} ms exceeded", limits.total_timeout_ms),
                    )
                } else {
                    let value = value.map(|v| truncate_utf8(&v, limits.max_text_bytes));
                    StepResult {
                        index,
                        ok: true,
                        value,
                        error: None,
                    }
                }
            }
        };
        let failed = !result.ok;
        results.push(result);
        if failed {
            break;
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdp::{
        encode_frame, handshake_accept, try_decode_frame, Frame, Opcode, MAX_FRAME_BYTES,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    // ---- in-process loopback mock WS/CDP server ---- //

    fn read_ws_frame(stream: &mut std::net::TcpStream, buf: &mut Vec<u8>) -> Option<Frame> {
        loop {
            match try_decode_frame(buf, MAX_FRAME_BYTES) {
                Ok(Some((frame, consumed))) => {
                    buf.drain(..consumed);
                    return Some(frame);
                }
                Ok(None) => {}
                Err(_) => return None,
            }
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    fn write_server_frame(stream: &mut std::net::TcpStream, frame: &[u8]) {
        let _ = stream.write_all(frame);
        let _ = stream.flush();
    }

    fn server_handshake(stream: &mut std::net::TcpStream, buf: &mut Vec<u8>) -> bool {
        let mut req = Vec::new();
        loop {
            if req.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            let mut chunk = [0u8; 1024];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return false,
                Ok(n) => req.extend_from_slice(&chunk[..n]),
            }
        }
        let text = String::from_utf8_lossy(&req);
        let key = text.split("\r\n").find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("sec-websocket-key") {
                Some(value.trim().to_string())
            } else {
                None
            }
        });
        let Some(key) = key else {
            return false;
        };
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {}\r\n\r\n",
            handshake_accept(&key)
        );
        if stream.write_all(response.as_bytes()).is_err() {
            return false;
        }
        let _ = stream.flush();
        buf.clear();
        true
    }

    enum MockReply {
        Ok(Value),
        Error { code: i64, message: String },
    }

    type MockHandler = Box<dyn FnMut(&str, &Value) -> MockReply + Send + 'static>;

    struct MockServer {
        url: String,
        seen: Arc<Mutex<Vec<(String, Value)>>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(handler: MockHandler) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_clone = Arc::clone(&seen);
            let handle = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut buf = Vec::new();
                if !server_handshake(&mut stream, &mut buf) {
                    return;
                }
                let mut handler = handler;
                while let Some(frame) = read_ws_frame(&mut stream, &mut buf) {
                    if frame.opcode == Opcode::Close {
                        break;
                    }
                    if frame.opcode != Opcode::Text {
                        continue;
                    }
                    let request: Value = serde_json::from_slice(&frame.payload).unwrap();
                    let id = request["id"].clone();
                    let method = request["method"].as_str().unwrap_or("").to_string();
                    let params = request.get("params").cloned().unwrap_or(Value::Null);
                    seen_clone
                        .lock()
                        .unwrap()
                        .push((method.clone(), params.clone()));
                    let response = match handler(&method, &params) {
                        MockReply::Ok(result) => {
                            json!({"jsonrpc": "2.0", "id": id, "result": result})
                        }
                        MockReply::Error { code, message } => {
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                        }
                    };
                    let bytes = serde_json::to_vec(&response).unwrap();
                    let encoded =
                        encode_frame(true, Opcode::Text, &bytes, None).expect("encode reply");
                    write_server_frame(&mut stream, &encoded);
                }
            });
            Self {
                url: format!("ws://{addr}/devtools/page/1"),
                seen,
                handle: Some(handle),
            }
        }

        fn finish(&mut self) -> Vec<(String, Value)> {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            self.seen.lock().unwrap().clone()
        }
    }

    fn eval_result(value: Value) -> MockReply {
        let value_type = match &value {
            Value::String(_) => "string",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            _ => "object",
        };
        MockReply::Ok(json!({
            "result": {"type": value_type, "value": value}
        }))
    }

    fn expression_of(params: &Value) -> String {
        params["expression"].as_str().unwrap_or("").to_string()
    }

    #[test]
    fn navigate_and_extract_text() {
        let mut server = MockServer::start(Box::new(|method, params| match method {
            "Page.navigate" => {
                assert_eq!(params["url"], "https://example.com");
                MockReply::Ok(json!({"frameId": "F1"}))
            }
            "Runtime.evaluate" => {
                assert!(expression_of(params).contains("document.body"));
                assert_eq!(params["awaitPromise"], true);
                assert_eq!(params["returnByValue"], true);
                eval_result(Value::String("hello world".to_string()))
            }
            other => MockReply::Error {
                code: -32601,
                message: format!("unexpected {other}"),
            },
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(
            r##"[
                {"navigate": {"url": "https://example.com"}},
                {"extract_text": null}
            ]"##,
        )
        .unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 2);
        assert!(results[0].ok, "{:?}", results[0]);
        assert_eq!(results[0].value.as_deref(), Some("F1"));
        assert!(results[1].ok, "{:?}", results[1]);
        assert_eq!(results[1].value.as_deref(), Some("hello world"));
        client.close().unwrap();
        let seen = server.finish();
        assert_eq!(seen[0].0, "Page.navigate");
        assert_eq!(seen[1].0, "Runtime.evaluate");
    }

    #[test]
    fn click_uses_element_click() {
        let mut server = MockServer::start(Box::new(|method, params| {
            assert_eq!(method, "Runtime.evaluate");
            let expr = expression_of(params);
            assert!(
                expr.contains("document.querySelector(\"#submit\")"),
                "{expr}"
            );
            assert!(expr.contains(".click()"), "{expr}");
            eval_result(Value::String("ok".to_string()))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"click": {"selector": "#submit"}}]"##).unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "{:?}", results[0]);
        assert_eq!(results[0].value.as_deref(), Some("ok"));
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn type_uses_native_setter_and_events_with_json_escaping() {
        let mut server = MockServer::start(Box::new(|method, params| {
            assert_eq!(method, "Runtime.evaluate");
            let expr = expression_of(params);
            assert!(expr.contains("Object.getOwnPropertyDescriptor"), "{expr}");
            assert!(expr.contains("HTMLInputElement.prototype"), "{expr}");
            assert!(expr.contains("descriptor.set.call"), "{expr}");
            assert!(expr.contains("new Event('input'"), "{expr}");
            assert!(expr.contains("new Event('change'"), "{expr}");
            // The quoted/newline payload must appear JSON-escaped, not raw.
            assert!(expr.contains(r##""a\"b\nc""##), "{expr}");
            assert!(!expr.contains("a\"b\nc"), "{expr}");
            eval_result(Value::String("ok".to_string()))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps =
            parse_script(r##"[{"type": {"selector": "input[name=q]", "text": "a\"b\nc"}}]"##)
                .unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "{:?}", results[0]);
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn wait_for_polls_until_match() {
        let calls = Arc::new(Mutex::new(0usize));
        let calls_clone = Arc::clone(&calls);
        let mut server = MockServer::start(Box::new(move |method, params| {
            assert_eq!(method, "Runtime.evaluate");
            assert_eq!(params["awaitPromise"], true);
            assert_eq!(params["returnByValue"], true);
            let expr = expression_of(params);
            assert!(expr.contains("querySelector(\"#ready\")"), "{expr}");
            let mut count = calls_clone.lock().unwrap();
            *count += 1;
            eval_result(Value::Bool(*count >= 3))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"wait_for": {"selector": "#ready"}}]"##).unwrap();
        let limits = Limits {
            step_timeout_ms: 2_000,
            ..Limits::default()
        };
        let results = run_steps(&mut client, &steps, &limits);
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "{:?}", results[0]);
        assert_eq!(results[0].value.as_deref(), Some("true"));
        assert!(*calls.lock().unwrap() >= 3);
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn wait_for_text_matches() {
        let mut server = MockServer::start(Box::new(|method, params| {
            assert_eq!(method, "Runtime.evaluate");
            let expr = expression_of(params);
            assert!(expr.contains("innerText.includes(\"Done\")"), "{expr}");
            eval_result(Value::Bool(true))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"wait_for": {"text": "Done"}}]"##).unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "{:?}", results[0]);
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn wait_for_times_out_and_is_bounded() {
        let calls = Arc::new(Mutex::new(0usize));
        let calls_clone = Arc::clone(&calls);
        let mut server = MockServer::start(Box::new(move |method, params| {
            assert_eq!(method, "Runtime.evaluate");
            let _ = params;
            *calls_clone.lock().unwrap() += 1;
            eval_result(Value::Bool(false))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"wait_for": {"selector": "#missing"}}]"##).unwrap();
        let limits = Limits {
            step_timeout_ms: 180,
            total_timeout_ms: 5_000,
            ..Limits::default()
        };
        let start = Instant::now();
        let results = run_steps(&mut client, &steps, &limits);
        let elapsed = start.elapsed();
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        let error = results[0].error.as_deref().unwrap_or("");
        assert!(
            error.contains("timed out") || error.contains("timeout"),
            "{error}"
        );
        assert!(elapsed < Duration::from_secs(2), "elapsed {elapsed:?}");
        // Polled roughly every 50 ms: at least 2 evaluates within ~180 ms.
        let count = *calls.lock().unwrap();
        assert!((2..=6).contains(&count), "poll count {count}");
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn wait_for_ms_sleeps_and_respects_timeout() {
        let mut server = MockServer::start(Box::new(|_method, _params| MockReply::Error {
            code: -32601,
            message: "no calls expected".to_string(),
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"wait_for": {"ms": 20}}]"##).unwrap();
        let start = Instant::now();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "{:?}", results[0]);
        assert!(start.elapsed() >= Duration::from_millis(15));
        client.close().unwrap();
        server.finish();

        // Sleep longer than the total timeout must fail.
        let mut server = MockServer::start(Box::new(|_method, _params| MockReply::Error {
            code: -32601,
            message: "no calls expected".to_string(),
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"wait_for": {"ms": 500}}]"##).unwrap();
        let limits = Limits {
            step_timeout_ms: 5_000,
            total_timeout_ms: 60,
            ..Limits::default()
        };
        let start = Instant::now();
        let results = run_steps(&mut client, &steps, &limits);
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        assert!(start.elapsed() < Duration::from_millis(400));
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn eval_error_fails_step() {
        let mut server = MockServer::start(Box::new(|method, params| {
            assert_eq!(method, "Runtime.evaluate");
            let expr = expression_of(params);
            if expr == "throw new Error('boom')" {
                MockReply::Ok(json!({
                    "result": {"type": "object", "subtype": "error", "description": "Error: boom"},
                    "exceptionDetails": {
                        "text": "Uncaught",
                        "exception": {"type": "object", "subtype": "error", "description": "Error: boom"}
                    }
                }))
            } else {
                eval_result(Value::String("fine".to_string()))
            }
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(
            r##"[
                {"eval": {"expression": "throw new Error('boom')"}},
                {"eval": {"expression": "1 + 1"}}
            ]"##,
        )
        .unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(
            results.len(),
            1,
            "failing step must stop the run: {results:?}"
        );
        assert!(!results[0].ok);
        let error = results[0].error.as_deref().unwrap_or("");
        assert!(error.contains("boom"), "{error}");
        client.close().unwrap();
        let seen = server.finish();
        assert_eq!(seen.len(), 1, "second step must not execute");
    }

    #[test]
    fn cdp_error_fails_step_and_stops_run() {
        let mut server = MockServer::start(Box::new(|_method, _params| MockReply::Error {
            code: -32000,
            message: "target crashed".to_string(),
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(
            r##"[
                {"click": {"selector": "#a"}},
                {"extract_text": null}
            ]"##,
        )
        .unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        let error = results[0].error.as_deref().unwrap_or("");
        assert!(error.contains("target crashed"), "{error}");
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn failing_middle_step_stops_run_and_preserves_indexes() {
        let mut server = MockServer::start(Box::new(|method, params| {
            assert_eq!(method, "Runtime.evaluate");
            if expression_of(params).contains("fail") {
                MockReply::Ok(json!({
                    "result": {},
                    "exceptionDetails": {"text": "Uncaught"}
                }))
            } else {
                eval_result(Value::String("ok".to_string()))
            }
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(
            r##"[
                {"eval": {"expression": "1"}},
                {"eval": {"expression": "fail()"}},
                {"eval": {"expression": "3"}}
            ]"##,
        )
        .unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 2);
        assert!(results[0].ok);
        assert_eq!(results[0].index, 0);
        assert!(!results[1].ok);
        assert_eq!(results[1].index, 1);
        client.close().unwrap();
        let seen = server.finish();
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn caps_text_results_and_step_counts() {
        let big = "é".repeat(100);
        let big_clone = big.clone();
        let mut server = MockServer::start(Box::new(move |_method, _params| {
            eval_result(Value::String(big_clone.clone()))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"extract_text": null}]"##).unwrap();
        let limits = Limits {
            max_text_bytes: 16,
            ..Limits::default()
        };
        let results = run_steps(&mut client, &steps, &limits);
        assert_eq!(results.len(), 1);
        assert!(results[0].ok);
        let value = results[0].value.as_deref().unwrap();
        assert_eq!(value.len(), 16);
        assert_eq!(value, "é".repeat(8));
        client.close().unwrap();
        server.finish();

        // Step count is capped at max_steps.
        let mut server = MockServer::start(Box::new(|_method, _params| {
            eval_result(Value::String("ok".to_string()))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(
            r##"[{"extract_text": null},{"extract_text": null},{"extract_text": null}]"##,
        )
        .unwrap();
        let limits = Limits {
            max_steps: 2,
            ..Limits::default()
        };
        let results = run_steps(&mut client, &steps, &limits);
        assert_eq!(results.len(), 2);
        client.close().unwrap();
        let seen = server.finish();
        assert_eq!(seen.len(), 2);

        // Oversized text / selector are rejected both at parse and run time.
        let oversize = "x".repeat(MAX_SELECTOR_BYTES + 1);
        let script = json!([{"click": {"selector": oversize}}]).to_string();
        assert!(parse_script(&script).is_err());
        let steps = vec![Step::Click {
            selector: oversize.clone(),
        }];
        let mut server = MockServer::start(Box::new(|_method, _params| {
            eval_result(Value::String("ok".to_string()))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        client.close().unwrap();
        server.finish();

        let text = "y".repeat(MAX_INPUT_TEXT_BYTES + 1);
        let script = json!([{"type": {"selector": "#a", "text": text}}]).to_string();
        assert!(parse_script(&script).is_err());
    }

    #[test]
    fn step_timeout_is_enforced_after_slow_call() {
        let mut server = MockServer::start(Box::new(|_method, _params| {
            thread::sleep(Duration::from_millis(120));
            eval_result(Value::String("ok".to_string()))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"eval": {"expression": "1"}}]"##).unwrap();
        let limits = Limits {
            step_timeout_ms: 40,
            ..Limits::default()
        };
        let results = run_steps(&mut client, &steps, &limits);
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        assert!(results[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("timeout"));
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn navigate_with_cdp_error_text_fails() {
        let mut server = MockServer::start(Box::new(|_method, _params| {
            MockReply::Ok(json!({"frameId": "F1", "errorText": "net::ERR_NAME_NOT_RESOLVED"}))
        }));
        let mut client = CdpClient::connect(&server.url).unwrap();
        let steps = parse_script(r##"[{"navigate": {"url": "https://bad.invalid"}}]"##).unwrap();
        let results = run_steps(&mut client, &steps, &Limits::default());
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        assert!(results[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("ERR_NAME_NOT_RESOLVED"));
        client.close().unwrap();
        server.finish();
    }

    #[test]
    fn parse_script_valid_forms_and_serialization() {
        let script = r##"[
            {"navigate": {"url": "http://127.0.0.1:8080/x"}},
            {"click": {"selector": "#a"}},
            {"type": {"selector": "textarea", "text": "hi"}},
            {"wait_for": {"selector": ".done"}},
            {"wait_for": {"text": "Done"}},
            {"wait_for": {"ms": 10}},
            {"eval": {"expression": "document.title"}},
            {"extract_text": null}
        ]"##;
        let steps = parse_script(script).unwrap();
        assert_eq!(steps.len(), 8);
        assert_eq!(
            steps[0],
            Step::Navigate {
                url: "http://127.0.0.1:8080/x".to_string()
            }
        );
        assert_eq!(
            steps[3],
            Step::WaitFor {
                selector: Some(".done".to_string()),
                text: None,
                ms: None
            }
        );
        assert_eq!(
            steps[5],
            Step::WaitFor {
                selector: None,
                text: None,
                ms: Some(10)
            }
        );
        assert_eq!(steps[7], Step::ExtractText);

        // Externally tagged snake_case serialization round-trips.
        let encoded = serde_json::to_value(&steps[0]).unwrap();
        assert_eq!(encoded["navigate"]["url"], "http://127.0.0.1:8080/x");
        let encoded = serde_json::to_value(&steps[6]).unwrap();
        assert_eq!(encoded["eval"]["expression"], "document.title");

        // Object form with a single "steps" key is accepted.
        let wrapped = parse_script(r##"{"steps":[{"extract_text":null}]}"##).unwrap();
        assert_eq!(wrapped, vec![Step::ExtractText]);

        // Empty script is valid.
        assert!(parse_script("[]").unwrap().is_empty());
    }

    #[test]
    fn parse_script_rejects_bad_scripts() {
        // Too many steps.
        let many = vec!["{\"extract_text\":null}"; MAX_STEPS + 1].join(",");
        let many_script = format!("[{many}]");
        assert!(parse_script(&many_script).unwrap_err().contains("maximum"));
        let max_steps = vec!["{\"extract_text\":null}"; MAX_STEPS].join(",");
        assert!(parse_script(&format!("[{max_steps}]")).is_ok());

        // Unknown variant / unknown field / wrong shape.
        assert!(parse_script(r##"[{"scroll":{"y":1}}]"##).is_err());
        assert!(parse_script(r##"[{"navigate":{"url":"https://a","extra":1}}]"##).is_err());
        assert!(parse_script(r##"[{"extract_text":{"foo":1}}]"##).is_err());
        assert!(parse_script(r##"[{"eval":{"expression":"1","extra":true}}]"##).is_err());
        assert!(parse_script(r##"{"steps":[],"other":[]}"##).is_err());
        assert!(parse_script(r##""not a script""##).is_err());
        assert!(parse_script("not json").is_err());

        // Empty selector / expression.
        assert!(parse_script(r##"[{"click":{"selector":""}}]"##).is_err());
        assert!(parse_script(r##"[{"click":{"selector":"   "}}]"##).is_err());
        assert!(parse_script(r##"[{"type":{"selector":"#a"}}]"##).is_err());
        assert!(parse_script(r##"[{"eval":{"expression":"  "}}]"##).is_err());

        // Non-http(s) navigate URLs.
        for url in [
            "ftp://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "//example.com",
            "",
            "http://",
            "https:///path",
            "https://exa mple.com",
        ] {
            let script = json!([{"navigate": {"url": url}}]).to_string();
            assert!(parse_script(&script).is_err(), "should reject url {url:?}");
        }

        // WaitFor must have exactly one condition.
        assert!(parse_script(r##"[{"wait_for":{}}]"##).is_err());
        assert!(parse_script(r##"[{"wait_for":{"selector":"#a","text":"x"}}]"##).is_err());
        assert!(parse_script(r##"[{"wait_for":{"selector":"#a","ms":5}}]"##).is_err());
        assert!(parse_script(r##"[{"wait_for":{"text":"x","ms":5}}]"##).is_err());
        assert!(parse_script(r##"[{"wait_for":{"selector":"#a","text":"x","ms":5}}]"##).is_err());
        assert!(parse_script(r##"[{"wait_for":{"selector":""}}]"##).is_err());
        assert!(parse_script(r##"[{"wait_for":{"text":""}}]"##).is_err());

        // Oversized selector / text / wait text.
        let long = "a".repeat(MAX_SELECTOR_BYTES + 1);
        let script = json!([{"click": {"selector": long}}]).to_string();
        assert!(parse_script(&script).is_err());
        let script = json!([{"wait_for": {"selector": long}}]).to_string();
        assert!(parse_script(&script).is_err());
        let script = json!([{"wait_for": {"text": long}}]).to_string();
        assert!(parse_script(&script).is_err());
        let script = json!([{"type": {"selector": "#a", "text": long}}]).to_string();
        assert!(parse_script(&script).is_err());

        // Boundary lengths are accepted.
        let max = "a".repeat(MAX_SELECTOR_BYTES);
        let script = json!([{"click": {"selector": max}}]).to_string();
        assert!(parse_script(&script).is_ok());
    }

    #[test]
    fn limits_default_and_deserialize() {
        let limits = Limits::default();
        assert_eq!(limits.max_steps, 16);
        assert_eq!(limits.step_timeout_ms, 10_000);
        assert_eq!(limits.total_timeout_ms, 60_000);
        assert_eq!(limits.max_text_bytes, 16_384);
        let partial: Limits = serde_json::from_str(r##"{"max_steps": 4}"##).unwrap();
        assert_eq!(partial.max_steps, 4);
        assert_eq!(partial.step_timeout_ms, 10_000);
    }
}
