# Integration contracts (v1 wiring)

_Frozen 2026-12-20. Wave-1 crates implement these public surfaces. Existing public
APIs and tests must keep compiling. Do not edit crates you do not own._

## `pico-wire` (owner: net)

```rust
pub struct HttpLimits {          // defaults = spec §2 limits
    pub connect_timeout: Duration, // 5 s
    pub stream_idle: Duration,     // 30 s
    pub request_max: usize,        // 256 KiB
    pub response_max: usize,       // 512 KiB
    pub stream_line_max: usize,    // 32 KiB
    pub event_max: usize,          // 64 KiB
}

pub struct HttpClient;            // owns rustls ClientConfig; Send + Sync
impl HttpClient {
    pub fn new(limits: HttpLimits, extra_roots_pem: Option<Vec<u8>>) -> Result<Self, HttpError>;
    /// Buffered request; response body capped at limits.response_max.
    pub async fn send(&self, method: &str, url: &str,
                      headers: &[(String, String)], body: Option<Vec<u8>>)
        -> Result<HttpResponse, HttpError>;
    /// Streaming request; body must be consumed via chunks.
    pub async fn send_stream(&self, method: &str, url: &str,
                             headers: &[(String, String)], body: Option<Vec<u8>>)
        -> Result<HttpStream, HttpError>;
}
pub struct HttpResponse { pub status: u16, pub headers: Vec<(String, String)>, pub body: Vec<u8> }

pub mod openai {
    pub enum ProviderEvent {
        TextDelta(String),
        ToolCallDelta { index: usize, id: Option<String>, name: Option<String>, arguments_fragment: String },
        Usage { input_tokens: u32, output_tokens: u32 },
        Completion { finish_reason: Option<String> },
    }
    pub struct ChatRequest { pub model: String, pub messages: Vec<serde_json::Value>,
        pub tools: Vec<serde_json::Value>, pub max_tokens: Option<u32> }
    pub struct OpenAiClient;   // new(http: HttpClient, base_url: String, api_key: String)
    impl OpenAiClient {
        /// POST {base_url}/chat/completions with stream=true; calls `on_event` in order.
        /// Errors: 401/403 -> Auth, 429/5xx -> Transient, malformed stream -> Protocol.
        pub async fn stream_chat(&self, req: ChatRequest, on_event: &mut dyn FnMut(ProviderEvent))
            -> Result<(), HttpError>;
    }
}

pub mod telegram {
    pub struct Bot;   // new(http: HttpClient, token: String)
    impl Bot {
        /// Long poll getUpdates. Returns raw update objects (caller parses).
        pub async fn get_updates(&self, offset: Option<i64>, timeout_secs: u64, limit: usize)
            -> Result<Vec<serde_json::Value>, HttpError>;
        pub async fn send_message(&self, chat_id: i64, text: &str)
            -> Result<serde_json::Value, HttpError>;
    }
}

pub mod host_monitor {
    pub struct Client; // new(http: HttpClient, base_url: String, token_id: String, token_secret: String)
    // Auth header: implementation-defined read-only API token
    impl Client {
        pub async fn node_status(&self, node: &str) -> Result<serde_json::Value, HttpError>;
        pub async fn node_resources(&self, node: &str) -> Result<serde_json::Value, HttpError>;
        pub async fn vm_status(&self, node: &str, kind: &str, vmid: u64) -> Result<serde_json::Value, HttpError>;
    }
}
```

`HttpError` must distinguish: Dns, Connect, Tls, Timeout, Auth, Transient, Protocol, TooLarge.

## `pico-agent` (owner: runner) + `pico-tools`

```rust
// pico-agent
pub struct ModelEventSink;                       // existing StreamEvent stays
pub struct ToolSpec { pub name: String, pub description: String, pub parameters: serde_json::Value }
pub enum ToolOutcome { Ok(String), Err(String), Denied(String) }
pub trait ToolExecutor {
    fn specs(&self) -> Vec<ToolSpec>;
    fn execute(&mut self, name: &str, arguments_json: &str) -> ToolOutcome;
}
pub struct TurnConfig { pub max_tool_rounds: usize, pub max_calls: usize, pub max_text_bytes: usize }

pub struct TurnOutcome {
    pub terminal: String,            // completed | cancelled | failed | budget_exhausted | interrupted
    pub final_text: String,
    pub messages: Vec<serde_json::Value>, // full OpenAI-style conversation to persist/replay
    pub tool_calls: Vec<(String, String)>, // (name, args_json) executed, provider order
    pub limit_explanation: Option<String>,
}
/// Drive the complete turn protocol (spec §3): request -> stream -> assemble tool calls
/// -> execute in provider order -> append results -> repeat until final answer or limit.
pub async fn run_turn<F, Fut>(events: &mut dyn FnMut(...), exec: &mut dyn ToolExecutor, ...) -> TurnOutcome;
```
The runner owns retry policy (max 2 retries before visible output/tool dispatch, jitter,
Retry-After bounded by turn deadline; no retry on Auth/Protocol), cancellation and
repeated-call detection. Keep it testable with in-memory fakes (no network).

`pico-tools`: expose a `Workspace` struct implementing `ToolExecutor` (or equivalent)
for `read_file`, `list_dir`, `session_search`, `status`, `write_file`, `patch_file`
backed by `pico-store` if practical, with policy intersection, approvals and
symlink-safe resolution already implemented.

## `pico-store` (owner: storage)

Add on top of the existing segmented store:

```rust
pub struct MemoryFile { /* MEMORY.md / USER.md */ }
impl MemoryFile {
    pub fn open(path: &Path, max_bytes: usize) -> Result<Self, StoreError>; // 8 KiB default
    pub fn content(&self) -> &str;
    pub fn add(&mut self, text: &str, expected_revision: u64) -> Result<u64, StoreError>;
    pub fn replace(&mut self, old: &str, new: &str, expected_revision: u64) -> Result<u64, StoreError>;
    pub fn remove(&mut self, old: &str, expected_revision: u64) -> Result<u64, StoreError>;
    // revision == content hash; atomic temp+fsync+rename; oversized rejected, never truncated
}
pub struct SkillStore;   // discover SKILL.md under root (catalog: name + short desc, paged);
                         // load body <= 32 KiB on demand; references resolved below skill dir
impl SkillStore {
    pub fn catalog(&self, page: usize, page_size: usize) -> Vec<SkillSummary>;
    pub fn load(&self, name: &str) -> Result<SkillBody, StoreError>;
    pub fn propose(&mut self, name: &str, body: &str) -> Result<PendingSkill, StoreError>;
    pub fn list_pending(&self) -> Vec<PendingSkill>;
    pub fn approve(&mut self, pending_id: &str) -> Result<u64, StoreError>; // new version
    pub fn rollback(&mut self, name: &str) -> Result<u64, StoreError>;
}
pub struct ImportPlan;   // import-hermes: dry-run plan (manifest, conflicts, unsupported)
impl ImportPlan {
    pub fn plan(from: &Path, dest: &Path) -> Result<ImportPlan, StoreError>; // Markdown only
    pub fn apply(&self) -> Result<ImportReport, StoreError>;                 // verified manifest
    pub fn rollback(&self) -> Result<(), StoreError>;
}
```

## `pico-gateway` (owner: gateway)

Async services that are generic over injected transports (no direct pico-wire dep):

```rust
#[async_trait-style: use an enum or a trait returning Pin<Box<dyn Future + Send>> to avoid extra deps]
pub trait TelegramApi { fn get_updates(...) -> BoxFuture<...>; fn send_message(...) -> BoxFuture<...>; }
pub struct TelegramService;   // long poll loop: dedupe, owner filter, command dispatch, outbox, bounded queue
pub struct SchedulerService;  // tokio interval loop, interval + UTC jobs, one missed run per job
pub struct MonitorService;    // 30 s probe loop over trait Probe, incident engine, alert enqueue
pub trait Probe { fn probe(&self) -> BoxFuture<'_, ProbeOutcome>; }
pub struct Outbox;            // durable JSONL outbox in pico-store dir or injected sink; attempts, next_retry
```

Alert payload must be produced without any model. Services take a `Clock`-like
injection (monotonic/UTC) for tests. All loops bounded, cancellation-aware
(`tokio::select!` on a stop token).

---

# Addendum v2 — Hermes parity wiring (2026-12-21)

Wave-2 owners add these on top of v1; existing APIs must keep compiling.

## `pico-store` (owner: ctx) — summaries

```rust
pub struct SummaryInput<'a> { pub session: &'a str, pub version: u32,
    pub source_seq_start: u64, pub source_seq_end: u64, pub text: &'a str }
pub struct SummaryRecord { pub id: String, pub session: String, pub version: u32,
    pub source_seq_start: u64, pub source_seq_end: u64, pub text: String,
    pub created_unix: u64 }
impl Store {
    pub fn append_summary(&mut self, input: &SummaryInput<'_>) -> Result<SummaryRecord, StoreError>;
    pub fn latest_summary(&self, session: &str) -> Result<Option<SummaryRecord>, StoreError>;
}
```

## `pico-agent` (owner: ctx)

- `Message`/`Turn` replay preserves assistant `tool_calls` and `tool` role messages
  (`tool_call_id`, content) so `to_messages()` can replay complete local windows.
- `ContextRequest` gains `summary: Option<&str>`; `AssembledContext` exposes
  `summary_used: bool` and `omitted_turns: usize`; when turns are dropped a visible
  notice is produced (never silent).

## `pico-tools` (owner: policy)

- Pending approvals for side-effecting tools (write_file / patch_file) exposed as a
  bounded `PendingApprovals` store: `request(approval) -> nonce`, `approve(owner, nonce, now) -> Approval`,
  `deny(owner, nonce)`, `poll_expired(now)`.

## `pico-gateway` (owner: policy)

- `MonitorService::with_thresholds(failures_to_open, successes_to_close)` honoring host
  config (defaults stay 3 / 2).
- `DurableOutbox::coalesce_timeline(incident_id)` returning one combined text for stale
  transitions.
- Telegram command hooks for `/approve <nonce>` and `/deny <nonce>` routed to a handler
  callback; owner/chat still enforced.

## `xtask` (owner: mem)

- `xtask mem [--json]`: runs the release `picochili` binary inside a fresh cgroup
  (memory.max = 32 MiB, swap 0) against in-process mock OpenAI-compatible TLS and mock
  Telegram servers; reports idle RSS after start, peak cgroup memory, run --prompt peak
  and whether any OOM occurred. Writes `docs/reports/memory-baseline.md` with real numbers
  and the exact command. Never fabricate numbers; missing metrics => fail loudly.

---

# Addendum v3 — model-driven memory & skills (2026-12-21)

## `pico-tools` (owner: tools2)

Two extra model tools, same `ToolExecutor` shape as the workspace tools:

- `memory`: JSON args `{"action":"show"|"add"|"replace"|"remove","scope":"memory"|"user","text":"...","old":"..."}`
  - `show` returns the memory file content (bounded 8 KiB).
  - `add`/`replace`/`remove` NEVER mutate directly: they call an injected
    `MemoryBackend::propose` and return the pending id; the owner must confirm.
- `skill`: JSON args `{"action":"list"|"read"|"propose","page":N,"name":"...","body":"..."}`
  - `list` returns a bounded catalog page (names + short descriptions, <= 8 KiB excerpt).
  - `read` returns an active skill body (<= 32 KiB, truncated flag).
  - `propose` stores a pending diff via `SkillBackend::propose` (never applies).

```rust
pub enum MemoryScope { Memory, User }
pub trait MemoryBackend {
    fn show(&mut self, scope: MemoryScope) -> Result<String, String>;
    fn propose(&mut self, scope: MemoryScope, action: &str, text: &str, old: Option<&str>)
        -> Result<String, String>; // returns pending id
}
pub trait SkillBackend {
    fn list(&mut self, page: usize, page_size: usize) -> Result<String, String>;
    fn read(&mut self, name: &str) -> Result<String, String>;
    fn propose(&mut self, name: &str, body: &str) -> Result<String, String>; // pending id
}
```

## `picochili` (owner: tools2)

Implement `MemoryBackend` / `SkillBackend` over `pico_store::MemoryFile`,
`pico_store::SkillStore` and pending-proposal files under data_dir; expose both tools
to the model in `run` and `daemon`; on proposal, notify the owner (Telegram alert text
via outbox in daemon, stderr notice in one-shot) with the pending id, never auto-apply.

---

# Addendum v4 — multi-provider & multi-channel extension (2026-12-21)

Goal: go beyond spec v1 boundaries (Telegram only, OpenAI-compatible only) while
keeping the strict-Rust, bounded-memory rules. No new external helper executables.
HTTP only through `pico_wire::HttpClient` (existing limits, TLS, CA support).

## `pico-wire` — model providers (owner: provider)

Reuse `crate::openai::{ChatRequest, ProviderEvent}` as the common request/event shape.

