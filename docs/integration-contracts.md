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

pub mod proxmox {
    pub struct Client; // new(http: HttpClient, base_url: String, token_id: String, token_secret: String)
    // Auth header: `Authorization: PVEAPIToken=<token_id>=<token_secret>`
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

- `xtask mem [--json]`: runs the release `picohermes` binary inside a fresh cgroup
  (memory.max = 32 MiB, swap 0) against in-process mock OpenAI-compatible TLS and mock
  Telegram servers; reports idle RSS after start, peak cgroup memory, run --prompt peak
  and whether any OOM occurred. Writes `docs/reports/memory-ct124.md` with real numbers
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

## `picohermes` (owner: tools2)

Implement `MemoryBackend` / `SkillBackend` over `pico_store::MemoryFile`,
`pico_store::SkillStore` and pending-proposal files under data_dir; expose both tools
to the model in `run` and `daemon`; on proposal, notify the owner (Telegram alert text
via outbox in daemon, stderr notice in one-shot) with the pending id, never auto-apply.
