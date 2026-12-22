# PicoHermes Rust SDK

PicoHermes is a Cargo workspace of library crates plus the `picohermes` binary.
You can depend on the workspace directly from Git and use the crates as a
library. The crates are `#![forbid(unsafe_code)]`, use bounded I/O and budgets,
and expose no global state. TLS uses `rustls` with the audited, maintained `ring`
provider by default (third-party C/assembly allowed for security-critical
dependencies); the pure-Rust `rustcrypto` provider is an opt-in experiment.

> Status: the workspace has not been published to crates.io. `picohermes`,
> `pico-agent` and `pico-wire` are available via Git dependency as shown below.
> The snippets in this document match the public APIs in `crates/`; they were
> compiled with `cargo check` in a scratch crate against this workspace on
> x86_64 (see "What is verified" at the end). They are not covered by CI yet.

## Adding the dependency

Cargo does not have a per-crate package selector for Git workspaces, so a
Git dependency names the workspace repository and the crate you want:

```toml
[package]
name = "my-agent-app"
version = "0.1.0"
edition = "2021"

[dependencies]
picohermes = { git = "https://github.com/hermespromox/picohermes" }
pico-agent = { git = "https://github.com/hermespromox/picohermes" }
pico-wire = { git = "https://github.com/hermespromox/picohermes" }
serde_json = "1"
tokio = { version = "1", features = ["rt", "rt-multi-thread", "macros"] }
```

For a local checkout, replace the URLs with `path = "../picohermes/crates/<crate>"`.
When depending on a Git branch, pin it with `branch = "..."` or `rev = "..."`.

Crate roles:

| Crate | Use it for |
|---|---|
| `picohermes` | Full CLI/config/run pipeline as a library: load config, execute a persisted turn (`config`, `paths`, `run` modules). |
| `pico-agent` | Provider-neutral turn loop, context planning, tool-call assembly, retries/cancellation/repeat limits. |
| `pico-wire` | Bounded TLS/HTTP/1.1 client, SSE codec, OpenAI-compatible/Anthropic/Gemini/Telegram clients and optional host-monitoring API client. |

## `picohermes`: persisted turn with a config file

`picohermes::config::Config` parses a `config.toml` (see
`config.example.toml` in the container image and
`docs/spec/PicoHermes-Spec.md`). `picohermes::run::execute_turn` runs one turn
using the same pipeline as `picohermes run` and persists it in `data_dir`.
`RunError` does not implement `std::error::Error`; inspect its fields `kind`,
`message`, and `exit`.

```rust
use picohermes::config::Config;
use picohermes::paths::RuntimePaths;
use picohermes::run::execute_turn;

#[tokio::main]
async fn main() {
    let config = match Config::load(std::path::Path::new("/etc/picohermes/config.toml")) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("config error: {error}");
            return;
        }
    };
    let paths = RuntimePaths::from_config(&config);
    match execute_turn(&config, &paths, None, "Summarize the last incident", None).await {
        Ok(report) => println!("{} [{}]", report.final_text, report.terminal),
        Err(error) => eprintln!("turn failed: {} ({})", error.message, error.kind),
    }
}
```

`session` is `Option<&str>`; `None` creates a new session id. The last
argument is `Option<pico_agent::CancelToken>`.

## `pico-agent`: provider-neutral turn runner

`run_turn` takes an injected `ModelClient`, a mutable `ToolExecutor`, a
`TurnInput`, and an event callback. It returns `TurnOutcome` with `terminal`
(`completed`, `cancelled`, `failed`, `budget_exhausted`, `interrupted`),
`final_text`, the full `messages` history, and the executed `tool_calls`.
No network is involved in this crate.

```rust
use pico_agent::{
    run_turn, Completion, ModelClient, ModelFuture, StreamEvent, ToolExecutor, ToolOutcome,
    ToolSpec, TurnInput,
};
use serde_json::Value;

struct EchoModel;

impl ModelClient for EchoModel {
    fn stream_chat<'a>(
        &'a self,
        _messages: &'a [Value],
        _tools: &'a [Value],
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            on_event(StreamEvent::TextDelta("hello".to_string()));
            on_event(StreamEvent::Completion(Completion {
                finish_reason: Some("stop".to_string()),
            }));
            Ok(())
        })
    }
}

struct NoTools;

impl ToolExecutor for NoTools {
    fn specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn execute(&mut self, _name: &str, _arguments_json: &str) -> ToolOutcome {
        ToolOutcome::Denied("no tools registered".to_string())
    }
}

#[tokio::main]
async fn main() {
    let client = EchoModel;
    let mut tools = NoTools;
    let input = TurnInput::new("hi");
    let mut events = Vec::new();
    let outcome = run_turn(&client, &mut tools, input, &mut |event| events.push(event)).await;
    println!(
        "{} {} ({})",
        outcome.terminal,
        outcome.final_text,
        events.len()
    );
}
```

To call a real model, implement `ModelClient` by adapting
`pico_wire::openai::OpenAiClient::stream_chat` (or the Anthropic/Gemini
clients) to `StreamEvent`.

## `pico-wire`: bounded HTTPS client

`HttpClient::new(limits, extra_roots_pem)` builds a bounded client with TLS
verification always enabled (`webpki-roots` plus optional extra PEM roots).
Requests are HTTPS-only, have no redirects and cap request/response sizes.

```rust
use pico_wire::{HttpClient, HttpLimits};

#[tokio::main]
async fn main() -> Result<(), pico_wire::HttpError> {
    let http = HttpClient::new(HttpLimits::default(), None)?;
    let response = http.send("GET", "https://example.com/", &[], None).await?;
    println!("status={} bytes={}", response.status, response.body.len());
    Ok(())
}
```

For a streaming OpenAI-compatible request, construct
`pico_wire::openai::OpenAiClient::new(http, base_url, api_key)` and pass a
`pico_wire::openai::ChatRequest { model, messages, tools, max_tokens, user_content }`
to `stream_chat`. Read API keys from files or the environment; never embed
them in source or logs.

## What is verified

- `cargo check` of the three snippets above against this workspace on
  x86_64 Linux (Rust 1.100.1), using a scratch crate with Git-style path
  dependencies. This verifies they compile and link against the current public
  APIs; it does not cover their runtime behavior beyond what the workspace unit
  tests cover.
- The workspace's own fmt/clippy/test checks run on x86_64 in CI.
- Not verified: published crates.io packages (not published), cross-target
  execution of the SDK, docs.rs builds, and API stability guarantees for a
  0.1.0 workspace.