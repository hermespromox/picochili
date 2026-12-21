# PicoHermes — roadmap and architecture (repositioned)

> A full-featured, ultra-lightweight AI agent framework written entirely in Rust,
> designed to run on devices with as little as 100 MB of RAM.

PicoHermes is no longer positioned as a Telegram + Proxmox companion. It is a
general-purpose open-source AI agent framework: the **core stays ≤ 100 MB RAM**
(non-negotiable), everything heavy is an opt-in Cargo feature and may run remotely.
Hermes Agent is the behavioural reference; Proxmox is one optional extension.

## Crate map

| Crate | Role | Notes |
|---|---|---|
| `pico-core` | Core: typed events, state machine, budgets, cancellation, clock | always on |
| `pico-store` | Durable sessions, memory, skills, index, quotas | always on |
| `pico-wire` | TLS, bounded HTTP, SSE, provider + channel clients | TLS 100 % Rust (P0) |
| `pico-agent` | Context planning, model loop, tool/result pairing, sub-agents | always on |
| `pico-tools` | Tools: files, terminal (sandboxed), web, SSH, MCP | feature-gated |
| `pico-gateway` | Telegram/Discord/Slack/…, scheduler, incidents, webhook server | feature-gated |
| `pico-mcp` | MCP client + server (JSON-RPC 2.0, stdio + Streamable HTTP) | P0, new |
| `pico-tui` | Interactive terminal UI | P0, new |
| `pico-ext` | Extensions: plugins/hooks, browser (CDP), A2A, STT/TTS, web UI | P2 |
| `picohermes` | Binary, CLI, config, lifecycle, doctor | default umbrella |
| `xtask` | Host-only QA, replay, memory reports, packaging | dev |

## Remaining functional roadmap

| Feature | Priority | Crate / feature flag | Notes |
|---|---|---|---|
| Terminal with sandbox + permissions | P0 | `pico-tools`, `feature = "terminal"` | off by default in strict build; cwd-confined, deny CR/LF injection, allowlist/approval, timeout, output cap |
| MCP client + server | P0 | `pico-mcp`, `features = ["mcp-client","mcp-server"]` | stdio (child process) and Streamable HTTP; tool discovery → policy intersection |
| Interactive TUI | P0 | `pico-tui`, `feature = "tui"` | pure Rust, bounded redraws, streaming text, tool timeline, `/commands` |
| Web search + HTTP navigation | P0 | `pico-tools`, `feature = "web"` | `web_fetch` (bounded, HTML→text) + `web_search` (Brave / SearXNG-compatible), SSRF guard |
| TLS 100 % Rust | P0 | `pico-wire` default provider | `rustls` + pure-Rust provider; ring optional/legacy; verification never disabled |
| OAuth + LLM subscriptions | P0 | `pico-wire::oauth`, `picohermes` | device-code / browser callback; token store 0600 + refresh; no secrets in logs |
| Automatic provider failover | P1 | `picohermes` provider chain | ordered list, transient-only failover, bounded cooldown |
| Sub-agents / delegation | P1 | `pico-agent` | separate contexts, shared parent budget, recursion denied by default |
| Native SSH client | P1 | `pico-tools`, `feature = "ssh"` | pure-Rust SSH (`russh`) or bounded exec; pinned host keys |
| Plugin + hook system | P1 | `pico-ext`, `feature = "plugins"` | manifest, isolated hooks (before/after turn/tool), no dynamic native loading |
| Attachments / multimodality | P1 | `pico-wire`, `pico-store` | image/audio parts, size caps, spool to disk |
| Advanced context management | P1 | `pico-agent` | auto-compaction, retrieval, structured summaries, pinned facts |
| Semantic memory + embeddings | P2 | `pico-store`, `feature = "embeddings"` | local or remote embedding provider; on-disk index |
| Browser automation (CDP) | P2 | `pico-ext`, `feature = "cdp"` | remote/optional; never in core budget |
| A2A protocol | P2 | `pico-ext`, `feature = "a2a"` | agent card + task endpoint |
| STT / TTS | P2 | `pico-ext`, `feature = "voice"` | remote providers; optional local whisper.cpp binding behind feature |
| Optional web UI | P2 | `pico-ext`, `feature = "webui"` | static UI served by daemon, auth token |

## Distribution

- `cargo install picohermes` (default features = core + CLI + Telegram).
- Release binaries: Linux, Windows, macOS; x86-64, ARM64, ARMv7, RISC-V — full
  matrix requires CI cross-builds (not yet available here).
- Minimal Docker image (distroless/static base).
- Docs + Rust SDK (library crates callable directly: `picohermes::run_turn`).
- Import/migration: `import-hermes` (done) and OpenClaw importer (planned).

## Milestones

- **M1 (P0 core)** — pure-Rust TLS gate, `web_fetch`/`web_search`, sandboxed
  terminal tool, MCP client/server, TUI, OAuth device-code.
- **M2 (P1)** — failover, sub-agents, SSH, plugins/hooks, attachments, context engine.
- **M3 (P2)** — semantic memory, CDP, A2A, voice, web UI.
- Packaging (M4): cargo install, CI cross-builds, Docker, SDK docs.

## Current state (before M1)

Validated on reference-host + reference VM (95 MiB guest, MemTotal 59.6 MiB): core agent,
Telegram live, Proxmox supervision, 13 channels, 34 provider presets + Anthropic
+ Gemini, 573+ tests. See `docs/STATUS.md`.
