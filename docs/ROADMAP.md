# PicoChili — roadmap and architecture (repositioned)

> A full-featured, ultra-lightweight AI agent framework written entirely in Rust,
> designed to run on devices with as little as 64 MB of RAM.

PicoChili is no longer positioned as a Telegram + host monitoring companion. It is a
general-purpose open-source AI agent framework: the **minimal profile runs in
64 MiB RAM with no swap** (non-negotiable), everything heavy is optional and may
run remotely. Documented profiles: `minimal`, `standard`, `workstation`
([`DISTRIBUTION.md`](DISTRIBUTION.md)).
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
| `picochili` | Binary, CLI, config, lifecycle, doctor | default umbrella |
| `xtask` | Host-only QA, replay, memory reports, packaging | dev |

## Remaining functional roadmap

| Feature | Priority | Crate / feature flag | Notes |
|---|---|---|---|
| Terminal with sandbox + permissions | P0 | `pico-tools`, `feature = "terminal"` | off by default in strict build; cwd-confined, deny CR/LF injection, allowlist/approval, timeout, output cap |
| MCP client + server | P0 | `pico-mcp`, `features = ["mcp-client","mcp-server"]` | stdio (child process) and Streamable HTTP; tool discovery → policy intersection |
| Interactive TUI | P0 | `pico-tui`, `feature = "tui"` | pure Rust, bounded redraws, streaming text, tool timeline, `/commands` |
| Web search + HTTP navigation | P0 | `pico-tools`, `feature = "web"` | `web_fetch` (bounded, HTML→text) + `web_search` (Brave / SearXNG-compatible), SSRF guard |
| TLS (rustls + ring) | P0 | `pico-wire` default provider | `rustls` + `ring` default; pure-Rust `rustcrypto` opt-in experimental; verification never disabled |
| OAuth + LLM subscriptions | P0 | `pico-wire::oauth`, `picochili` | device-code / browser callback; token store 0600 + refresh; no secrets in logs |
| Automatic provider failover | P1 | `picochili` provider chain | ordered list, transient-only failover, bounded cooldown |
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

- `cargo install picochili` (default features = core + CLI + Telegram).
- Release binaries: Linux only (prebuilt); four published cross assets
  (`x86_64`, `aarch64`, `armv7`, `riscv64` musl/gnu) built by CI. Windows and
  macOS use an explicit unsupported-platform message in the updater; no
  prebuilt assets are provided.
- Minimal Docker image (distroless/static base).
- Hardware targets: cheap Linux SBCs down to 64 MB RAM; see
  [`HARDWARE.md`](HARDWARE.md). A 64 MiB QEMU demo is verified; physical board
  demonstration is still pending.
- Safe opt-in upgrades: `picochili update --check|--apply|--rollback` with
  checksum verification, staged atomic replace, previous-binary backup and
  rollback; no automatic privileged upgrade.
- Regression gates: `scripts/regression-gates.sh` + `.github/workflows/regression.yml`
  enforce size and QEMU idle-RSS budgets and label compiled vs emulated vs
  host/live evidence.
- Docs + Rust SDK (library crates callable directly: `picochili::run_turn`).
- Import/migration: `import-hermes` and `import-openclaw` implemented (dry-run by default, `--apply`, `--rollback`).

## Milestones

- **M1 (P0 core)** — TLS gate (rustls + ring), `web_fetch`/`web_search`, sandboxed
  terminal tool, MCP client/server, TUI, OAuth device-code.
- **M2 (P1)** — failover, sub-agents, SSH, plugins/hooks, attachments, context engine.
- **M3 (P2)** — semantic memory, CDP, A2A, voice, web UI.
- Packaging (M4): cargo install, CI cross-builds, Docker, SDK docs.

## Current state (2026-12-23, v0.2.2 tree)

Done and pushed on `main` (Rust code, standalone binary, TLS via `rustls` + `ring`
default; v0.2.2 baseline `879d3e2`; see `docs/STATUS.md` for current test counts
and measurements):
- P0: `rustls` + `ring` TLS default (`rustcrypto` opt-in experimental), web tools
  (`web_fetch`/`web_search`), sandboxed terminal with owner approval, MCP
  client/server (`pico-mcp`), TUI (`pico-tui`), OAuth device-code + token store.
- P1: provider failover (transient-only), sub-agent delegation, hooks/plugins
  (`pico-ext`), multimodal attachments, channels v4/v5, 34 provider presets +
  Anthropic + Gemini.
- P2: embeddings + semantic index (`memory index` / `memory search`), voice STT/TTS
  CLI, A2A protocol endpoints, CDP browser tools (`browser_navigate`/`browser_eval`),
  inline web UI (`[webui]`) — wired into the binary (v12).
- Dependencies (v13): C/assembly allowed for well-maintained security-critical
  crates; native SSH via `russh` + `ring` in `pico-tools`.
- Packaging: Dockerfile (verified build), GitHub Actions (fmt/clippy/test, release
  cross-build matrix, regression gates), `docs/SDK.md`, `docs/HARDWARE.md`,
  `docs/DISTRIBUTION.md` (profiles, upgrade lifecycle, budgets). v0.1.0/v0.2.0/
  v0.2.1 release assets were built and published by the tag workflow.
- v14–v18 delivered: `[tools.ssh]` approval wiring, custom voice CA, Codex PKCE
  auth, setup wizard, persistent tasks, orchestration, browser automation,
  documents, Bedrock provider, installer, rebrand to PicoChili.
- PC-27/PC-28: TUI/Web UI dashboard views and `/debug local`; capability
  profiles, `picochili update`, doctor capability report, regression gates.
- Explicitly out of scope (external bridges/runtimes): WhatsApp bridge, Signal,
  Simplex, BlueBubbles, Buzz, Photon, Raft.
- Not done: physical-board validation; live tests against real Telegram/MCP;
  splitting MCP/extensions/channels/browser/voice/A2A out of the umbrella crate.

## Proposed roadmap v15–v17 (historical plan — all items below shipped in v0.2.x)

### v15 — User experience
- Web interface with all tools and approval management.
- TUI completion (approval prompts `/approve` / `/deny`, tool events).
- OpenAI Codex native authentication.
- Semantic memory refreshed automatically (index updated after turns/sessions).
- `picochili setup` configuration wizard.

### v16 — Advanced features
- Full browser automation (multi-step, not just navigate/eval).
- Persistent tasks and resume after interruption.
- Multi-agent orchestration.
- Document handling and voice messages.

### v17 — Open-source launch
- Prebuilt multi-platform binaries.
- One-command installation.
- Comparative benchmark: Hermes, OpenClaw, PicoClaw.
- Demonstration on a physical 64 MB board.

See `docs/STATUS.md` and `docs/reports/` for measurements.
