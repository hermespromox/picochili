# PicoHermes — roadmap and architecture (repositioned)

> A full-featured, ultra-lightweight AI agent framework written entirely in Rust,
> designed to run on devices with as little as 100 MB of RAM.

PicoHermes is no longer positioned as a Telegram + host monitoring companion. It is a
general-purpose open-source AI agent framework: the **core stays ≤ 100 MB RAM**
(non-negotiable), everything heavy is an opt-in Cargo feature and may run remotely.
Hermes Agent is the behavioural reference; Host monitoring is one optional extension.

## Crate map

| Crate | Role | Notes |
|---|---|---|
| `pico-core` | Core: typed events, state machine, budgets, cancellation, clock | always on |
| `pico-store` | Durable sessions, memory, skills, index, quotas | always on |
| `pico-wire` | TLS, bounded HTTP, SSE, provider + channel clients | TLS via `rustls` + `ring` (P0) |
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
| TLS (rustls + ring) | P0 | `pico-wire` default provider | `rustls` + `ring` default; pure-Rust `rustcrypto` opt-in experimental; verification never disabled |
| OAuth + LLM subscriptions | P0 | `pico-wire::oauth`, `picohermes` | device-code / browser callback; token store 0600 + refresh; no secrets in logs |
| Automatic provider failover | P1 | `picohermes` provider chain | ordered list, transient-only failover, bounded cooldown |
| Sub-agents / delegation | P1 | `pico-agent` | separate contexts, shared parent budget, recursion denied by default |
| Native SSH client | P1 | `pico-tools`, `feature = "ssh"` | `russh` + `ring` (no longer blocked under the v13 policy); pinned host keys |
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
- Hardware targets: cheap Linux SBCs down to 64 MB RAM; see
  [`HARDWARE.md`](HARDWARE.md). Demonstration on a 64 MB RISC-V board is
  unscheduled.
- Docs + Rust SDK (library crates callable directly: `picohermes::run_turn`).
- Import/migration: `import-hermes` (done) and OpenClaw importer (planned).

## Milestones

- **M1 (P0 core)** — TLS gate (rustls + ring), `web_fetch`/`web_search`, sandboxed
  terminal tool, MCP client/server, TUI, OAuth device-code.
- **M2 (P1)** — failover, sub-agents, SSH, plugins/hooks, attachments, context engine.
- **M3 (P2)** — semantic memory, CDP, A2A, voice, web UI.
- Packaging (M4): cargo install, CI cross-builds, Docker, SDK docs.

## Current state (2026-12-22)

Done and pushed on `main` (all Rust code, TLS via `rustls` + `ring` default, 733 tests green):
- P0: TLS via `rustls` + `ring` default (pure-Rust `rustcrypto` opt-in experimental), web tools (`web_fetch`/`web_search`), sandboxed
  terminal with owner approval, MCP client/server (`pico-mcp`), TUI (`pico-tui`),
  OAuth device-code + token store (`xai-oauth` preset, 0600 store).
- P1: provider failover (transient-only), sub-agent delegation, hooks/plugins
  (`pico-ext`), multimodal attachments (`UserContent` + `AttachmentStore`),
  channels v4/v5, 34 provider presets + Anthropic + Gemini.
- SSH: no longer blocked under the v13 dependency policy (C/asm allowed for
  security-critical deps; `russh` + `ring`), native `ssh_exec` tracked separately;
  parsers for `known_hosts`/`user@host` exist.
- Explicitly out of scope (external bridges/runtimes): WhatsApp bridge, Signal, Simplex,
  BlueBubbles, Buzz, Photon, Raft.
- In progress (v11 wave): embeddings + semantic index, voice STT/TTS client,
  A2A protocol + CDP codec/client, distribution files (Dockerfile, CI, SDK docs).
- Not started: live end-to-end runs for MCP/TUI/voice/v4/v5 channels; web UI;
  cross-arch CI actually executed.
- See `docs/STATUS.md` and `docs/reports/test-report-2026-12-22.md`.