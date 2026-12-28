![PicoChili](assets/brand/banner.svg)

# PicoChili

**Small size. Serious heat.** — a full-featured, ultra-lightweight AI agent framework written in Rust, designed to run on devices with as little as 64 MB of RAM.

[**Website**](https://hermespromox.github.io/picochili/) · [Documentation](docs/) · [Benchmarks](docs/BENCHMARK-COMPARATORS.md) · [Releases](https://github.com/hermespromox/picochili/releases) · MIT · Rust

[![CI](https://github.com/hermespromox/picochili/actions/workflows/ci.yml/badge.svg)](https://github.com/hermespromox/picochili/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/hermespromox/picochili)](https://github.com/hermespromox/picochili/releases)

One standalone Rust binary (`#![forbid(unsafe_code)]` in project crates; third-party
crates may use C/assembly when well-maintained and security-critical — TLS uses
`rustls` + `ring`, SSH uses `russh` + `ring`) with the agent loop, persistent memory,
skills, tools, MCP, scheduler, approvals, multi-agent delegation and 12+ chat
channels. Heavier capabilities are opt-in Cargo features or remote services.

## 64 MB. Boots. Thinks. Shuts down clean.

A real **64 MiB RAM** Linux VM (QEMU `-m 64`, custom 2 MB kernel, BusyBox initramfs)
boots the static binary, runs `doctor`, completes a full agent turn over TLS to a
remote LLM endpoint and idles at **4.5 MiB RSS** with a clean SIGTERM — 38 MB still
free. Raw console output: [`docs/reports/vm-64mb-demo.md`](docs/reports/vm-64mb-demo.md);
reproduce with [`scripts/vm-64mb-demo.sh`](scripts/vm-64mb-demo.sh). Physical board
validation (Milk-V Duo, Luckfox Pico) is still pending.

## Install

### One-command install (Linux)

```sh
curl -fsSL https://raw.githubusercontent.com/hermespromox/picochili/main/install.sh | sh
```

Detects the architecture (x86_64, aarch64, armv7, riscv64), downloads the matching
prebuilt binary from the latest GitHub release, verifies SHA-256 against
`SHA256SUMS`, and installs to `${XDG_BIN_HOME:-$HOME/.local/bin}`. Flags, manual
checksum verification and `--uninstall`: [`docs/INSTALL.md`](docs/INSTALL.md).

### Prebuilt binaries (sizes verified on `v0.2.1`; current tree is `v0.2.2`)

| Asset | Size |
|---|---|
| `picochili-x86_64-unknown-linux-musl` | 6,015,296 B |
| `picochili-aarch64-unknown-linux-musl` | 4,798,184 B |
| `picochili-armv7-unknown-linux-musleabihf` | 4,770,132 B |
| `picochili-riscv64gc-unknown-linux-gnu` | 4,567,592 B |

Plus `SHA256SUMS` on the
[latest release](https://github.com/hermespromox/picochili/releases/latest) (how
releases are cut: [`docs/RELEASE.md`](docs/RELEASE.md)). Binaries are not
code-signed; verify the checksum before running. Windows and macOS builds are not
provided yet. The `v0.1.0` release keeps the historical `picohermes-*` names.

### From source (Cargo)

```sh
cargo install --git https://github.com/hermespromox/picochili --locked
```

Installs `picochili` from the workspace (Rust 1.100.1, pinned in
`rust-toolchain.toml`). Equivalent from a checkout:
`cargo install --path crates/picochili --locked`.

### Docker

```sh
docker build -t picochili .
docker run --rm -it \
  -v "$PWD/config.toml:/etc/picochili/config.toml:ro" \
  -v "$PWD/secrets:/etc/picochili/secrets:ro" \
  -v picochili-data:/var/lib/picochili \
  picochili daemon --config /etc/picochili/config.toml
```

The image is a multi-stage build (`rust:1.85-slim` → `debian:bookworm-slim`)
running as non-root user `picochili` (uid 1000). It contains the binary and
`/etc/picochili/config.example.toml`; no secrets are baked in. Mount your
config at `/etc/picochili/config.toml`, secret files (provider key, Telegram
token, etc.) at the paths referenced by `key_file`/`token_file` under
`/etc/picochili/secrets/`, and persistent state at `/var/lib/picochili`.
Set `ENTRYPOINT` overrides with `--entrypoint` for a shell. `PICOCHILI_CONFIG`
may be set via `-e` instead of passing `--config`.

## Quick start

```sh
picochili setup --non-interactive --output ~/.config/picochili/config.toml   # or omit --non-interactive for the wizard
picochili doctor --config ~/.config/picochili/config.toml
picochili tui --config ~/.config/picochili/config.toml        # interactive
picochili run --prompt "Hello" --config ~/.config/picochili/config.toml   # one-shot
picochili daemon --config ~/.config/picochili/config.toml     # Telegram + web UI + scheduler
```

Seed `PICOCHILI_API_KEY`, `PICOCHILI_MODEL` (and optionally `PICOCHILI_BASE_URL`,
`PICOCHILI_TELEGRAM_BOT_TOKEN`, `PICOCHILI_TELEGRAM_OWNER_ID`) before
`setup --non-interactive`. Full walkthrough (Telegram setup, systemd unit, channels):
[`docs/INSTALL.md`](docs/INSTALL.md).

## Performance, measured head-to-head

Same host, same harness (`scripts/compare-bench.sh`), pinned release artifacts,
2026-12-22. Raw output and caveats: [`docs/BENCHMARK-COMPARATORS.md`](docs/BENCHMARK-COMPARATORS.md).

| Project | Footprint | Runtime required | CLI start (median) | Idle RSS |
|---|---|---|---|---|
| **PicoChili v0.2.0** | **6.0 MB** | none | **1.95 ms** | **4.4 MB** |
| PicoClaw v0.3.1 | 36.8 MB | none | 20.3 ms | 29.0 MB |
| ZeroClaw v0.9.1 | 82.4 MB | none | 28.9 ms | 38.7 MB |
| Hermes Agent v1.0.8 | 495.9 MB | +108 MB Python | 356.4 ms | 274.5 MB |
| OpenClaw 2026.12.18 | 630.0 MB | +202 MB Node.js | 136.8 ms | 1,728.6 MB |

Method: fresh process launch, median/p95 of 20 runs; idle VmRSS 3 s after start
of each project's minimal daemon/gateway without credentials. Not a feature-parity
or active-workload comparison. PicoChili's own single-binary harness (`scripts/bench.sh`,
`docs/BENCHMARK.md`) reports 1.4 ms CLI start, 6.1 MB idle host RSS and 2.93 MiB idle
RSS in the 95 MiB reference VM.

## Documentation

- Roadmap & architecture: [`docs/ROADMAP.md`](docs/ROADMAP.md)
- Brand guide: [`docs/BRAND.md`](docs/BRAND.md)
- Migration from PicoHermes: [`docs/MIGRATION.md`](docs/MIGRATION.md)
- Benchmarks: [`docs/BENCHMARK.md`](docs/BENCHMARK.md), [`docs/BENCHMARK-COMPARATORS.md`](docs/BENCHMARK-COMPARATORS.md)
- Hardware & 64 MB runbook: [`docs/HARDWARE.md`](docs/HARDWARE.md), [`docs/DEMO-64MB.md`](docs/DEMO-64MB.md)
- Import from OpenClaw: [`docs/IMPORT-OPENCLAW.md`](docs/IMPORT-OPENCLAW.md)
- Specification: [`docs/spec/PicoChili-Spec.md`](docs/spec/PicoChili-Spec.md) (rev 0.1)
- Wiring contracts: [`docs/integration-contracts.md`](docs/integration-contracts.md)
- Upstream pins / compat: [`docs/pinned-references.md`](docs/pinned-references.md), [`docs/compatibility-matrix.md`](docs/compatibility-matrix.md)
- Status & measured numbers: [`docs/STATUS.md`](docs/STATUS.md), [`docs/reports/memory-baseline.md`](docs/reports/memory-baseline.md), [`docs/reports/low-memory-vm-live.md`](docs/reports/low-memory-vm-live.md)
- AIDV software-development pivot: [RFC](docs/picochili-aidv-v1.md), [implementation status (waves 1–3)](docs/aidv-status.md)
- Profiles, safe upgrades and regression gates: [`docs/DISTRIBUTION.md`](docs/DISTRIBUTION.md)

## What works

| Area | Behavior |
|---|---|
| One-shot | `picochili run --prompt "..."` → streaming chat (OpenAI-compatible, Anthropic, Gemini), tool loop, persisted session, bounded exit codes |
| Daemon | `picochili daemon --config ...` → Telegram long poll (owner + chat filter), per-host optional host monitoring extension (HTTP API probe, disabled by default) + incidents + alerts, UTC/interval scheduler, durable outbox, `status.json`, graceful SIGTERM |
| Sessions | segmented versioned JSONL store, checksums, chunking, recovery/quarantine, offset index rebuild, reverse recent turns, paged keyword search, summaries |
| Context | stable identity, tool schemas, MEMORY.md/USER.md (8 KiB), skill catalog (8 KiB paged), active skill body (32 KiB), summary, recent complete turns, reserved output tokens; visible truncation notices |
| Memory | Hermes-compatible `MEMORY.md` / `USER.md`, add/replace/remove with revision checks, atomic writes |
| Skills | `SKILL.md` discovery, catalog paging, pending diffs, versioned approve, rollback, imported skills inactive until reviewed; minimal versioned manifest (`index.json` local mirror, checksum, capabilities, compatibility) with `skills search\|inspect\|install\|update\|remove`, dry-run, symlink/traversal/hash/oversize rejection, offline/local behaviour and unreviewed plugin assets kept inactive |
| Tools | `read_file`, `list_dir`, `session_search`, `status`, `write_file`, `patch_file`, `content_search` (workspace-confined, symlink-safe, secret/device denial, approval binding) |
| Tools — registry & developer | typed metadata/diagnostics via `picochili tools list\|show` and Telegram `/tools [list\|show <name>]`; `[tools] disabled`; declarative bounded `[[tools.pipeline]]` (no eval); `content_search`, enabled-only read-only `git_status`/`git_diff` and owner-approved `run_preset` build/test presets (argv only, timeout, bounded output) |
| Tools — web & terminal | `web_fetch` / `web_search` (SSRF guard on literal IPs, 16 KiB cap; Searxng or Brave backend), sandboxed `terminal` (enabled by default, owner approval on every call; `shell = true` default runs `/bin/sh -c` with pipes/redirection/expansion, `shell = false` restricts to the argv allowlist; confined cwd, timeout, output cap, process-group kill) — set `[tools.terminal] enabled = false` to disable |
| Tools — SSH | `ssh_exec` via `russh` + `ring`: strict `known_hosts` (unknown / mismatch / `@revoked` refused pre-connect, never accept-on-first-use), 0600 key file, single exec channel, bounded stdout/stderr, 15 s timeout, owner approval |
| Office documents | `document_read` extracts PDF (text layer), DOCX, XLSX, plus text/markdown/JSON/CSV/HTML; in-memory zip/PDF readers with caps and zip-slip refusals |
| Tasks | `picochili tasks list|show|add|run|resume|abandon`: persistent task store, real turn per task, checkpoint, `[tasks] auto_resume` recovery at daemon start |
| Telegram voice | inbound voice notes are downloaded (<= 10 MiB), transcribed, and answered; optional spoken replies (`[channels.telegram] voice_replies`) |
| AWS Bedrock provider | `[providers.bedrock]` (`region`, `model_id`, credentials from `AWS_*` env or a 0600 `key_file`, optional `ca_file`); SigV4-signed Converse API (`pico-wire::sigv4` tested against the AWS vector) — non-streaming replies, tools not forwarded yet |
| Browser (CDP) | `browser_navigate` / `browser_eval` through a loopback-only CDP client (HTTP discovery + RFC 6455 WebSocket, 16 MiB frame cap) |
| MCP | stdio + Streamable HTTP client and server (`pico-mcp`); tools exposed as `mcp__{server}__{tool}`, JSON-RPC frames capped at 1 MiB |
| TUI | `picochili tui`: scrollback (2000 lines), streaming events, tool/approval rendering, `/approve` / `/deny`, dashboard views (`/sessions`, `/tasks`, `/agents`, `/approvals`, `/usage`, `/capabilities`, paginated; Ctrl+1..5), `/debug local` redacted diagnostics |
| Hooks & plugins | external command hooks on 5 lifecycle events (fail-open, 1-60 s timeout), plugin directory detection (`pico-ext`) |
| Sub-agents | bounded delegation (4 turns, 8 KiB results), filtered tool executor, delegation budget |
| Attachments | multimodal user content for OpenAI / Anthropic / Gemini shapes, `AttachmentStore` (5 MiB, SHA-256 ids, 0600) |
| Semantic memory | embeddings client + cosine index (`pico-store`): `memory index`, `memory search`, optional `memory_search` tool, debounced auto-refresh after turns |
| Voice | `voice transcribe FILE` (multipart STT) and `voice speak TEXT --out FILE` (TTS, 0600, no overwrite without `--force`), custom PEM CA support |
| A2A | agent card + `/tasks` endpoints served by the daemon (`[a2a]`), optional bounded read-only turn per task |
| Web UI | single-page inline chat + tools + approvals + paginated sessions/tasks + agents/usage/capabilities panels + `/debug local` diagnostics (`[webui]`), secret-protected, optional, served by the built-in loopback HTTP server; static assets only (no bundler/runtime) |
| OAuth | device-code (`xai-oauth`) and authorization-code + PKCE S256 (`openai-codex`) flows, loopback callback listener, 0600 token store, refresh |
| Setup | `picochili setup` wizard: interactive or `--non-interactive` (`PICOCHILI_*` env), validates everything, writes 0600 config + secret files atomically, then runs doctor |
| Telegram | `/status`, `/cancel`, `/new`, `/resume`, `/tools [list\|show <name>]`, `/help`, `/approve <nonce>`, `/deny <nonce>`; edited/group/unauthorized ignored; dedupe before offset advance |
| Other channels (v4) | Discord, Slack, Mattermost, Matrix polling clients (`[channels.*]` in config): same commands, owner+chat filter, durable per-channel dedupe/cursor, UTF-8 safe chunking (3900 B) |
| Channels (v5) | Webhook-driven: WhatsApp Cloud, Twilio SMS, Google Chat, LINE, Teams (Bot Framework) — bounded loopback HTTP webhook server with shared secret; polling/TCP: ntfy, IRC, Email (IMAP 993 + SMTP 465/587) |
| Providers (v5) | 34 OpenAI-compatible presets (openrouter, deepseek, xai, groq, mistral, together, ollama, lmstudio, alibaba, fireworks, huggingface, minimax, nvidia, nous, novita, upstage, xiaomi, zai, …) + `anthropic` + `gemini`; `openai-codex` uses the built-in PKCE login; `bedrock` is a first-class provider (SigV4); `vertex` and `azure-foundry` native auth are detected but not implemented |
| Host monitoring (optional) | read-only API token + verified TLS (private CA), DNS/TCP/TLS/auth/API/workload classification; open on 3 failures, resolve on 2 successes; alerts never need a model |
| Migration | `import-hermes --from DIR` (Hermes) and `import-openclaw --from DIR` (OpenClaw-style JSONL sessions + markdown/JSON memories): dry-run by default, `--apply`, `--rollback`, `--force` keeps the original backup; bounded, symlinks refused, never writes to the source |
| Resilience | Model down → probes and alerts continue; WAN down → incidents persist on disk; storage faults → degraded mode |

## CLI

```sh
picochili doctor [--config PATH]
picochili setup [--output PATH] [--non-interactive] [--force]
picochili run --prompt "Summarize the last incident" [--session ID] [--config PATH]
picochili tui [--session ID] [--config PATH]
picochili daemon --config /etc/picochili/config.toml
picochili status --json
picochili sessions list | sessions show <id>
picochili skills list | skills show <name> | skills run <name> | skills diff <id> | skills approve <id> | skills rollback <name> | skills propose <name> <file>
picochili skills search <query> [--page N] [--limit N] | inspect <name> | install|update|remove <name> [--dry-run]
picochili tools list | show <name>
picochili tasks list|show|add|run|resume|abandon
picochili memory show | add|replace|edit|forget <text> | index | search "query" | recall "query"
picochili voice transcribe FILE | voice speak "text" --out FILE [--force]
picochili auth login [PROVIDER] | auth status | auth logout [PROVIDER]
picochili import-hermes --from DIR [--apply | --rollback]
picochili import-openclaw --from DIR [--apply | --rollback] [--force]
picochili probe --host ALIAS --once [--json]
picochili update --check [--version TAG] | update --apply | update --rollback
picochili aidv list|show <id>|tickets <id>|verify <id> <sha> [--store DIR]   # read-only mission inspection
```

Exit codes: 0 success, 2 usage/configuration, 3 policy denial, 4 upstream unavailable,
5 resource limit, 6 storage/recovery fault. `--json-errors` emits machine-readable
errors on stderr; secrets are redacted from errors and logs.

## Upgrading from PicoHermes

PicoChili is the renamed continuation of PicoHermes (same architecture, same
on-disk formats, same features). Legacy `PICOHERMES_*` environment variables are
still honoured with a deprecation warning (0.2.x line), and
`picochili migrate` — also run automatically and safely by `doctor`, `run` and
`daemon` — copies existing config, sessions, memories, credentials and tasks to
the new locations without ever moving, overwriting or deleting your data. See
[`docs/MIGRATION.md`](docs/MIGRATION.md) for the full breaking-changes table and
rollback notes. Bringing data over from upstream Hermes itself still uses
`picochili import-hermes --from <hermes-home>`.

## Where it runs

PicoChili targets cheap Linux single-board computers as well as x86_64 hosts.
Reference tests show an idle peak of ~4.7 MB (cgroup), so it runs on 64 MB-class
boards (cross-compile targets provided, hardware validation pending). Board
notes, measured memory budget, cross-compile instructions, and minimal-rootfs
recipes: [`docs/HARDWARE.md`](docs/HARDWARE.md).

## Build and test

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --bin picochili                         # standard profile (default)
cargo build --release --locked --no-default-features --features minimal --bin picochili
scripts/regression-gates.sh size --binary target/release/picochili --target x86_64-unknown-linux-musl
```

Profiles (`minimal` / `standard` / `workstation`), the opt-in update lifecycle
and memory/size regression budgets are documented in
[`docs/DISTRIBUTION.md`](docs/DISTRIBUTION.md).

Host harness (`xtask`, not shipped): `xtask inventory`, `xtask cgroup`,
`xtask negative-control`, `xtask replay <fixture>`, `xtask mem`.

## Workspace layout

| Crate | Responsibility |
|---|---|
| `pico-core` | typed events, budgets, cancellation, clock, pure state transitions |
| `pico-store` | versioned segmented JSONL, indexes, recovery, quotas, memory, skills, import, summaries |
| `pico-wire` | bounded TLS/HTTP/1.1, SSE codecs, OpenAI-compatible client, Telegram Bot API, optional host-monitoring API client |
| `pico-agent` | context planning, turn runner, tool-call assembly, retry/cancel/repeat limits, memory proposals |
| `pico-tools` | tool schemas, policy intersection, approvals, workspace file access, optional host-probe classification |
| `pico-gateway` | Telegram service, durable outbox, scheduler, incident state machine, monitor service |
| `picochili` | CLI, config, run pipeline, daemon, diagnostics |
| `xtask` | host-only harness: cgroup measurement, negative control, fixture replay, memory report |

## Hard limits (defaults)

active turns 1, queue 16, tool rounds 8 / calls 16, input 16 KiB, tool args 16 KiB,
tool output exposed 16 KiB, request 256 KiB, response 512 KiB, stream line 32 KiB,
event 64 KiB, turn timeout 180 s (5 s connect, 30 s stream idle), storage 64 MiB.

## Dependency policy

PicoChili code is 100% Rust (`#![forbid(unsafe_code)]`) and ships as a single
standalone binary. Third-party crates may use C/assembly when they are
well-maintained, security-critical and standard: TLS uses `rustls` + `ring`
(the default) and SSH uses `russh` + `ring`. Audited/maintained dependencies are
preferred over language purity; unaudited or exotic native dependencies are
refused. The pure-Rust `rustcrypto` TLS provider remains opt-in experimental.
See [`docs/decisions/0001-tls-provider.md`](docs/decisions/0001-tls-provider.md).

## Known gaps (honest list)

- Live end-to-end runs exist on a 95 MiB reference test VM (mocked provider/Telegram,
  20/20 checks), in a real 64 MiB RAM QEMU VM (agent turn over TLS, 4.6 MB idle RSS)
  and on the x86_64 build host; no physical 64 MB board validation, no 7-day soak,
  no annotated release yet. Comparator numbers vs PicoClaw, ZeroClaw, Hermes and
  OpenClaw are in [docs/BENCHMARK-COMPARATORS.md](docs/BENCHMARK-COMPARATORS.md).
- TLS uses `rustls` with the audited, maintained `ring` provider by default (native
  C/assembly); opt-in pure-Rust `rustls-rustcrypto` remains experimental (pre-release,
  unaudited). See the dependency-policy note below.
- Context replay sends user/assistant text (tool results are persisted but not replayed).
- Second provider endpoint not yet validated live (failover is unit-tested).
- A2A and web UI turns run read-only workspace tools only; approval-gated tools
  (terminal, write, ssh) are not offered in those surfaces.
- `vertex` and `azure-foundry` native auth are detected but not implemented (`bedrock` is implemented via SigV4).
- Physical 64 MB board validation (Milk-V Duo, Luckfox Pico) is pending; the
  prebuilt cross binaries and the 64 MiB QEMU run are verified.
- Minimal profile removes TUI and native SSH only; MCP/extensions/channels/
  browser/voice/A2A remain compiled in the umbrella crate (reported honestly by
  `doctor`) and are config-disabled rather than feature-removed.
- Idle memory/startup comparisons do not prove functional parity; mock vs live
  provider evidence is labelled in reports and CI logs.

## License

MIT — see [`LICENSE`](LICENSE).