- `anthropic.rs`: `pub struct AnthropicClient`; `pub fn new(http: HttpClient, base_url: String, api_key: String) -> Self`;
  `pub async fn stream_chat(&self, req: ChatRequest, on_event: &mut dyn FnMut(ProviderEvent)) -> Result<(), HttpError>`.
  - POST `{base_url}/v1/messages` (trim trailing `/`), headers `x-api-key`, `anthropic-version: 2023-06-01`,
    `content-type: application/json`, `accept: text/event-stream`.
  - Translate OpenAI-shaped `messages` (`system` → top-level `system`; `user`/`assistant`;
    assistant `tool_calls` → `tool_use` content blocks with parsed JSON input;
    `role:"tool"` → a `user` message with a `tool_result` block keyed by `tool_call_id`)
    and OpenAI-shaped `tools` (`{type:"function",function:{name,description,parameters}}`
    → `{name,description,input_schema}`). `max_tokens` is required by Anthropic: use
    `req.max_tokens.unwrap_or(1024)`.
  - Parse SSE events: `message_start` (usage.input_tokens), `content_block_start`
    (text or tool_use block id/name/index), `content_block_delta` (`text_delta` →
    `TextDelta`; `input_json_delta.partial_json` → `ToolCallDelta` with a stable
    sequential call index and the block's id/name on the first fragment),
    `message_delta` (usage.output_tokens, `stop_reason` → `Completion{finish_reason}`:
    end_turn→"stop", tool_use→"tool_calls", max_tokens→"length"),
    `message_stop`, `ping` (ignore), `error` (map overloaded/rate_limit to
    `HttpError::Transient`, else `HttpError::Protocol`). Enforce `http.limits().event_max`
    per event like `openai.rs`.
- `gemini.rs`: `pub struct GeminiClient`; `new(http, base_url, api_key)`; same `stream_chat`.
  - POST `{base_url}/v1beta/models/{model}:streamGenerateContent?alt=sse` (base default
    `https://generativelanguage.googleapis.com`), header `x-goog-api-key: <key>`.
  - Body: `contents` (`user` → role "user", `assistant` → role "model"; text parts;
    assistant `tool_calls` → `functionCall:{name,args}`; `role:"tool"` → role "user"
    part `functionResponse:{name,response:{content:<text>}}` — find the tool name by
    matching the `tool_call_id` against earlier assistant tool_calls, fallback
    `"tool"`), `systemInstruction:{parts:[{text}]}`, `tools:[{functionDeclarations:
    [{name,description,parameters}]}]`, `generationConfig:{maxOutputTokens?}`.
  - Each SSE `data:` JSON: `candidates[0].content.parts[*]` → `text` ⇒ `TextDelta`;
    `functionCall` ⇒ `ToolCallDelta` (sequential index; synthetic stable id
    `gemini_call_{index}`; `arguments_fragment` = full JSON of `args` — may be split
    into small fragments); `usageMetadata` ⇒ `Usage{promptTokenCount, candidatesTokenCount}`;
    `candidates[0].finishReason` ⇒ `Completion` (STOP→"stop", MAX_TOKENS→"length", else lowercase).
- `presets.rs`: `pub fn openai_compatible_preset(name: &str) -> Option<&'static str>` for
  at least: `openrouter` (https://openrouter.ai/api/v1), `deepseek` (https://api.deepseek.com/v1),
  `xai` (https://api.x.ai/v1), `groq` (https://api.groq.com/openai/v1),
  `mistral` (https://api.mistral.ai/v1), `together` (https://api.together.xyz/v1),
  `ollama` (http://127.0.0.1:11434/v1), `lmstudio` (http://127.0.0.1:1234/v1).
- Tests: SSE fed in fragmented chunks, multiple `data:` lines, tool call fragments,
  usage, completion, error event mapping. No network.

## `pico-wire` — chat channels (owner: channels-wire)

New `channel.rs`: `#[derive(Debug, Clone, PartialEq, Eq)] pub struct ChannelMessage { pub id: String, pub sender_id: String, pub chat_id: String, pub text: String, pub edited: bool }`.

Each module exposes the same shape:
`pub struct XClient`; `pub fn new(http: HttpClient, base_url: String, token: String) -> Self`;
`pub async fn fetch(&self, cursor: Option<&str>, limit: usize) -> Result<(Vec<ChannelMessage>, Option<String>), HttpError>`;
`pub async fn send(&self, chat_id: &str, text: &str) -> Result<(), HttpError>`;
`pub fn owner_chat(/* configured ids */) -> ...` not needed (config lives in picochili).

- `slack.rs` — base default `https://slack.com/api`; header `Authorization: Bearer <token>`.
  `fetch`: GET `{base}/conversations.history?channel={chat}&oldest={cursor}&limit={limit}`
  → `{ok, messages:[{ts,user,text,subtype?,bot_id?,edited?}]}` (newest-first; return
  oldest-first, skip `subtype` other than none and skip `bot_id`; `edited` = has `edited`).
  `send`: POST `{base}/chat.postMessage` JSON `{"channel":chat_id,"text":text}`; error
  body `ok:false` → `HttpError::Auth` for invalid_auth/not_authed else `Protocol`.
- `discord.rs` — base default `https://discord.com`; header `Authorization: Bot <token>`.
  `fetch`: GET `{base}/api/v10/channels/{chat}/messages?after={cursor}&limit={limit}`;
  parse `id`, `author.id`, `content`, `edited_timestamp` (edited = non-null); return
  in chronological order (reverse the API's newest-first).
  `send`: POST `{base}/api/v10/channels/{chat}/messages` JSON `{"content": text}`
  (if text > 1900 chars, caller chunks; client rejects > 2000 with `Protocol`).
- `mattermost.rs` — base e.g. `https://chat.example.com`; header `Authorization: Bearer <token>`.
  `fetch`: GET `{base}/api/v4/channels/{chat}/posts?since={cursor}` →
  `{order:[...], posts:{id:{id,user_id,message,edit_at}}}` (oldest-first by `order` reversed).
  `send`: POST `{base}/api/v4/posts` JSON `{"channel_id":chat,"message":text}`.
- `matrix.rs` — base e.g. `https://matrix.example.org`; header `Authorization: Bearer <token>`.
  `fetch`: GET `{base}/_matrix/client/v3/sync?since={cursor}&timeout=0` (omit `since` if none) →
  `next_batch` + each `rooms.join[*].timeline.events[*]` where `type=="m.room.message"`
  and `content.msgtype=="m.text"`: id = event_id, sender_id = sender, chat_id = room id,
  text = content.body, edited = `content["m.relates_to"]["rel_type"]=="m.replace"`.
  `send`: PUT `{base}/_matrix/client/v3/rooms/{chat}/send/m.room.message/{txn}` with a
  unique txn (timestamp+counter) JSON `{"msgtype":"m.text","body":text}`.
- All clients: non-2xx → existing `error_for_status`-style mapping (Auth 401/403,
  Transient 429/5xx with Retry-After when present, else Protocol); bounded bodies via
  `HttpClient` JSON helper. No query-string tokens.
- Tests: response parsing (no network), 429 mapping, error body mapping.

## `pico-gateway` — generic chat channel service (owner: channel-gw)

New module `chat/` (do not modify `telegram/` internals; you may call its public
`chunk`/`Command`):
```rust
pub trait ChatApi {
    fn fetch(&self, cursor: Option<String>) -> BoxFuture<'_, Result<ChatBatch, String>>;
    fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>>;
}
pub struct ChatBatch { pub messages: Vec<ChatMessage>, pub next_cursor: Option<String> }
pub struct ChatMessage { pub id: String, pub sender_id: String, pub chat_id: String, pub text: String, pub edited: bool }
pub trait ChatState { // durable dedupe/cursor, keyed per channel name
    fn has_seen(&self, id: &str) -> BoxFuture<'_, Result<bool, String>>;
    fn record_seen(&mut self, id: &str) -> BoxFuture<'_, Result<(), String>>;
    fn cursor(&self) -> BoxFuture<'_, Result<Option<String>, String>>;
    fn set_cursor(&mut self, cursor: String) -> BoxFuture<'_, Result<(), String>>;
}
```
`ChatService { pub fn new(name: String, api: Box<dyn ChatApi>, state: Box<dyn ChatState>, handler: Box<dyn ChatHandler>, owner_id: String, chat_id: String) }`
with `owner_id`/`chat_id` as `String` (Slack ids are not numeric). Behaviour mirrors
Telegram: fetch batch from cursor → for each message in order: skip if id seen, skip
edited, skip if sender or chat not the owner (record rejection by id only, no text);
dedupe: record_seen BEFORE handling; dispatch `/status`,`/help`,`/new`,`/resume`,`/cancel`
via existing `Command::parse`, other text → `handler.on_text`; plain text chunks (reuse
telegram chunk with 3900-byte limit or a parameter); each reply sent to the message's
`chat_id`; advance cursor after batch (persist before/after ordering such that a crash
replays harmlessly thanks to seen ids). Errors must not abort the loop; bounded backoff.
`ChatHandler` mirrors `TelegramHandler` (`on_text(&mut self,text) -> Result<Vec<String>,String>`,
`on_command(Command) -> Result<Option<String>,String>`, `on_approve`, `on_deny`, `on_invalid_approval`).
`run()` loop for the daemon: poll → sleep (idle delay configurable), stop-aware via a
`stop: Arc<AtomicBool>` (or async stop token same style as TelegramService).
Tests with in-memory fakes: duplicate replay ignored, wrong owner ignored, edited
skipped, cursor persistence, command dispatch, send failure doesn't wedge cursor.

## `picochili` — integration (owner: lead, after merge)

- `ProviderConfig`: add optional `preset: Option<String>`, allow `base_url`/`kind`
  values `openai-compatible`, `anthropic`, `gemini`; preset fills base_url when
  `base_url` is empty or "preset". Keep `deny_unknown_fields`.
- New optional `[channels]` config struct with subsections `discord`, `slack`,
  `mattermost`, `matrix` (each: token_file, owner_id, chat_id, base_url?, ca_file?);
  daemon starts a ChatService per configured channel alongside Telegram. `doctor`
  lists enabled channels and provider kind/preset.
- Adapters: `picochili::adapters` builds the right ModelClient (OpenAI/Anthropic/Gemini)
  and ChatApi per channel.

---

# Addendum v5 — full provider table + remaining channels (2026-12-21)

Goal: cover every Hermes model-provider and the remaining pure-Rust-compatible
platforms. Same rules: no new crates/deps, `#![forbid(unsafe_code)]`, all network via
`pico_wire::HttpClient` (or the new bounded webhook server / raw TCP helpers), all
payloads bounded. Reference behaviour lives in
the upstream Hermes Agent repository (`plugins/model-providers/*` and
`plugins/platforms/*`) — read them for field names.

## `pico-wire` — provider presets (owner: presets-all)

Expand `presets.rs`: `openai_compatible_preset(name) -> Option<&'static str>` must cover
the OpenAI-compatible Hermes providers (case-insensitive): openrouter, deepseek, xai,
groq, mistral, together, ollama, lmstudio (existing) + actual, ai-gateway, alibaba,
alibaba-coding-plan, arcee, commandcode, deepinfra, fireworks, gmi, huggingface,
kilocode, kimi-coding, meta-ai, minimax, nebius-token-factory, nous, novita, nvidia,
ollama-cloud, opencode-zen, router, stepfun, upstage, xiaomi, zai, qwen-oauth
(base https://portal.qwen.ai/v1). Names requiring non-Bearer auth or custom signing
(anthropic, azure-foundry, bedrock, vertex, openai-codex) are NOT presets; add
`pub fn preset_requires_native_auth(name: &str) -> Option<&'static str>` returning a
short reason for those five. Tests for every name + case-insensitivity.

## `pico-wire` — bounded webhook HTTP server (owner: webhook-wire)

New `webhook.rs`:
```rust
pub struct WebhookConfig { pub bind: String, pub path: String, pub secret: String,
    pub max_body: usize /* default 65536 */, pub max_connections: usize /* 8 */, pub read_timeout_secs: u64 /* 5 */ }
pub struct WebhookRequest { pub method: String, pub path: String, pub headers: Vec<(String, String)>, pub body: Vec<u8> }
pub trait WebhookHandler { fn handle(&self, req: &WebhookRequest) -> Result<u16, String>; }
pub async fn serve(config: WebhookConfig, handler: std::sync::Arc<dyn WebhookHandler + Send + Sync>, stop: Arc<tokio::sync::Notify> or AtomicBool) -> Result<(), String>
```
Rules: plain HTTP/1.1 (documented: put behind a TLS reverse proxy), one path only,
auth = header `x-pico-secret` OR query `?secret=` compared in constant time (do not log
secrets), wrong path/secret → 404, body > max_body → 413 without buffering, malformed
request line/header → 400, header block > 8 KiB rejected, per-connection read timeout,
at most max_connections concurrent (extra → 503), `Connection: close`, response JSON
`{"ok":true}` / error. Tokio is already a dependency of pico-wire? If not, check
Cargo.toml: use `std::net::TcpListener` + blocking pool? NO — inspect existing deps:
if tokio isn't in pico-wire, implement with std threads capped to 1 + nonblocking poll
or add `tokio` with `net` feature only if already present in workspace (it is, in other
crates; adding the same workspace dep to pico-wire Cargo.toml is allowed, no new
external crate). Tests: auth ok/bad, 413, header limit, path mismatch, concurrent cap
via loopback TcpStream, timeout.

## `pico-wire` — webhook-driven channel clients (owner: channels-webhook)

New pure parsers + send clients (payloads referenced from Hermes plugins):
- `whatsapp_cloud.rs`: `parse_webhook(&[u8]) -> Vec<ChannelMessage>` (entry[].changes[].value.messages[]:
  id, from = sender, chat_id = from, text = text.body; ignore statuses) and
  `WhatsAppCloudClient::send(&self, to: &str, text: &str)` POST
  `{base}/{phone_number_id}/messages` Bearer, JSON `{messaging_product:"whatsapp",to,type:"text",text:{body}}`.
- `sms.rs`: `parse_twilio(&[u8]) -> Vec<ChannelMessage>` (form-urlencoded: From,
  To, Body, MessageSid; strip `whatsapp:` prefix) and `TwilioClient::send(&self, from, to, text)`
  POST `https://api.twilio.com/2010-04-01/Accounts/{sid}/Messages.json`
  (Basic auth sid/token, form body To/From/Body).
- `google_chat.rs`: `parse_event(&[u8]) -> Vec<ChannelMessage>` (type
  MESSAGE, message.name as id, message.sender.name, message.space.name, message.text,
  skip sender.type=="BOT", edited = message.lastUpdateTime != message.createTime) and
  `send(&self, space: &str, text: &str)` POST `{base}/v1/{space}/messages` Bearer.
- `line.rs`: `parse_events(&[u8]) -> Vec<ChannelMessage>` (events[].type=="message" and
  message.type=="text": message.id, source.userId (fallback source.groupId/roomId),
  chat_id = source.userId for 1:1 else groupId/roomId, text = message.text) and
  `push(&self, to: &str, text: &str)` POST `{base}/v2/bot/message/push` Bearer
  JSON `{to,messages:[{type:"text",text}]}`.
- `teams.rs`: `parse_activity(&[u8]) -> Vec<ChannelMessage>` (type=="message": id,
  from.id, conversation.id, text stripped of `<at>...</at>`; skip from.role=="bot") and
  `TeamsClient` (tenant_id, client_id, client_secret_file): token via POST
  `https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token` scope
  `https://api.botframework.com/.default` (cache in memory with expiry, bounded),
  send POST `{base}/v3/conversations/{conversation_id}/activities` JSON
  `{type:"message",text}`.
- `ntfy.rs`: `fetch(&self, topic: &str, since: Option<&str>)` GET
  `{base}/{topic}/json?poll=1&since={since}` Bearer optional (parse one JSON object per
  line: event=="message", id, topic, message as text; chat_id=topic, sender_id="ntfy")
  and `send(&self, topic: &str, text: &str)` POST `{base}/{topic}` body=text.
- All: `ChannelMessage` from `channel.rs`; error mapping as existing clients; tests for
  parsing each payload + malformed/empty + send rejection on 4xx/5xx using pure parsing
  helpers (no network).

## `pico-wire` — IRC + email (owner: channels-tcp)

New `irc.rs` and `email.rs`:
- IRC: `IrcClient` over std/tokio TCP: connect(host:port), optional PASS, NICK, USER,
  JOIN #chan, read lines (bounded 1024 B, max 512 per batch), handle PING → PONG,
  parse `:nick!user@host PRIVMSG #chan :text` → `ChannelMessage{id: synthetic
  "{nick}:{monotonic}" or message tag, sender_id:nick, chat_id:chan, text, edited:false}`,
  ignore own nick; `send(&self, chan, text)` sends PRIVMSG with CRLF, rejects text with
  CR/LF. Config: host, port, nick, channels, optional password_file (SASL not required).
- Email: `EmailConfig{ imap_host, imap_port(993), smtp_host, smtp_port(587|465),
  username, password_file, mailbox("INBOX"), allowed_senders: Vec<String> }`.
  `fetch_unseen()`: IMAP over TLS (implicit 993; STARTTLS for 587 only for SMTP):
  LOGIN, SELECT INBOX, UID SEARCH UNSEEN, UID FETCH <uid> BODY.PEEK[] (bounded 64 KiB),
  parse headers From / Message-ID / Subject and simple text/plain body (multipart:
  first text/plain part; base64/quoted-printable decode minimal), mark \Seen via UID
  STORE +FLAGS (\Seen), return `ChannelMessage{id=Message-ID, sender_id=From, chat_id=allowed
  recipient, text:"Subject\n\nBody", edited:false}`; `send(&self, to, subject, body)`:
  SMTP EHLO/STARTTLS/AUTH LOGIN/MAIL FROM/RCPT TO/DATA, CRLF-dot-stuffing, reject
  CR/LF in header fields. If `pico_wire::tls` does not expose a raw TLS stream
  connector, add a minimal bounded one there (no dependency change; rustls already
  used) and keep it private-or-pub as needed. Tests: pure parsers (IMAP fetch response,
  RFC822 headers/body/base64/QP, IRC PRIVMSG/PING lines) without network.

## `pico-gateway` — webhook channel processing (owner: webhook-gw)

New `crates/pico-gateway/src/webhook_channel.rs`:
```rust
pub trait ChatSender: Send + Sync { fn send(&self, chat_id: String, text: String) -> BoxFuture<'_, Result<(), String>>; }
pub struct WebhookChannel { /* name, owner_id, chat_id, state: Box<dyn ChatState>, handler: Box<dyn ChatHandler>, sender: Arc<dyn ChatSender>, max_reply_bytes: usize */ }
impl WebhookChannel {
    pub fn new(name: String, owner_id: String, chat_id: String, state: Box<dyn ChatState>, handler: Box<dyn ChatHandler>, sender: Arc<dyn ChatSender>) -> Self;
    pub async fn process(&mut self, messages: Vec<ChatMessage>) -> Result<WebhookReport, String>;
}
pub struct WebhookReport { pub executed: usize, pub duplicates: usize, pub ignored_edited: usize, pub rejected: usize, pub replies_sent: usize, pub send_failures: usize }
```
Behaviour identical to ChatService.filtering (owner+chat match, edited skip, dedupe via
ChatState record_seen BEFORE handling, commands via Command::parse, chunked replies
through ChatSender to the message chat_id, send failures counted not fatal). Reuse
`chat::chunk_text` and `ChatMessage` types. Unit tests with fakes: owner reply, wrong
sender/chat rejected without handler call, duplicate replay ignored, command dispatch,
chunking, sender error counted. (Inbound HTTP/wiring is done by the lead.)

## `picochili` — integration (owner: lead, after merge)

`[channels.whatsapp_cloud|sms|google_chat|line|teams|ntfy|irc|email]` config sections,
webhook server wiring per incoming channel (bind/path/secret_file), daemon tasks, doctor
output, adapters. Out of scope and documented as such: WhatsApp (bridge), Signal,
Simplex, BlueBubbles (macOS bridge), Buzz, Photon, Raft — they need external bridges
or proprietary runtimes and cannot be strict pure-Rust on-device.

---

# Addendum v6 — M1 P0 slice: pure-Rust TLS default, web tools, sandboxed terminal (2026-12-21)

Roadmap: `docs/ROADMAP.md`. Core stays ≤ 100 MB; new tools are opt-in Cargo features,
approval/allowlist gated, output-bounded.

## `pico-wire` — pure-Rust TLS default (owner: tls-rust)

- Make the pure-Rust `rustcrypto` provider the **default** feature set of `pico-wire`
  (e.g. default = ["rustcrypto"], ring kept as an optional feature), provided the
  whole workspace builds and the existing TLS/e2e tests pass with it. No verification
  is ever disabled. If any test fails because the pure provider lacks an algorithm
  needed by the fixtures, report the exact failure and do NOT flip the default.
- Keep `tls.rs` public API unchanged. Update `docs/decisions/0001-tls-provider.md`
  with the measured outcome (tests, binary size, any latency note). Report the
  dependency inventory (`cargo tree -p pico-wire`, note any C/asm left — there must be
  none in the pure default).
- Also remove the "ring" mention from the default build path in docs/STATUS.

## `pico-tools` — web tools (owner: web-tools)

New `crates/pico-tools/src/web.rs` (exported as `pub mod web;`), sync, no new deps:
```rust
pub struct WebConfig { pub search: SearchBackend, pub ca_file: Option<PathBuf>,
    pub timeout_secs: u64 /*10*/, pub max_bytes: usize /*262144*/, pub max_text_bytes: usize /*16384*/, pub allow_private: bool /*false*/ }
pub enum SearchBackend { None, Searxng { base_url: String }, Brave { api_key: String } }
pub struct WebTools { /* … */ }
impl WebTools { pub fn new(config: WebConfig) -> Self; }
impl pico_agent::ToolExecutor for WebTools { /* specs + execute */ }
```
- `web_fetch` args `{"url": "..."}`: GET (https only, or http for loopback when
  `allow_private`), bounded: reject non-http(s) scheme, refuse private/loopback/
  link-local literal IPs unless `allow_private` (no DNS rebinding deep check — resolve
  not required; document), follow at most 3 redirects same-scheme, cap response at
  `max_bytes`, strip HTML to text (simple tag/script/style/entity stripper, no deps),
  truncate to `max_text_bytes` with a truncation marker. Output JSON
  `{"status":200,"url":"...","text":"...","truncated":bool}`.
- `web_search` args `{"query": "..."}` (max 512 bytes): SearxNG GET
  `{base}/search?q=...&format=json` parse `results[{title,url,content}]` top 8; Brave
  GET `https://api.search.brave.com/res/v1/web/search?q=...&count=8` header
  `X-Subscription-Token`, parse `web.results`. Backend `None` → ToolOutcome denial
  "web search not configured". Output bounded text list.
- Blocking HTTP: implement over `std::net::TcpStream` + `pico_wire::tls` raw connector
  (pure Rust, bounded read/write timeouts, HTTP/1.1, Content-Length + chunked +
  Connection: close, single request, no pool). Validate TLS hostname. Never log URLs
  with credentials.
- Tests: loopback std TcpListener HTTP server (plain, `allow_private=true`) for
  fetch/chunked/redirect/oversize/truncation; HTML strip; private-IP refusal;
  search parse with canned JSON; disabled backend denial.

## `pico-tools` — sandboxed terminal tool (owner: terminal-tool)

New `crates/pico-tools/src/terminal.rs` (exported `pub mod terminal;`), sync, no new deps:
```rust
pub struct TerminalConfig { pub enabled: bool /*true*/, pub allow_commands: Vec<String> /*empty = deny all*/,
    pub timeout_secs: u64 /*30*/, pub max_output_bytes: usize /*16384*/, pub cwd_subdir: Option<String>,
    pub shell: bool /*true; `/bin/sh -c` mode, pipes/redirects allowed, allowlist not consulted*/ }
pub struct TerminalTool { /* root: PathBuf, config */ }
impl TerminalTool { pub fn new(workspace_root: PathBuf, config: TerminalConfig) -> Self; }
impl pico_agent::ToolExecutor for TerminalTool { /* spec "terminal", execute */ }
```
- Spec name `terminal`, args `{"command": "...", "cwd": "optional/relative"}`.
- Parsing: split argv without a shell (simple quote-aware tokenizer; no pipes, no
  redirects, no env expansion). First token must be in `allow_commands` (exact name, or
  basename match). If `enabled == false` or allowlist empty → denial outcome.
- Execution: `std::process::Command::new(argv[0])` with args, `current_dir` resolved
  inside workspace (reject `..`/absolute/symlink escape via `canonicalize` check),
  `env_clear()` then set only `PATH` (`/usr/bin:/bin`; shell mode adds the usual
  sbin/local dirs), `HOME`=workspace, `LANG=C.UTF-8`, `stdin(Stdio::null())`, piped
  stdout/stderr, own process group (`process_group(0)`) and process-group SIGKILL +
  wait on timeout (poll with short sleeps; capture in reader threads bounded to
  `max_output_bytes + 1` so a chatty child cannot exhaust memory; on timeout report
  `timed_out: true`).
- Shell mode (`[tools.terminal] shell = true`, default; set `shell = false` for the allowlist): runs
  `/bin/sh -c <command>` (pipes, redirections, expansion, `&&`); `allow_commands`
  is not consulted but `enabled`, workspace-confined cwd, cleared env, timeout,
  bounded output and the owner-approval gate all still apply. Intended for
  Hermes-like workflows on owner-approved turns; never enabled in the minimal
  profile.
- Output JSON: `{"exit_code": Option<i32>, "stdout": "...", "stderr": "...",
  "timed_out": bool, "truncated": bool}`; both streams truncated to
  `max_output_bytes` total-ish with marker.
- Tests: `echo hi` allowed → exit 0/stdout; command not in allowlist denied; `enabled=false`
  denied; `..` cwd rejected; timeout kills `sleep 5` with timeout 1; output cap with
  `yes`/`seq` bounded; argv tokenizer quotes; no shell metachar interpretation
  (`echo a; rm -rf /` runs `echo` with literal arg).

`picochili` integration (config sections `[tools.web]`, `[tools.terminal]`, doctor,
AgentTools wiring, approval requirement for terminal when configured) is done by the
lead after merge.

---

# Addendum v7 — M1 continued: MCP, TUI, OAuth (2026-12-21)

Reference behaviour: upstream Hermes Agent (MCP client/server, CLI/TUI, OAuth
provider plugins). Rust-only; verification never disabled; payloads bounded.

## `pico-mcp` — MCP client + server (owner: mcp)

Crate skeleton exists at `crates/pico-mcp` (workspace member; deps serde, serde_json,
pico-agent, pico-wire, tokio[rt,net,time,sync,io-util,process]; NO new external deps).
`#![forbid(unsafe_code)]`.
- JSON-RPC 2.0 core: `Request{jsonrpc:"2.0",id,method,params}`, `Response{jsonrpc,id,result|error}`,
  `Notification` (no id), error codes -32700 parse, -32600 invalid request, -32601 method
  not found, -32602 invalid params, -32603 internal. Bounded message size (default 1 MiB
  → error, never OOM).
- Client over **stdio**: `StdioClient::start(command: &str, args: &[String], env: &[(String,String)])`
  spawns child with tokio::process::Command (stdio piped, stderr inherited or null);
  newline-delimited JSON messages on stdin/stdout; handshake `initialize`
  (protocolVersion "2025-06-18", clientInfo `{name:"picochili",version}`, capabilities
  `{tools:{}}`) → expect result → send `notifications/initialized`.
  `list_tools() -> Result<Vec<McpTool>, McpError>` where
  `McpTool{name, description, input_schema: serde_json::Value}` maps to
  `pico_agent::ToolSpec` (name prefixed `mcp__{server}__{tool}` by caller helper
  `prefixed_specs(server, tools)`), and `call_tool(name, arguments_json) -> Result<String, McpError>`
  (sends tools/call `{name, arguments: parsed JSON object}`, returns first text content
  block joined, error → Err). Request ids monotonic; one in-flight request at a time
  (mutex) with timeout (default 30 s); kill child on Drop.
- Client over **Streamable HTTP**: `HttpClient::new(base_url, token: Option<String>)`
  POST JSON-RPC to endpoint with headers `Accept: application/json, text/event-stream`,
  `Content-Type: application/json`, optional `Authorization: Bearer`, capture
  `Mcp-Session-Id` response header and send it on later requests; accept either JSON
  response or SSE stream (`event: message` / `data:` lines) — reuse pico_wire SseDecoder.
  Same initialize/list_tools/call_tool API. Uses `pico_wire::HttpClient`.
- Server: `McpServer` over stdio (tokio stdin/stdout lines): handles initialize,
  notifications/initialized (ignore), tools/list (returns `{tools:[{name,description,inputSchema}]}`
  from an injected `Vec<ToolSpec>`), tools/call → calls an injected
  `Box<dyn FnMut(&str, &str) -> Result<String, String>>` executor and returns
  `{content:[{type:"text",text:...}]}` or JSON-RPC error for unknown tool; ping → `{}`.
- Tests (no network): JSON-RPC encode/decode round-trip + error codes + oversized
  message rejected; stdio client+server round-trip via an in-process duplex pair or by
  spawning `sh -c 'cat'`? Prefer in-process: factor `serve_lines<R: AsyncBufRead, W: AsyncWrite>`
  and `ClientTransport` trait so tests use tokio::io::duplex; initialize handshake,
  tools/list, tools/call, error path, timeout. HTTP client parsing: pure response parser
  tests with canned JSON/SSE bytes + 401/500 mapping. Summary under 25 lines, push feat/mcp.

## `pico-tui` — interactive TUI (owner: tui)

Crate skeleton exists at `crates/pico-tui` (ratatui 0.29 + crossterm 0.28 declared; pure
Rust crates allowed for this crate only; workspace `cargo test --workspace` will fetch
them). `#![forbid(unsafe_code)]`.
- Public API: `pub trait Backend: Send { fn send(&mut self, prompt: &str) -> BackendEvent; }`
  — simpler: callback style: `pub trait ChatBackend { fn submit(&mut self, prompt: &str, on_event: &mut dyn FnMut(BackendEvent)); }`
  with `pub enum BackendEvent { Delta(String), ToolCall{name:String, summary:String}, Done{text:String}, Error(String) }`
  (the binary supplies the real backend; unit tests use a fake). Plus
  `pub struct TuiApp { /* messages: Vec<Role/line>, input: String, scroll, status */ }` with
  pure state methods testable without a terminal: `new()`, `on_key(crossterm::event::KeyEvent) -> TuiAction`,
  `TuiAction::{None, Submit(String), Quit, Command(String)}`, `push_user(&str)`,
  `apply_event(BackendEvent)`, `render_lines(width: u16) -> Vec<String>` or ratatui buffer via `draw(frame: &mut Frame, area: Rect)`.
  Commands: `/help`, `/clear`, `/quit`, `/new`, `/status` handled by App; `/approve`/`/deny`
  passed through as Command too.
- `pub fn run(backend: impl ChatBackend + 'static, title: &str) -> std::io::Result<()>`:
  ratatui + crossterm event loop (alternate screen, raw mode with RAII restore on
  error/panic guard via Drop), keys: Enter submit, Backspace, Ctrl+C/Ctrl+D quit, PgUp/PgDn scroll,
  typing, status line (model/status placeholder configurable), streaming deltas appended,
  tool calls shown as one-line timeline entries, bounded scrollback (e.g. 2000 lines).
  Must not allocate unbounded on long output (cap per message).
- `pub fn run_scripted` not needed; tests must not require a TTY: test TuiApp state
  machine, key handling (use crossterm KeyEvent::new), render into a ratatui TestBackend
  buffer and assert some text appears.
- Verify: export CARGO_TARGET_DIR=<shared-target-dir>; cd worktree;
  cargo test -p pico-tui --locked (first run may fetch crates; if network fetch fails,
  report the exact error and keep the pure-state API + unit tests compiling without
  ratatui by gating the ratatui rendering behind the feature `tui-render`? Only if fetch
  truly fails.); cargo fmt --all; cargo clippy -p pico-tui --all-targets --locked -- -D warnings;
  cargo test --workspace --locked. Note Cargo.lock changes are expected — commit them.
  Push feat/tui. Summary under 25 lines.

## `pico-wire` — OAuth 2.0 device code + token store (owner: oauth)

New `crates/pico-wire/src/oauth.rs` (exported `pub mod oauth;`), pure HTTPS through
`HttpClient`, no new deps:
- `pub struct OAuthProvider { pub name: &'static str/String, pub client_id: String, pub device_code_url: String, pub token_url: String, pub scopes: Vec<String>, pub audience: Option<String> }`
  with `pub fn presets() -> Vec<OAuthProvider>` covering at least: `qwen` (Device Code flow
  at https://chat.qwen.ai — read the upstream Hermes Agent `plugins/model-providers/qwen-oauth`
  and openrouter/auth docs for real endpoints/client_id; if a provider uses PKCE loopback
  rather than device code, document it and skip with a clear note) and `github-copilot`-style
  or `openai-codex` only if the Hermes plugin shows a device-code endpoint; otherwise
  provide a generic builder + `qwen` preset only (do not invent endpoints).
- `pub struct DeviceCode { device_code, user_code, verification_uri, interval_secs, expires_in_secs }`;
  `pub async fn start_device_flow(http: &HttpClient, p: &OAuthProvider) -> Result<DeviceCode, HttpError>`
  (POST form to device_code_url, parse JSON);
  `pub async fn poll_token(http: &HttpClient, p: &OAuthProvider, code: &DeviceCode) -> Result<OAuthTokens, HttpError>`
  (POST form grant_type=urn:ietf:params:oauth:grant-type:device_code, handle
  authorization_pending/slow_down/expired/denied error strings → Transient/Protocol);
  `pub async fn refresh(http, p, refresh_token) -> Result<OAuthTokens, HttpError>`
  (grant_type=refresh_token, keep old refresh_token if response omits it).
  `pub struct OAuthTokens { access_token, refresh_token: Option<String>, expires_at_epoch_secs: Option<u64>, token_type }`.
- Durable token store: `pub struct TokenStore { path: PathBuf }` with `load(provider)->Result<Option<OAuthTokens>, String>`,
  `save(provider,&OAuthTokens)->Result<(),String>` (JSON file, 0600 perms unix via std::os::unix::fs::PermissionsExt, atomic temp+rename, never log tokens), `remove(provider)`.
- Timeline: token expiry helper `is_expired(&OAuthTokens, now_epoch)` with 60 s skew.
- Tests: pure parsing of device-code/token JSON, error mapping for authorization_pending/slow_down/access_denied/expired_token, refresh keeping refresh_token, TokenStore round-trip/0600/atomic; no network (factor response parsing functions).
- Do not wire into provider config (lead does). Push feat/oauth. Summary under 20 lines.

---

# Addendum v8 — P1: plugin/hook system, native SSH client (2026-12-21)

## `pico-ext` — plugins + hooks (owner: hooks)

Crate skeleton `crates/pico-ext` (serde, serde_json, toml; no new external deps).
`#![forbid(unsafe_code)]`.
- `HookEvent` enum (serde tag `event`, snake_case): `TurnStart{channel,session_id}`,
  `TurnEnd{channel,session_id,ok}`, `ToolBefore{tool,arguments_json}`,
  `ToolAfter{tool,result_json}`, `MessageReceived{channel,sender,text}`.
- Manifest TOML: `[[hook]] name=..., command=[argv...] (no shell), events=["turn_start",...], timeout_secs=5 (default), cwd: Option<String>`.
  `HooksConfig::parse(toml_str) -> Result<Vec<Hook>, String>` with validation (non-empty
  name/command/events, known event names, timeout 1..=60). `HookRegistry::new(hooks, max_output_bytes=16384)`.
- `HookRegistry::run(&self, event: &HookEvent) -> HookDecision` where
  `HookDecision::{Allow, Block{reason}, Modify{arguments_json: Option<String>, text: Option<String>}}`:
  runs hooks subscribed to that event in order; child process spawned with
  `std::process::Command` (env_clear + minimal env, stdin = JSON event, stdout captured
  bounded, stderr null or bounded-inherit), timeout kill; stdout parsed as JSON object
  `{"action":"allow"|"block"|"modify","reason":optional,"arguments_json":optional,"text":optional}`.
  Malformed/hook error/timeout → fail-open (Allow) and record error string in
  `HookOutcome{decision, ran, errors}` returned by `run_detailed`. First Block/Modify
  stops the chain (subsequent hooks skipped, counted).
- `detect_plugins(dir) -> Vec<PluginInfo{name, version, description, kind}>` scanning
  `dir/*/plugin.toml` (name, version, description, optional `type = "hook"|"mcp"|"skill"`),
  bounded (max 64 plugins, 4 KiB per manifest), errors skipped with a warning list.
- Tests: manifest parse/validation, event filtering, decision chain with echo-based
  hooks (`/bin/echo '{"action":"block","reason":"nope"}'` etc.), timeout hook (`/bin/sleep 5`,
  timeout 1 → fail-open + error recorded), malformed JSON fail-open, output cap,
  plugin scan on tempdir. No network. Push feat/hooks. Summary under 20 lines.

## `pico-tools` — native SSH client (owner: ssh)

Evaluate then implement `crates/pico-tools/src/ssh.rs` (features: add `ssh` optional
feature in pico-tools Cargo.toml; pure-Rust crate `russh` + `russh-keys`/`ssh-key`
allowed ONLY if a pure-Rust crypto backend (no ring/aws-lc/openssl/cc) can be selected;
check `cargo info russh` / crate features first — if the only option compiles C code,
STOP and report the blocker without adding the dependency).
API: `SshConfig{ known_hosts_file: PathBuf, key_file: Option<PathBuf>, password_env? (no),
timeout_secs=15, max_output_bytes=16384 }`, `SshTool` implementing `ToolExecutor` spec
`ssh_exec` with args `{"host":"user@host:22","command":"..."}`: host key must be present
in known_hosts (reject unknown/mismatch, never auto-accept), key auth from key_file
(0600), no shell expansion beyond remote command string as-is? Bound: single exec
channel, capture stdout+stderr bounded, timeout closes channel. Tests without network:
known_hosts parsing/matching pure functions, host spec parsing, refusal of unknown key.
If the backend requires C, do not change Cargo.toml; write the pure parsers in ssh.rs
with a feature-off stub returning Denied("ssh feature not built") and document. Push
feat/ssh. Summary under 20 lines.

---

# Addendum v9 — P1: multimodal attachments, sub-agent delegation (2026-12-21)

## `pico-wire` + `pico-store` — multimodal attachments (owner: attach-mm)

- `pico-wire/src/attach.rs` (new, exported): `Attachment{ id: String, media_type: String, data_base64: String, name: Option<String>, size_bytes: usize }`
  and `UserContent` enum { Text(String), Parts(Vec<ContentPart>) } where
  `ContentPart::{Text{text}, Image{attachment}}`; helpers:
  `openai_user_content(&UserContent) -> serde_json::Value` (text → string; image →
  `[{"type":"text","text":...},{"type":"image_url","image_url":{"url":"data:{media_type};base64,{data}"}}]`),
  `anthropic_user_content(&UserContent) -> Vec<Value>` (`{"type":"text",...}` /
  `{"type":"image","source":{"type":"base64","media_type","data"}}`),
  `gemini_parts(&UserContent) -> Vec<Value>` (`{"text":...}` / `{"inline_data":{"mime_type","data"}}`).
  Keep existing text-only request serialization byte-identical when content is Text
  (existing provider tests must stay green). Wire `UserContent` into the request builders
  of openai.rs / anthropic.rs / gemini.rs only where a user message's content is emitted
  (add an override path e.g. `ChatRequest.user_content: Option<UserContent>` or a
  `ChatMessage` content extension that defaults to text) — choose the least invasive
  design and document it.
- `pico-store/src/attachments.rs` (new, exported): `AttachmentStore::new(root: PathBuf)`
  with `put(&self, bytes: &[u8], media_type: &str, name: Option<&str>) -> Result<AttachmentMeta{id,media_type,name,size_bytes,sha256,path}, StoreError>`
  (max 5 MiB per file, sha256 id, atomic temp+rename, `0600` perms), `get(&self, id) ->
  Result<Vec<u8>, StoreError>` bounded, `list(&self) -> Vec<AttachmentMeta>` bounded 256,
  `remove(&self, id)`. Reject path traversal ids.
- Tests: each serializer helper for text/image; existing provider serialization unchanged;
  AttachmentStore round-trip, 5 MiB cap, bad id rejected, permissions on unix. Push feat/attach-mm.

## `pico-agent` — sub-agent delegation (owner: subagent)

New `crates/pico-agent/src/subagent.rs` (exported `pub mod subagent;`), no new deps,
`#![forbid(unsafe_code)]`:
- `SubAgentSpec{ name: String, system_prompt: String, max_turns: u32 /*default 4, cap 8*/,
  allowed_tools: Vec<String> /*empty = none*/, max_output_bytes: usize /*8192*/ }`.
- `SubAgentResult{ name, summary: String, turns: u32, tool_calls: u32, stopped: SubAgentStop }`
  with `SubAgentStop::{ Completed, MaxTurns, BudgetExhausted, Cancelled, Error(String) }`.
- `SubAgentRunner` that runs a nested conversation with its own message list (system
  prompt from spec + user task), using a filtered `ToolExecutor` that only exposes tools
  whose names are in `allowed_tools` (others denied), sharing a parent budget/cancellation
  handle (inspect pico-agent turn.rs / budget types: reuse existing `Budget`/cancellation
  token types; if none, add a small `DelegationBudget{max_turns_total, max_tool_calls_total}`
  shared via Arc<Mutex>). Returns summary = last assistant text truncated to
  max_output_bytes; recursion denied by default (a sub-agent's executor must not expose
  any delegation tool named "delegate"/"subagent").
- Tests with the crate's existing fake/stub ModelClient (inspect how turn.rs tests fake
  the client): simple completion, max turns stop, tool allowlist filtering, budget
  exhaustion, output truncation, recursion denied. Do NOT modify the public turn API
  beyond additive changes; keep all existing tests green. Push feat/subagent.

---

# Addendum v10 — wire P1 crates into the `picochili` binary (2026-12-21)

All edits in `crates/picochili/**`. Existing configs must keep working (serde defaults,
`deny_unknown_fields` preserved). Never log secrets/tokens. All subprocesses bounded.

1. **TUI** — `picochili tui [--config PATH] [--session ID]`: new module `tui_cmd.rs`
   implementing `pico_tui::ChatBackend` on top of the existing one-shot turn pipeline
   (context + SSE stream + AgentTools + approvals). Streaming deltas → `BackendEvent::Delta`,
   tool calls → `ToolCall`, final text → `Done`, errors → `Error`. Commands from the TUI
   (`/status`, `/new`, `/approve <nonce>`, `/deny <nonce>`, `/resume [id]`) handled like
   the Telegram/CLI counterparts where feasible; `/cancel` optional. `pico_tui::run(backend, title)`.
2. **MCP** — config `[mcp]` with `[[mcp.server]] name, transport = "stdio"|"http",
   command/args/env (stdio) or url/token_file (http), timeout_secs default 30,
   enabled default true`. On `run`/`tui`/daemon startup: connect enabled servers via
   `pico_mcp` (bounded: max 4 servers, expose specs `mcp__{server}__{tool}` via
   `prefixed_specs`), route `mcp__*` tool calls to `call_tool`, report per-server errors
   without failing the turn. `doctor` lists servers. Feature/compile safe: picochili
   may depend on pico-mcp crate.
3. **Hooks** — config: `[hooks]` inline `hooks = [{name, command, events, timeout_secs}]`
   (or `dir` with `hooks.toml` — pick one, document) → `pico_ext::HooksConfig::parse` +
   `HookRegistry`; call `turn_start`/`turn_end`/`tool_before`/`tool_after` in run/tui;
   `tool_before` decision Block → tool denied; Modify.arguments_json replaces args;
   fail-open already built in. `doctor` shows hook count.
4. **OAuth** — `picochili auth login <provider>` / `auth status` / `auth logout <provider>`
   using `pico_wire::oauth` (device code: print verification URI + user code, poll until
   token or timeout, save via `TokenStore` under `data_dir/oauth/`). Provider config
   `kind = "xai-oauth"` (or preset `xai-oauth`) uses stored access token as Bearer
   (refresh on expiry via `refresh`), base_url from provider presets; never print token.
5. **Failover** — provider config adds optional `[[provider.fallback]]` list (same fields
   as `[provider]`) or `fallbacks: Vec<ProviderConfig>`; wrap ModelClient so transient
   errors (HTTP 429/5xx, network/timeouts) on the primary try fallbacks in order (max 1
   attempt per provider per call, 1-2 retries total as before); non-transient (400/401/403)
   do not fail over silently unless config `failover_on_auth = true`? Keep simple:
   transient only. `doctor` prints the chain; `status` shows active provider.
6. **Sub-agent tool** — optional `[tools.subagent]` {enabled=false, max_turns=4 (cap 8),
   max_total_tool_calls=16, allowed_tools=[]} → tool `delegate` {name?, task} using
   `pico_agent::subagent::SubAgentRunner` with the same model client, filtered tools
   (default = read-only workspace tools unless allowed_tools given; never delegate).
   Results truncated 8 KiB. Requires approval like terminal? No: read-only default, no
   approval; document.
7. **Attachments** — `run --attach PATH` (repeatable, max 3, PNG/JPEG/WebP/GIF, <=5 MiB):
   store via `pico_store::attachments::AttachmentStore` then pass `ChatRequest.user_content`
   with text prompt + image parts to the provider. TUI/daemon attachment handling optional.
8. **Doctor/status** — show tui available, mcp servers, hooks, oauth tokens present (bool),
   failover chain, subagent enabled, attachments dir. No secrets.

Tests: config parse/defaults/validation for each new section; MCP routing with a fake
transport if feasible or spec/prefix tests; hooks block/modify with `/bin/echo`; auth
login helpers with canned device-code parse (no network); failover with fake ModelClient
(primary 500 → fallback answers; 401 does not fail over); subagent spec filtering; attach
CLI reads a tiny PNG fixture into AttachmentStore and builds user_content; doctor output.
Keep all 690 existing tests green. Push feat/integration-v10; report deviations.

---

# Addendum v11 — P2 wave 1: embeddings/semantic memory, voice, A2A, CDP, distribution (2026-12-22)

All pure Rust, no new external deps unless explicitly stated; bounded inputs/outputs;
no secrets in logs; existing tests stay green (733 on main).

## `pico-wire` — embeddings + `pico-store` — semantic index (owner: embeddings)

- `pico-wire/src/embeddings.rs`: `EmbeddingConfig{ base_url, model, api_key_header?
  (default "Authorization: Bearer {key}"), ca_file?, timeout_secs=30 }`,
  `EmbeddingClient::new(config, key: String)`; `embed(&self, texts: &[String]) ->
  Result<Vec<Vec<f32>>, HttpError>` POST `{base_url}/embeddings` JSON
  `{model, input: texts}` (batch <= 64, each text <= 8192 bytes, dims <= 4096,
  response `{data:[{embedding:[...],index}]}` sorted by index, reject non-finite).
  Pure response parser `parse_embeddings_response(body, expected_count) -> Result<...>`.
- `pico-store/src/semantic.rs`: `SemanticIndex{ path (JSON file), max_entries=10_000,
  dims: usize }`; `upsert(id, text, vector, meta: Option<String>)` (reject wrong dims /
  non-finite, text <= 4096 B), `search(query_vector, top_k<=20) -> Vec<SemanticHit{id,
  text, score (cosine), meta}>` (skip dims mismatch), `remove(id)`, `len()`, `save()` /
  `load(path)` atomic temp+rename 0600, bounded file size (refuse > 64 MiB on load).
- Tests: canned JSON response parse (ordering by index, count mismatch, NaN rejected),
  cosine ranking, dims check, persistence round-trip, max entries, bad vector refused.

## `pico-wire` — voice STT/TTS client (owner: voice)

- `pico-wire/src/voice.rs`: `VoiceConfig{ base_url, stt_model="whisper-1",
  tts_model="tts-1", voice="alloy", timeout_secs=60 }`, `VoiceClient::new(config,key)`:
  `transcribe(&self, audio: &[u8], filename: &str, mime: &str) -> Result<String, HttpError>`
  (POST `{base}/audio/transcriptions`, multipart/form-data built by hand: fields model,
  file; response JSON `{text}`), `speak(&self, text: &str) -> Result<Vec<u8>, HttpError>`
  (POST `{base}/audio/speech` JSON `{model, voice, input}` text <= 4096 B; audio bytes
  response <= 10 MiB, reject non-audio content-type), pure helpers `build_multipart`,
  `parse_transcription`, percent/quote escaping for multipart names. Tests: multipart
  body structure with CRLF boundaries and file bytes, parse transcription, size limits,
  missing text error (no network).

## `pico-ext` — A2A + CDP feasibility (owner: a2a-cdp)

- `pico-ext/src/a2a.rs`: pure protocol types: `AgentCard{ name, description, url,
  version, capabilities: Vec<String>, default_input_modes: Vec<String>,
  default_output_modes: Vec<String>, skills: Vec<AgentSkill{id,name,description}> }` JSON
  builder/parser (`AgentCard::to_json`, `from_json` with required-field validation);
  `TaskState` enum {Submitted, Working, InputRequired, Completed, Canceled, Failed};
  `A2aTask{ id, session_id, state, messages: Vec<Message{role, parts: Vec<String>}> }`,
  transition rules (legal state changes; `transition(state) -> Result<(), String>`),
  `TaskStore` in-memory bounded (256 tasks) with `get/put/list`. Also a helper
  `handle_a2a_request(method: &str, path: &str, body: &[u8], card: &AgentCard) -> (u16, Vec<u8>)`
  implementing: GET `/.well-known/agent.json` → card JSON; POST `/tasks` with
  `{id?, message}` → 201 task (Submitted); GET `/tasks/{id}` → task or 404. Wire into
  `pico-wire::webhook::WebhookHandler` later (lead).
- `pico-ext/src/cdp.rs`: evaluate WebSocket feasibility without new deps:
  `parse_version(body) -> Result<CdpVersion{webSocketDebuggerUrl,...}>`,
  `parse_targets(body) -> Vec<CdpTarget{id,title,url,webSocketDebuggerUrl}>` (pure),
  plus a minimal RFC 6455 client handshake + text frame encode/decode (masking,
  payload len 126/127 handling, server frame parse, close/ping) as pure functions, with
  `CdpClient` over std TcpStream for ws:// loopback only (TLS ws wss:// out of scope,
  documented) implementing `send(method, params) -> Result<Value>` JSON-RPC 2.0
  (`Page.navigate`, `Runtime.evaluate` tested against an in-process loopback mock WS
  server thread). Bounds: frame <= 16 MiB, timeout 15s. If the WS client proves too big,
  deliver the pure parsers + frame codec with tests and document the gap explicitly.
- Tests for all pure parts + loopback mock.

## Distribution (owner: distro)

Files only (no code changes): `Dockerfile` (multi-stage: `rust:1.85-slim` builder →
`debian:bookworm-slim` runtime, non-root user `picochili` uid 1000, copy release binary
+ config example, `ENTRYPOINT ["picochili"]`, no secret baked, HEALTHCHECK none or
`picochili --version`), `.dockerignore`, `.github/workflows/ci.yml` (jobs: fmt+clippy+
test on ubuntu-latest with `--locked`; release build matrix: linux x86_64 native;
aarch64/armv7/riscv64 via `cross` action or `cargo build --target` with documented
limitation; upload artifacts), `docs/SDK.md` (how to depend on crates as a library, e.g.
`picochili` library API, `pico-agent`, `pico-wire`, example snippet), README install
section (`cargo install --git https://github.com/hermespromox/picochili --locked`,
Docker, binaries). Do not invent CI secrets. Keep docs truthful about what is tested.

---

# Addendum v12 — wire P2 crates into the binary + optional web UI (2026-12-22)

## `pico-wire::webhook` + `pico-ext::webui` (owner: webui)

- `pico-wire/src/webhook.rs` (additive, keep existing `WebhookHandler::handle` working):
  add `pub struct WebhookResponse { pub status: u16, pub content_type: String, pub body: Vec<u8> }`
  (constructors `WebhookResponse::json(status)` = `{"ok":true}`/error JSON, `html(status, body)`,
  `json_body(status, &Value)`, `text(status, body)`) and a trait method with a default:
  `fn respond(&self, req: &WebhookRequest) -> WebhookResponse { ..default from handle().. }`;
  `serve` uses `respond`. Cap response body at 1 MiB (truncate/replace 500). Keep all
  existing webhook tests green.
- `pico-ext/src/webui.rs` (new, exported): `WebChatBackend: Send + Sync { fn reply(&self, prompt: &str) -> Result<String, String>; }`;
  `WebUiConfig { enabled: bool /*false*/, bind: String /*"127.0.0.1:8790"*/, path: String /*"/"*/,
  secret: String, title: String /*"PicoChili"*/, max_prompt_bytes: usize /*4096*/,
  max_reply_bytes: usize /*32768*/ }`; `WebUi { pub fn new(config: WebUiConfig, backend: Arc<dyn WebChatBackend>) -> Self }`
  implementing `pico_wire::webhook::WebhookHandler::respond` (pico-ext would need pico-wire dep —
  allowed path dep, no new external crates):
  - GET `{path}` → 200 text/html single-page chat UI (inline CSS/JS, no CDN, no external
    fetch; JS reads `?secret=` from location.search, keeps it in a variable, POSTs
    `{prompt}` to `{path}api/chat` with header `x-pico-secret`; renders streaming=false
    messages, escapes text, bounded history 50; page < 24 KiB);
  - POST `{path}api/chat` with JSON `{prompt}` → 200 `{"reply":"..."}` (backend error → 502 JSON
    `{"error":"..."}`, prompt too large → 413, bad JSON → 400, empty prompt → 400);
    reply truncated to max_reply_bytes with marker;
  - other methods/paths → 404/405. Auth is enforced by the webhook server (x-pico-secret
    header or ?secret= query); document that plain HTTP on loopback is for local use and
    must sit behind a TLS reverse proxy if exposed.
  Tests: HTML contains title + no external URLs + escaping helper; respond() GET/POST/400/404/405/413/502
  with fake backend; body caps.

## `picochili` — integration v12 (owner: integration-v12)

Wire remaining P2 pieces into `crates/picochili/**` (existing tests stay green):
1. **Semantic memory** — config `[memory.semantic]` {enabled=false, base_url,
   model="text-embedding-3-small", key_file, ca_file?, top_k=5}; `picochili memory index`
   (embed markdown memories + session summaries into `SemanticIndex` under data_dir/semantic/)
   and `picochili memory search "query"` (human output id/score/snippet); optional tool
   `memory_search` (args {query}, enabled only when semantic enabled) added to AgentTools.
   Embedding client runs on a worker thread like other blocking tools.
2. **Voice CLI** — config `[voice]` {base_url, key_file, stt_model, tts_model, voice, ca_file?};
   `picochili voice transcribe FILE` (prints text), `picochili voice speak TEXT --out FILE`
   (writes audio bytes 0600; refuses existing file unless --force). Doctor: `voice: configured|disabled`.
3. **A2A** — config `[a2a]` {enabled=false, bind="127.0.0.1:8791", path="/a2a", secret_file,
   name, description, url, version, skills=[{id,name,description}], run_turn: false}; when
   enabled the daemon serves `pico_ext::a2a::handle_a2a_request` through the webhook server
   (GET `/.well-known/agent.json` equivalent: GET `{path}api/agent.json`? Keep contract's paths:
   the webhook path is {path} and requests routed via handler: GET {path} → 405? Simplest:
   route by suffix: handler maps {path} → handle_a2a_request("GET", "/.well-known/agent.json"...),
   {path}tasks → POST/GET tasks; document mapping). `run_turn=true` runs a model turn for
   incoming task messages and completes the task with the reply (bounded, approval-gated tools
   disabled for A2A turns: read-only workspace tools only).
4. **Browser/CDP tool** — config `[tools.browser]` {enabled=false, cdp_url="http://127.0.0.1:9222",
   max_text_bytes=16384}; tools `browser_navigate` {url} (page_navigate, then runtime_evaluate
   document.body.innerText, bounded) and `browser_eval` {expression} (runtime_evaluate,
   stringified result ≤ max_text_bytes). Loopback only (CdpClient enforces). Doctor line.
5. **Web UI** — config `[webui]` {enabled=false, bind="127.0.0.1:8790", path="/", secret_file,
   title="PicoChili"}; daemon serves `pico_ext::webui::WebUi` via webhook server; backend
   implements WebChatBackend by running a one-shot turn (same pipeline as `run`, approval-gated
   tools disabled: workspace READ-ONLY tools only) with bounded timeout. Doctor line.
6. Doctor/status lines for each, no secrets. Tests: config parse/defaults/validation; memory
   index/search with a fake embedding client (factor a trait so tests avoid network); voice
   CLI arg parse + file write refusal; A2A routing with fake handler; browser tool arg parse +
   disabled denial; webui config + fake WebChatBackend wiring.

---

# Addendum v13 — dependency policy change: C/asm allowed for security-critical deps; native SSH (2026-12-22)

Policy (supersedes "pure-Rust-only" constraints in earlier addenda): PicoChili code
stays 100% Rust (`#![forbid(unsafe_code)]`), lightweight, single standalone binary.
Third-party crates may use C/assembly when they are well-maintained, security-critical
and standard (rustls + ring, russh + ring). Prefer audited/maintained over language
purity; keep bounds/limits and `--locked` builds. Unaudited/exotic native deps are
still refused.

## `pico-tools` — native SSH client with russh (owner: ssh-russh)

- Add `russh = "0.66"` (features: `ring`, minimal; inspect `cargo info russh` for the
  exact feature names, avoid aws-lc-rs) and `tokio` (already a workspace dep with
  net/io-util/sync/time/rt) to `crates/pico-tools/Cargo.toml`; add an `ssh` cargo
  feature enabled by default. Update Cargo.lock.
- Implement in `crates/pico-tools/src/ssh.rs` (existing file contains pure parsers
  `HostSpec`, `KnownHosts`, fingerprints, `SshConfig`; keep them and their tests):
  `SshTool` ToolExecutor spec `ssh_exec` args `{"host":"user@host[:port]","command":"..."}`
  (command <= 4096 B, host <= 256 B): connect with russh (TCP + SSH handshake, timeout
  15s), **strict host-key verification** against `known_hosts_file` using the existing
  parser (unknown host or mismatch → refusal, never accept-on-first-use; @revoked
  rejected), auth by key_file (0600 required; passphrase unsupported and reported
  clearly), open one exec channel with the command, capture stdout+stderr bounded to
  max_output_bytes (drain excess, do not buffer), close channel, exit_code from
  `exit_status`, global timeout kill/disconnect → `timed_out: true`. Output JSON
  `{"exit_code":Option<u32>,"stdout":"...","stderr":"...","timed_out":bool,"truncated":bool}`.
  The sync ToolExecutor may run inside a Tokio runtime: run the async russh session on
  a dedicated worker thread with its own current-thread runtime and a bounded channel
  (like pico-tools::web does for HTTPS).
- Tests (no external network): existing parser tests stay green; add tests for
  disabled/unknown-host/mismatch refusal paths and bad key-file permissions that fail
  before any network connect; a loopback SSH server test is optional (russh server
  feature) — only if straightforward with an ephemeral key and in-process config.
- Verify: export PATH="$HOME/.cargo/bin:$PATH" CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$REPO/target";
  cargo test -p pico-tools --locked; cargo fmt --all; cargo clippy --workspace --all-targets --locked -- -D warnings;
  cargo test --workspace --locked; cargo build --release --locked --bin picochili and report
  binary size delta. Push feat/ssh-russh.

## TLS policy + docs (owner: tls-ring)

- `pico-wire/Cargo.toml`: make `ring` the default feature (`default = ["ring"]`),
  `rustcrypto` optional kept for size/portability experiments (documented), never both.
  Update compile_error texts/comments. Verify full workspace + TLS tests on ring.
- Docs: update `docs/decisions/0001-tls-provider.md` (supersede: ring default because it
  is the audited, maintained rustls provider; pure-Rust provider retained as opt-in),
  README (drop "entirely pure Rust TLS" claims; say PicoChili is Rust code, standalone
  binary, crypto via rustls/ring), ROADMAP (policy note; TLS item done with ring; SSH
  no longer blocked), STATUS/SDK/compatibility-matrix/any report claiming "100% pure
  Rust / no C", docs/reports/test-report etc. — keep historical measurement sections
  but mark the policy change with a short note. Also drop "strict pure Rust" phrasing.
  No infra/private names (keep the public scrub intact).
- Verify grep no "100% Rust TLS"/"pure-Rust default"/"no C" claims remain misleading;
  cargo test --workspace --locked; clippy; fmt. Push feat/tls-ring.

---

# Addendum v14 — close logged gaps: SSH in the binary, voice custom CA, loopback SSH test (2026-12-22)

## `pico-wire::voice` — custom CA (owner: voice-ca)

- Add `ca_file: Option<String>` (default `None`) to `VoiceConfig` + builder/with_ca
  as fits existing style. When set, the HTTPS client (stt + tts) must use that PEM CA
  file (reuse the same rustls root-store path other pico-wire clients use for
  `ca_file`; reject missing/unreadable file with a clear error BEFORE any network I/O,
  never disable verification). Secret-redacting Debug unchanged.
- Tests: missing file rejected pre-network; settings validation; if the crate already
  has a self-signed TLS test harness, add a loopback HTTPS test that succeeds with the
  CA and fails without it; otherwise pure config/validation tests + note.

## `pico-tools::ssh` — loopback russh server test (owner: ssh-test)

- Add a test-only in-process russh SSH server (enable russh `server` feature as a
  dev-dependency only if that keeps default builds unchanged; if `server` pulls
  aws-lc-rs, force `ring` features) on 127.0.0.1:0, ephemeral ed25519 host key and
  client key, known_hosts entry matching the host key, verification that SshTool:
  - succeeds with the right key + known_hosts, returns exit code/stdout/stderr;
  - refuses when host key in known_hosts differs;
  - refuses unknown host; times out (`timed_out: true`) on a sleeping remote command
    with a short timeout_secs override;
  - truncates output when > max_output_bytes with `truncated: true`.
  Keep test runtime < 10 s (short timeouts). Existing tests stay green.

## `picochili` — wire SSH tool (owner: integration-v14)

- Config `[tools.ssh]` {enabled=false, known_hosts_file, key_file, max_output_bytes=16384,
  timeout_secs=15} with validation (paths set when enabled; key_file 0600 enforced at
  runtime). When enabled, expose `ssh_exec` {host, command} in AgentTools using
  `pico_tools::ssh::SshTool` (worker-thread executor as in unchanged sync traits),
  and **require owner approval** exactly like `terminal` (request approval with the
  full command + host before executing; `/deny` refuses with no connection). Update
  `picochili/src/approvals.rs`, `agent_tools.rs`, doctor line (`tools.ssh:
  enabled hosts=<known_hosts count or path>` no secrets). Also wire voice `ca_file`
  now that `pico_wire::voice::VoiceConfig` has it (pass through from `[voice]`).
- Tests: config parse/defaults/validation; disabled → tool not exposed; enabled →
  ssh_exec tool spec present and goes through approval gate (fake approver denies →
  no spawn); doctor line; voice config with ca_file passes it to VoiceClient config.

---

# Addendum v15 — user experience wave: full web UI + approvals, TUI completion, OpenAI Codex auth, auto semantic memory, setup wizard (2026-12-22)

All existing tests stay green. No new external crates unless strictly necessary
(see codex-auth note); bounds/limits on every input/output; no secrets logged.

## `pico-ext::webui` — tools panel + approval management (owner: webui-v15)

- Extend `WebChatBackend` with **defaulted** methods (existing impls keep compiling):
  `fn tools(&self) -> Vec<WebToolInfo> { Vec::new() }`,
  `fn pending_approvals(&self) -> Vec<WebApproval> { Vec::new() }`,
  `fn decide_approval(&self, id: &str, approve: bool) -> Result<String, String> { Err("approvals not supported by this backend".into()) }`;
  new `pub struct WebToolInfo { pub name: String, pub description: String }`,
  `pub struct WebApproval { pub id: String, pub summary: String }` (summary is the
  human-readable tool+args notice; never secrets; bounded lengths).
- Endpoints (same auth as existing):
  - `GET {path}api/tools` → 200 `{"tools":[{"name":"..","description":".."}]}` (max 64),
  - `GET {path}api/approvals` → 200 `{"approvals":[{"id":"..","summary":".."}]}` (max 32),
  - `POST {path}api/approvals/{id}` body `{"approve":true|false}` → 200 `{"result":".."}`,
    400 bad JSON, 404 unknown/decide error → 404? (use 502 for backend error except
    unknown id: `decide_approval` returning Err → 502 JSON `{"error":".."}`; id not in
    pending list → 404; body > 4 KiB → 413).
- HTML page: add Tools panel (list) and Approvals panel (poll `api/approvals` every
  2 s, Approve/Deny buttons POST `api/approvals/{id}`), keep inline-only assets, no
  external URLs, page < 32 KiB, escape everything.
- Tests: new endpoints status/JSON shapes/caps, 404/413/502, HTML contains panels.

## `pico-tui` — approvals + commands (owner: tui-v15)

- `ChatBackend` gains defaulted `fn submit_command(&mut self, command: &str) -> Result<String, String> { Err("command not supported by this backend".into()) }`.
- `TuiApp`: input lines starting with `/approve` or `/deny` (exactly `/approve <id>`
  or `/deny <id>`, trimmed) are sent to `submit_command` and the result/error is shown
  in the transcript instead of being sent as a prompt/model call; all other input keeps
  existing behavior. Add a help line mentioning them. Handle/display existing
  backend events for tool calls and approval requests sensibly (at minimum they render
  in scrollback with a distinguishing prefix, bounded).
- Tests: `/approve abc` routes to submit_command and no submit event; `/deny` same;
  unsupported backend shows error line; normal prompt unchanged; other `/x` remains a
  prompt (existing behavior).

## `pico-wire::oauth` — OpenAI Codex auth (owner: codex-auth)

- Add OAuth 2.0 **authorization-code + PKCE (S256)** support alongside the existing
  device-code flow: `pub struct AuthCodeFlow { pub name: String, pub client_id: String,
  pub authorization_url: String, pub token_url: String, pub scopes: Vec<String>,
  pub redirect_uri: String (default "http://localhost:1455/auth/callback") }`;
  pure helpers `pkce_pair(verifier_len 43..=128) -> (verifier, challenge, state)`
  (S256 = BASE64URL(SHA-256(verifier)) no padding), `build_authorize_url(&flow, state, challenge)`,
  `parse_callback_query(query) -> Result<AuthCode{code,state}, String>` (reject error=,
  missing code/state), `exchange_code(&flow, code, verifier) -> Result<OAuthTokens, HttpError>`
  (form POST grant_type=authorization_code + code_verifier + redirect_uri; reuse existing
  token response parser), `refresh_with(&flow, refresh_token)`.
- Preset `openai-codex`: research the public Codex CLI OAuth endpoints/client id with
  web search and cite the source in a comment; if the client id cannot be verified,
  leave it empty and require config instead of guessing. Mark `openai-codex` in the
  provider presets as native-auth supported by this flow (update `preset_requires_native_auth`
  caller expectations/tests in pico-wire only if it lives there; otherwise report).
- Loopback callback listener helper `wait_for_callback(bind_addr, timeout_secs) -> Result<AuthCode, String>`
  using std TcpListener (single GET request, 400 on bad, 200 "you can close this window",
  bounded request line 4 KiB). Tests: PKCE S256 against a known test vector (RFC 7636
  Appendix B), URL building, callback parse, loopback listener with a threaded client,
  exchange/refresh against pico-wire's existing mock HTTPS test server.

## `picochili` — integration v15 (owner: integration-v15)

Code against the contract APIs above even if those branches are not merged yet
(the lead merges them; if a symbol is missing at compile time, keep code contract-exact
and say so). Own ONLY crates/picochili/**.
1. **`picochili setup`**: interactive wizard (stdin/stdout injectable for tests) that
   asks provider preset (from pico-wire presets), base_url/model, API key (never echoed;
   stored in a 0600 secret file referenced via key_file, or env var name option),
   optional Telegram, optional tools (web/terminal/ssh), optional webui, then writes
   config.toml 0600 atomically and runs doctor. Flags: `--output PATH` (default
   config path), `--non-interactive` (accept defaults + env vars `PICOCHILI_*`),
   `--force` to overwrite. Validate everything before writing; abort leaves no file.
2. **Semantic memory auto-refresh**: `[memory.semantic]` gains `auto_refresh: bool`
   (default true; only active when semantic enabled). After a completed turn (run and
   daemon), schedule a debounced background re-index of memories + that session
   summary through the existing embedder abstraction (single worker, coalesce bursts
   within 60 s, bounded queue 1, failures logged at debug without secrets, never blocks
   the reply path). Tests with fake embedder: turn → refresh scheduled once; burst
   coalesced; disabled → no call.
3. **Web UI backend**: implement `tools()` (tool registry names/descriptions),
   `pending_approvals()` (live ApprovalBroker pending items, summary with host+command
   or path, bounded), `decide_approval()` (routes to the broker's approve/deny for that
   id; unknown id error) for the daemon `[webui]` backend.
4. **TUI backend**: implement `submit_command` for `/approve <id>` / `/deny <id>`
   against the daemon's approval broker (same store as Telegram).
5. **Codex auth**: `picochili auth login openai-codex` → PKCE flow: print URL,
   `wait_for_callback` on the redirect port (or `--manual` paste code), `exchange_code`,
   store in `TokenStore` (0600), print expiry without tokens; `auth status` lists it.
   `[provider]` preset `openai-codex` uses the stored token: base_url/model defaults
   suitable for the Codex responses API, request path/bearer from token store, refresh
   on expiry (reuse existing OAuth wiring for xai-oauth). Doctor shows `oauth:
   openai-codex stored=yes|no`.
6. Doctor lines for setup/webui tools/approvals/auto-refresh unchanged otherwise.
Tests: wizard scripted input → valid config (and abort), auto-refresh timing/coalesce,
webui tools/approvals/decide against fake broker, tui submit_command, codex auth login
with a local mock HTTPS token server + loopback callback (or --manual path).

---

# Addendum v16 — advanced features wave (2026-12-22)

## `pico-ext::automation` — full browser automation (owner: browser-auto)

- New module `crates/pico-ext/src/automation.rs` (exported), built on `cdp::CdpClient`
  (loopback ws only, unchanged). Script model:
  `Step` enum (serde snake_case): `Navigate{url}`, `Click{selector}`, `Type{selector,
  text}`, `WaitFor{selector: Option<String>, text: Option<String>, ms: Option<u64>}`
  (exactly one of the three), `Eval{expression}`, `ExtractText`.
  `Limits{max_steps=16, step_timeout_ms=10_000, total_timeout_ms=60_000, max_text_bytes=16_384}`.
  `StepResult{index, ok, value: Option<String>, error: Option<String>}`.
  `run_steps(client: &mut CdpClient, steps: &[Step], limits: &Limits) -> Vec<StepResult>`
  executing sequentially, stopping at the first failed step, enforcing step/total
  timeouts and text caps; JS helpers must use `Runtime.evaluate` with
  `awaitPromise`+`returnByValue` (poll loop for WaitFor selector/text, bounded 50 ms
  interval), inputs are JSON-escaped in expressions, selectors/text <= 1024 B.
  `parse_script(json: &str) -> Result<Vec<Step>, String>` (reject > max_steps, unknown
  fields, empty selector/expression, non-http(s) Navigate urls).
- Tests against an in-process loopback mock WS/CDP server (reuse the existing mock
  from cdp.rs tests): navigate+extract, click, type, waitFor timeout, eval error,
  step failure stops the run, caps, parse rejections.

## `pico-store::tasks` — persistent tasks with resume (owner: tasks-store)

- New `crates/pico-store/src/tasks.rs`: `TaskStatus::{Pending, Running, Paused, Done,
  Failed, Interrupted}` (kebab-case serde), `TaskStep{label, done: bool}`,
  `Task{id, title, status, steps: Vec<TaskStep>, checkpoint: Option<String>,
  attempts: u32, created_at: u64, updated_at: u64}`.
  `TaskStore::new(dir)` (creates dir 0700): `put(&Task)`/`get(id)`/`list()` (sorted by
  updated_at desc, max 500 stored, refuse beyond)/`update(id, |t| ..)`/`remove(id)`/
  `recover_interrupted()` (any `running` task becomes `interrupted`, attempts += 1 on
  resume)/`next_step(&Task) -> Option<usize>`/`complete_step(&mut Task, idx)`.
  Validation: id `[A-Za-z0-9._-]{1,64}`, title <= 256 B, steps <= 64 labels <= 256 B,
  checkpoint <= 64 KiB, timestamps non-decreasing. Atomic temp+rename 0600 files
  `<id>.json`, bounded file 128 KiB on load, corrupt files skipped and reported.
- Tests: round-trip, list order, caps, invalid ids/timestamps, recover_interrupted,
  step progression, corrupt/oversized files.

## `pico-agent::orchestrator` — multi-agent orchestration (owner: orchestrator)

- New `crates/pico-agent/src/orchestrator.rs`: `OrchestratorMode::{Sequential, Parallel}`,
  `FailurePolicy::{ContinueOnError, FailFast}`, `OrchestratedAgent{name, prompt,
  spec: SubAgentSpec}`, `OrchestrationPlan{agents: Vec<OrchestratedAgent> (<= 8),
  mode, failure_policy, budget: DelegationBudget}`,
  `trait AgentRunner: Send + Sync { fn run(&self, agent: &OrchestratedAgent) -> Result<String, String>; }`,
  `AgentOutcome{name, ok, summary, error}`, `OrchestrationResult{outcomes}`,
  `Orchestrator::run(plan, runner: &dyn AgentRunner) -> OrchestrationResult`:
  Sequential runs in order; Parallel uses scoped threads capped at 4 concurrent, each
  with the per-agent turn limit from its spec (spec defaults 4 turns / 8192 B), shared
  budget enforced (agents beyond budget → outcome ok=false "delegation budget exhausted"),
  FailFast stops scheduling after first failure; results returned in plan order.
- Tests with fake runners (threads safe): sequential order, parallel capped, budget
  exhaustion, fail-fast vs continue, result ordering, empty plan, > 8 agents refused.

## `pico-tools::documents` — document handling (owner: documents)

- New `crates/pico-tools/src/documents.rs`: `DocFormat::{Text, Markdown, Json, Csv,
  Html, Log}`, `ExtractedDoc{format, text, truncated, bytes_read}`,
  `extract_bytes(data: &[u8], hint: Option<&str>, max_bytes) -> Result<ExtractedDoc,
  String>`: binary sniff (NUL byte or >30% non-printable → "binary document
  unsupported"), UTF-8 lossy decode, HTML → text (strip script/style, tags → spaces;
  no new deps), JSON compact check + pretty pass-through, CSV/TSV pass-through,
  caps to max_bytes (default 64 KiB) with `truncated`. `DocumentTool` ToolExecutor:
  spec `document_read` args `{"path":"relative"}` confined to workspace (reuse the
  workspace path policy used by read_file; refuse secret/device names), output JSON
  `{format,text,truncated}`; disabled when not configured (ExecutionPolicy style as in
  existing tools). Tests: each format, binary refusal, truncation, workspace escape
  refusal, secret name refusal, bad args.

---

# Addendum v16b — wire v16 crates into the binary (2026-12-22)

Owner: integration-v16, scope `crates/picochili/**` only.
Crates already on main: `pico_ext::automation` (`Step`, `Limits`, `parse_script`,
`run_steps`, `StepResult`), `pico_store::tasks` (`TaskStore`, `Task`, `TaskStatus`,
`recover_interrupted`), `pico_agent::orchestrator` (`OrchestrationPlan`,
`OrchestratedAgent`, `AgentRunner`, `Orchestrator::run`, `OrchestratorMode`,
`FailurePolicy`), `pico_tools::documents` (`DocumentTool`, `DocumentConfig`,
`extract_bytes`).

1. **`browser_run` tool** under existing `[tools.browser]`: when enabled, expose
   `browser_run` args `{"steps":"<JSON array or {\"steps\":[...]}>"}` (string or
   inline JSON value accepted; <= 8 KiB) → `parse_script` → connect CdpClient
   (loopback, same discovery as browser_navigate) → `run_steps` → JSON
   `{"ok":bool,"results":[{index,ok,value,error}]}` (values already capped). Blocking
   tool: run on the same worker-thread pattern as browser_navigate. Disabled → tool
   absent. Tests: disabled absence, script parse error → Denied/Err without network,
   mock-CDP end-to-end only if cheap (otherwise parse/arg tests).
2. **Tasks CLI + daemon recovery**: `picochili tasks list | show <id> | add <title> |
   resume <id> | abandon <id>` using `TaskStore` at `<data_dir>/tasks`. `list` prints
   id/status/attempts/updated_at/title (bounded), `add` writes Pending task, `resume`
   sets status Running when Pending/Paused/Interrupted (refuse otherwise, attempts
   handled by store), `abandon` sets Failed with note in checkpoint. Daemon startup
   calls `recover_interrupted()` before serving and logs `tasks: recovered=N` (no
   secrets). Tests: CLI commands on temp data_dir, recovery on daemon start helper.
3. **`delegate_agents` tool** under new `[tools.orchestra]` {enabled=false,
   max_agents=4 (<=8), mode="parallel"|"sequential", failure_policy="continue"|"fail_fast"}
   using `pico_agent::orchestrator` with an `AgentRunner` backed by the existing
   SubAgentRunner/turn pipeline (read-only tools, bounded turns per spec). Args
   `{"agents":[{"name":"..","prompt":".."}]}` (1..max_agents, names `[a-z0-9_-]{1,32}`,
   prompts <= 2048 B) → JSON `{"outcomes":[{name,ok,summary,error}]}`. Approval: none
   (read-only tools) but owner-only tool gating as other tools. Tests: config
   validation, disabled absence, args validation, fake runner outcomes mapping.
4. **`document_read` tool** under `[tools.documents]` {enabled=false, max_bytes=65536}:
   expose `pico_tools::documents::DocumentTool` built on the configured workspace.
   Doctor lines: `tools.documents: enabled|disabled`,
   `tools.orchestra: enabled agents=N mode=..`,
   `tasks: dir=<data_dir>/tasks` (no secrets).
5. Unknown-field rejection (`deny_unknown_fields`) respected for the new configs.
Tests for all config parse/defaults/validation cases and doctor lines.

---

# Addendum v17 — launch readiness (2026-12-22)

## 1. Release pipeline & publication (owner: release-ci)

Paths: `.github/workflows/release.yml`, `docs/RELEASE.md`, `scripts/*` (release only).
- Asset naming (fixed, used by the installer): `picochili-x86_64-unknown-linux-musl`,
  `picochili-aarch64-unknown-linux-musl`, `picochili-armv7-unknown-linux-musleabihf`,
  `picochili-riscv64gc-unknown-linux-gnu`, plus `SHA256SUMS` (sha256sum format, one line
  per asset) and `LICENSE`/`README.md` copied into the release notes.
- Workflow `release.yml`: triggers on `push: tags: ['v*']` and `workflow_dispatch`;
  job 1 fmt/clippy/tests on ubuntu-latest; job 2 matrix with `cross` for the four
  targets above (`--locked --release --bin picochili`), uploads artifacts; job 3
  downloads artifacts, writes `SHA256SUMS`, creates a GitHub Release for the tag with
  `softprops/action-gh-release` or `gh release create --generate-notes`, assets attached.
  Build `x86_64-unknown-linux-musl` via cross too (static binary, avoids GLIBC issues).
- Publish the first release now: build `x86_64-unknown-linux-musl` locally with cross,
  copy/collect the four binaries (riscv64gnu/armv7 musl/aarch64 musl already exist in
  `crates`-independent build dirs — rebuild as needed), tag `v0.1.0` on current main,
  push tag + release with `gh release create v0.1.0 --title ... --notes ... <assets>`
  (assets must end up downloadable at
  `https://github.com/hermespromox/picochili/releases/download/v0.1.0/<name>` and
  `/releases/latest/download/<name>`).
- `docs/RELEASE.md`: how a release is cut, asset list, checksum verification command.

## 2. One-command installer (owner: installer)

Paths: `install.sh`, `scripts/test-installer.sh`, `docs/INSTALL.md`.
- POSIX `sh` (`set -eu`), curl or wget+sha256sum, no sudo guessing: install dir
  `--dir DIR` else `${XDG_BIN_HOME:-$HOME/.local/bin}`; `--version TAG` (default
  `latest`), `--dry-run`, `--base-url URL` (default
  `https://github.com/hermespromox/picochili/releases`), `--uninstall`.
- Detect OS (Linux only; clear error otherwise) and arch: `x86_64`→x86_64-unknown-linux-musl,
  `aarch64|arm64`→aarch64-unknown-linux-musl, `armv7l|armv7*|armhf`→armv7-unknown-linux-musleabihf,
  `riscv64`→riscv64gc-unknown-linux-gnu; unknown → exit 1 with message.
- Download `SHA256SUMS` then the asset to a `mktemp -d`, verify sha256 (mismatch →
  remove temp, exit 1, no install), `install -m 755` into dir, print PATH hint when the
  dir is not on PATH.
- `scripts/test-installer.sh`: starts a local `python3 -m http.server` serving fixture
  assets (copy of a small test binary or `/bin/true` renamed) with a matching and a
  mismatching `SHA256SUMS`; runs `install.sh --base-url http://127.0.0.1:PORT --dir
  "$tmp"` for every arch via env override `PICOCHILI_TEST_ARCH` (test hook read by
  install.sh, documented) and asserts success, mismatch refusal, unknown-arch refusal.
- `docs/INSTALL.md`: one-liner `curl -fsSL https://raw.githubusercontent.com/hermespromox/picochili/main/install.sh | sh`, flags, checksum verification, first-run (`picochili setup`).

## 3. Office documents: PDF, DOCX, XLSX (owner: office-docs)

Paths: `crates/pico-tools/src/documents.rs`, new `crates/pico-tools/src/office.rs`,
`crates/pico-tools/Cargo.toml` (+ `flate2 = { version = "1", default-features = false, features = ["rust_backend"] }` only if absent; no other new dep).
- `DocFormat` gains `Pdf`, `Docx`, `Xlsx`; `extract_bytes` sniffs `%PDF-` and zip
  (`PK\x03\x04`, using `hint` extension `.docx/.xlsx/.pdf` to pick), binary refusal
  unchanged for others. Encrypted/password PDFs or unsupported zip → clear error string.
- PDF (text layer only): scan `stream...endstream` pairs, inflate `FlateDecode` where
  present (ignore filters that are not FlateDecode; skip objects that fail to inflate),
  extract strings from `Tj`, `TJ`, `'`, `"` operators (handle `(...)` escapes and `<hex>`
  strings), join with spaces/newlines; bounds: ≤ 200 streams, ≤ 4 MiB inflated per
  stream, ≤ 16 MiB total, stop at `max_bytes` with truncated. No OCR, no images,
  no fonts/cmaps remapping (document as limitation).
- DOCX: read `word/document.xml` from the zip, strip tags keeping `w:t` text, `w:p`→newline,
  tabs; XLSX: `xl/sharedStrings.xml` + `xl/worksheets/sheet*.xml` (sorted by name) →
  rows as TSV lines, columns split by `<c>` cells, values from shared strings or raw
  `v`. Zip reader: own minimal implementation over `flate2` (local headers, central
  directory, stored + deflate methods, ≤ 500 entries, entry ≤ 4 MiB, total 16 MiB,
  refuse absolute/`..` names — never write to disk, read into memory only).
- Tests with fixtures synthesized in test code (build minimal zip via `flate2` or stored
  entries; minimal PDFs with/without FlateDecode): text extraction, truncation, image-only
  PDF → error or empty with clear message, corrupted zip, zip bomb caps, zip slip names
  refused, encrypted marker refused, format detection by magic and hint, existing
  tests still pass.

## 4. Integration v17 (owner: integration-v17)

Paths: `crates/picochili/**`, `crates/pico-gateway/**`.
- Tasks auto-resume: `picochili tasks run <id>` executes a real agent turn (own session
  `task-<id>`, prompt = title + remaining steps); marks Running with attempts++ at start,
  Done with checkpoint = last assistant summary (cap 64 KiB) or Failed with error;
  refuses terminal tasks (Done/Failed) unless `--force`. Config `[tasks]
  auto_resume=false`, `max_attempts=2`; daemon startup after `recover_interrupted()`:
  when `auto_resume`, run interrupted/paused tasks with `attempts < max_attempts`
  sequentially (bounded 2 concurrent max, errors logged, never crash daemon). Doctor
  line `tasks: dir=... auto_resume=on|off max_attempts=N`. Tests with mock provider.
- Approvals from Telegram: audit `pico-gateway` `parse_approval_command` → broker wiring
  for daemon; if unwired, wire `/approve <id>` / `/deny <id>` and reply text; tests with
  mock Telegram API; document in doctor/status if already wired.
- Telegram voice notes: inbound `voice` (and `audio` with audio/* mime) → getFile →
  download capped 10 MiB → `pico-wire::voice::transcribe` when `[voice]` configured
  (api_key/key_file + base_url + ca_file), transcript used as the user text (prefix
  `[voice]`), on failure reply short error text (no secrets); if `[channels.telegram]
  voice_replies=false` default no outbound TTS; if `true`, synthesize reply via
  `voice::speak` and send as `sendVoice` (cap 1 MiB, fallback to text on failure).
  Tests with mock Telegram API + mock STT/TTS.
- Doctor lines for the above; no secrets echoed.

## 5. Cloud auth: AWS Bedrock SigV4 (owner: cloud-auth)

Paths: `crates/pico-wire/src/sigv4.rs`, `crates/pico-wire/src/bedrock.rs`, `lib.rs`
exports (deps: `hmac` if absent; `sha2` already present).
- `sigv4`: `AwsCredentials{access_key, secret_key, session_token: Option<String>}`,
  `sign_request(creds, region, service, method, url, headers, body, now_epoch_secs)`
  returning `Authorization`, `x-amz-date`, `x-amz-content-sha256`, optional
  `x-amz-security-token` — canonical request, string-to-sign, signing key per AWS SigV4
  spec (HMAC-SHA256), exact test vector from AWS docs (GET iam ListUsers example) plus
  POST variant with payload hash; no network, no clock access inside (now passed in).
- `bedrock`: `build_converse_body(model, system: Option<&str>, messages: &[(Role, String)],
  max_tokens, temperature) -> Result<serde_json::Value, String>` producing the Converse
  API request body (OpenAI-ish role mapping user/assistant, system as `system:[{text}]`),
  `parse_converse_response(&Value) -> Result<BedrockReply{text, stop_reason, input_tokens,
  output_tokens}, String>`, `converse_endpoint(region, model_id) -> String`
  (`https://bedrock-runtime.{region}.amazonaws.com/model/{url-encoded model}/converse`),
  `credentials_from_env()` reading AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY/AWS_SESSION_TOKEN
  (never logging values). Unit tests for body, response, endpoint encoding, missing creds.

---

# Addendum v17b — finish launch blockers (2026-12-22)

## 1. Bedrock provider wired end-to-end (owner: cloud-bedrock)

Paths: `crates/pico-wire/src/{bedrock.rs,presets.rs,lib.rs}`, `crates/picochili/src/**`.
- `pico-wire::bedrock`: add `BedrockClient` (same HTTP/TLS pattern as the existing
  `EmbeddingClient`/webhook clients in pico-wire: rustls, bounded bodies, timeout,
  CA file option, no secret logging) calling `converse_endpoint(region, model)` with
  SigV4-signed POST (use `sigv4::sign_request`, `credentials_from_env`), non-streaming
  Converse; `converse(&[messages], system, max_tokens, temperature) -> Result<BedrockReply, String>`.
- `picochili`: provider name `bedrock` (not OpenAI-compatible) accepted in config:
  `[providers.bedrock] region = "us-east-1", model_id = "..."` (or default model
  `amazon.nova-micro-v1:0`), credentials from `AWS_ACCESS_KEY_ID` /
  `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN` (or `key_file` with two lines
  `access_key_id` + `secret_access_key` mode 0600), optional `ca_file`. Turns use
  `BedrockClient::converse`; the reply is delivered as one assistant message
  (document: non-streaming). Tools are not sent to Bedrock in this version (document).
  `doctor` line `provider: bedrock region=... model=... creds=env|file|missing`
  (never values); `presets.rs`: keep `bedrock` in native-auth names but accept it in
  the config path. Tests: mock HTTPS Converse server validating the SigV4 header
  presence (not exact sig), body mapping, reply parsing, error paths (400/500/missing
  creds/bad key file), config validation, doctor line.

## 2. Benchmarks + import from OpenClaw + 64 MB demo runbook (owner: launch-extras)

Paths: `crates/picochili/src/{import_openclaw.rs,import_cli.rs,cli.rs}`, `scripts/bench.sh`,
`docs/BENCHMARK.md`, `docs/IMPORT-OPENCLAW.md`, `docs/DEMO-64MB.md`. Do NOT touch
`config.rs`/`adapters.rs`/`pico-wire` (another agent owns them); add `pub mod
import_openclaw;` in lib.rs (a merge conflict on that single line is acceptable).
- `picochili import-openclaw --from DIR [--apply | --rollback] [--config PATH]`:
  dry-run by default. Tolerant importer for an exported OpenClaw/Claw-style data
  directory: walks `DIR` bounded (<= 5000 files, <= 64 MiB total, symlinks refused),
  imports JSONL conversation files (`*.jsonl` with objects carrying `role`/`content`
  or `message` ala Hermes/OpenClaw) into PicoChili sessions (session id derived from
  file stem, sanitized) and markdown/JSON memory files (`memory.md`,
  `memories/*.{md,json}`, `MEMORY.md`) into the memory store (line/entry based,
  bounded 64 KiB per file), skipping unknown shapes and reporting counts; `--apply`
  writes with an idempotent rollback manifest under `<data_dir>/import-openclaw/`
  (`--rollback` restores pre-import state); refuses to run while another rollback
  manifest is unapplied? (keep simple: apply refuses if manifest exists unless
  `--force`). Tests on temp dirs: dry-run counts, apply writes, rollback restores,
  unknown/binary/oversized files skipped, symlinks refused, path traversal names
  sanitized.
- `scripts/bench.sh` + `docs/BENCHMARK.md`: reproducible local measurements on the
  build host: binary sizes (host release, Docker release), `--version` process
  startup (median of 20 runs), `doctor --config` (mock/no-network config) startup,
  idle `daemon` RSS (VmRSS) + cgroup peak measured in a temporary cgroup if available
  else `/proc/<pid>/status`, one-shot `run` against a tiny local Python mock provider
  (wall time, peak RSS via `/usr/bin/time -v` or cgroup). Write the real measured
  table into `docs/BENCHMARK.md` with date, CPU/kernel, binary sha256; state clearly
  that Hermes/OpenClaw/PicoClaw were NOT measured (different runtimes, no common
  harness) and give the methodology for a fair comparison. No invented numbers.
- `docs/DEMO-64MB.md`: runbook for a 64 MB board ($5-class Linux SBC): pick the
  right asset (armv7/aarch64/riscv64), install via install.sh or manual sha256
  check, minimal config, `picochili setup --non-interactive` or manual 0600 config,
  cgroup measurement, expected budget from `docs/HARDWARE.md`, physical checklist
  (boot time, SSH, --version, one-shot with mock/local provider, daemon idle RSS),
  clearly marked as a procedure NOT YET executed on hardware.

---

# Addendum v18 — PicoChili rebrand follow-ups (2026-12-22)

Baseline commit `ef9caa5`: global rename done (PicoHermes→PicoChili, picohermes→picochili,
PICOHERMES→PICOCHILI, crate dir crates/picochili, binary picochili, env PICOCHILI_*,
paths /etc/picochili, /var/lib/picochili). Upstream `import-hermes` and generic
"Hermes" comparisons stay. Official tagline: "Small size. Serious heat."
Description: "PicoChili is an ultra-lightweight, open-source AI agent framework built
in Rust for resource-constrained hardware." Colours: Chili red #E63946, Charcoal
#18181B, Green #16A34A. Mascot: a small red chili pepper.

## A. Visual identity & web UI branding (owner: brand-assets)

Paths: `assets/brand/**` (new), `crates/pico-ext/src/webui.rs`, `README.md` (banner
line at very top + logo line; do not restructure other sections), `docs/BRAND.md`.
- Original SVG mascot: small red chili pepper, minimalist/technical, flat geometric
  shapes, colours #E63946 / #18181B / #16A34A only (+white/transparent); no copied
  marks. Must stay recognisable at 16×16: `assets/brand/favicon.svg` (viewBox 16 16
  optimised: bold pepper silhouette with green stem, no thin strokes < 1.5 px).
- `assets/brand/logo.svg` (light background, ~256×64 with wordmark "PicoChili" or
  emblem only variant `emblem.svg`), `logo-dark.svg` (for dark backgrounds),
  `banner.svg` (README banner ~1200×300: emblem + "PicoChili", tagline
  "Small size. Serious heat.", charcoal bg), `favicon.svg`, `favicon.ico` optional
  (generate a PNG-less ICO only if pure-python possible; otherwise skip).
  Fix the viewBox/geometry; validate each file is well-formed XML and small (< 8 KiB).
- Web UI: embed the emblem/favicon inline as an SVG data or inline `<svg>` in
  `crates/pico-ext/src/webui.rs` (self-contained, no external URLs), set page title
  "PicoChili", add `<link rel="icon" href="data:image/svg+xml,...">` (URL-encoded
  minimal), keep total HTML < 32 KiB (existing caps/tests must still pass; adjust
  size assertions documented in tests if the cap is asserted — hard cap stays 32 KiB).
- README: first line `# PicoChili` preceded by `![PicoChili](assets/brand/banner.svg)`;
  keep "PicoChili Agent" phrase naturally in intro for SEO.
- docs/BRAND.md: palette, logo usage, files, 16×16 rule, licence (same MIT).
- Tests: webui tests updated for title/favicon/inline svg presence, HTML size cap.
- Verify: cargo test -p pico-ext --locked; workspace fmt/clippy/tests (run alone, see
  shared-target rule). Commit and push feat/brand-assets.

## B. Backward compatibility & migration (owner: compat-migration)

Paths: `crates/picochili/src/**`, `crates/picochili/tests/**`, `docs/MIGRATION.md`,
`README.md` NOT touched (A owns README; report the snippet for it instead).
- Legacy env vars: every `PICOCHILI_*` env lookup must fall back to the matching
  `PICOHERMES_*` name when the new one is unset, emitting ONE deprecation warning per
  variable per process on stderr: `warning: PICOHERMES_X is deprecated; use PICOCHILI_X`.
  Centralise in a small `env_compat` helper (`crates/picochili/src/env_compat.rs`:
  `var(&str) -> Option<String>` / `var_os`) and use it everywhere env vars are read
  (grep `env::var` in the crate; keep existing PICOCHILI names).
- Legacy data migration: `picochili migrate [--dry-run] [--from DIR] [--config PATH]`
  and automatic safe check on startup (doctor/run/daemon): detect legacy locations
  (`~/.config/picohermes`, `~/.local/share/picohermes`, `/etc/picohermes/config.toml`,
  `/var/lib/picohermes`) when the new locations are missing/empty; copy (never move,
  never delete, never overwrite existing new files) config (rewrite legacy
  PICOHERMES_* env references in keys? no — just copy files), sessions, memories,
  credentials (0600 preserved), tasks, semantic index; write a manifest
  `<data_dir>/migration/legacy-picohermes.json` (timestamp, source, files, status) and
  a summary line. If both old and new exist: skip with explicit message listing what
  was skipped; `--dry-run` prints the plan only. Refuse symlinks, bound 5000 files /
  256 MiB, path checks. Tests: dry-run, copy manifest, conflict skip (no overwrite),
  perms preserved, env fallback + warning, no legacy dirs → no-op silent.
- docs/MIGRATION.md: breaking changes list (env names, default paths, binary name,
  release asset names, repo URL), upgrade steps from PicoHermes, what is copied,
  what is never touched, rollback (old dirs remain intact), timeline for legacy env
  support (kept "for the 0.2.x line").
- Verify: cargo test -p picochili --locked; fmt; clippy workspace -D warnings;
  workspace tests. Commit and push feat/compat-migration.
