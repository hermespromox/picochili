# PicoHermes

**A full-featured, ultra-lightweight AI agent framework written in Rust,
designed to run on devices with as little as 100 MB of RAM.**

PicoHermes is a standalone binary built from 100% Rust code (`#![forbid(unsafe_code)]`
in its crates). Third-party crates may use C/assembly when they are well-maintained,
security-critical and standard: TLS uses `rustls` + `ring` (the default), and SSH uses
`russh` + `ring`. Audited, maintained dependencies are preferred over language purity.
The pure-Rust `rustcrypto` TLS provider is kept as an opt-in experimental feature.

General-purpose agent (CLI, TUI, channels, tools, MCP, providers) — not tied to one
use case. The core stays within 100 MB of physical RAM (reference guest 95 MiB,
agent cgroup `memory.max = 32 MiB`, swap disabled); heavier capabilities are opt-in
Cargo features and may run remotely. Host monitoring is one optional extension.

- Roadmap & architecture: [`docs/ROADMAP.md`](docs/ROADMAP.md)
- Specification: [`docs/spec/PicoHermes-Spec.md`](docs/spec/PicoHermes-Spec.md) (rev 0.1)
- Wiring contracts: [`docs/integration-contracts.md`](docs/integration-contracts.md)
- Upstream pins / compat matrix: [`docs/pinned-references.md`](docs/pinned-references.md),
  [`docs/compatibility-matrix.md`](docs/compatibility-matrix.md)
- Status & measured numbers: [`docs/STATUS.md`](docs/STATUS.md),
  [`docs/reports/memory-baseline.md`](docs/reports/memory-baseline.md),
  [`docs/reports/low-memory-vm-live.md`](docs/reports/low-memory-vm-live.md) (reference test VM, 95 MiB RAM)

## What works

| Area | Behavior |
|---|---|
| One-shot | `picohermes run --prompt "..."` → streaming chat (OpenAI-compatible, Anthropic, Gemini), tool loop, persisted session, bounded exit codes |
| Daemon | `picohermes daemon --config ...` → Telegram long poll (owner + chat filter), per-host optional host monitoring extension (HTTP API probe, disabled by default) + incidents + alerts, UTC/interval scheduler, durable outbox, `status.json`, graceful SIGTERM |
| Sessions | segmented versioned JSONL store, checksums, chunking, recovery/quarantine, offset index rebuild, reverse recent turns, paged keyword search, summaries |
| Context | stable identity, tool schemas, MEMORY.md/USER.md (8 KiB), skill catalog (8 KiB paged), active skill body (32 KiB), summary, recent complete turns, reserved output tokens; visible truncation notices |
| Memory | Hermes-compatible `MEMORY.md` / `USER.md`, add/replace/remove with revision checks, atomic writes |
| Skills | `SKILL.md` discovery, catalog paging, pending diffs, versioned approve, rollback, imported skills inactive until reviewed |
| Tools | `read_file`, `list_dir`, `session_search`, `status`, `write_file`, `patch_file` (workspace-confined, symlink-safe, secret/device denial, approval binding) |
| Telegram | `/status`, `/cancel`, `/new`, `/resume`, `/help`, `/approve <nonce>`, `/deny <nonce>`; edited/group/unauthorized ignored; dedupe before offset advance |
| Other channels (v4) | Discord, Slack, Mattermost, Matrix polling clients (`[channels.*]` in config): same commands, owner+chat filter, durable per-channel dedupe/cursor, UTF-8 safe chunking (3900 B) |
| Channels (v5) | Webhook-driven: WhatsApp Cloud, Twilio SMS, Google Chat, LINE, Teams (Bot Framework) — bounded loopback HTTP webhook server with shared secret; polling/TCP: ntfy, IRC, Email (IMAP 993 + SMTP 465/587) |
| Providers (v5) | 34 OpenAI-compatible presets (openrouter, deepseek, xai, groq, mistral, together, ollama, lmstudio, alibaba, fireworks, huggingface, minimax, nvidia, nous, novita, upstage, xiaomi, zai, …) + `anthropic` + `gemini`; native-auth names detected (bedrock, vertex, azure-foundry, openai-codex) |
| Host monitoring (optional) | read-only API token + verified TLS (private CA), DNS/TCP/TLS/auth/API/workload classification; open on 3 failures, resolve on 2 successes; alerts never need a model |
| Migration | `import-hermes --from DIR` dry-run by default, `--apply`, `--rollback`; Markdown only, never writes to a live Hermes home |
| Resilience | Model down → probes and alerts continue; WAN down → incidents persist on disk; storage faults → degraded mode |

## CLI

```sh
picohermes doctor [--config PATH]
picohermes run --prompt "Summarize the last incident" [--session ID] [--config PATH]
picohermes daemon --config /etc/picohermes/config.toml
picohermes status --json
picohermes sessions list | sessions show <id>
picohermes skills list | skills propose <name> <file> | skills diff <id> | skills approve <id> | skills rollback <name>
picohermes memory show | memory add|replace|remove <text>
picohermes import-hermes --from DIR [--apply | --rollback]
picohermes probe --host ALIAS --once [--json]
```

Exit codes: 0 success, 2 usage/configuration, 3 policy denial, 4 upstream unavailable,
5 resource limit, 6 storage/recovery fault. `--json-errors` emits machine-readable
errors on stderr; secrets are redacted from errors and logs.

## Installation

### From source (Cargo)

```sh
cargo install --git https://github.com/hermespromox/picohermes --locked
```

This installs the `picohermes` binary from the workspace (requires Rust 1.100.1,
the toolchain pinned in `rust-toolchain.toml`; locked dependencies require
Rust > 1.85). Equivalent from a local checkout:
`cargo install --path crates/picohermes --locked`.

### Prebuilt binaries

Prebuilt Linux binaries (x86_64, plus cross-compiled aarch64/armv7/riscv64
smoke builds once CI artifacts are published) are attached to GitHub Releases:

<https://github.com/hermespromox/picohermes/releases>

> Placeholder: no release has been published yet. The release workflow uploads
> artifacts from CI (`picohermes-<target>`); download, verify, and `chmod +x`
> the binary manually until signed releases exist.

### Docker

```sh
docker build -t picohermes .
docker run --rm -it \
  -v "$PWD/config.toml:/etc/picohermes/config.toml:ro" \
  -v "$PWD/secrets:/etc/picohermes/secrets:ro" \
  -v picohermes-data:/var/lib/picohermes \
  picohermes daemon --config /etc/picohermes/config.toml
```

The image is a multi-stage build (`rust:1.85-slim` → `debian:bookworm-slim`)
running as non-root user `picohermes` (uid 1000). It contains the binary and
`/etc/picohermes/config.example.toml`; no secrets are baked in. Mount your
config at `/etc/picohermes/config.toml`, secret files (provider key, Telegram
token, etc.) at the paths referenced by `key_file`/`token_file` under
`/etc/picohermes/secrets/`, and persistent state at `/var/lib/picohermes`.
Set `ENTRYPOINT` overrides with `--entrypoint` for a shell. `PICOHERMES_CONFIG`
may be set via `-e` instead of passing `--config`.

## Where it runs

PicoHermes targets cheap Linux single-board computers as well as x86_64 hosts.
Reference tests show an idle peak of ~4.7 MB (cgroup), so it runs on 64 MB-class
boards (cross-compile targets provided, hardware validation pending). Board
notes, measured memory budget, cross-compile instructions, and minimal-rootfs
recipes: [`docs/HARDWARE.md`](docs/HARDWARE.md).

## Build and test

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --bin picohermes
```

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
| `picohermes` | CLI, config, run pipeline, daemon, diagnostics |
| `xtask` | host-only harness: cgroup measurement, negative control, fixture replay, memory report |

## Hard limits (defaults)

active turns 1, queue 16, tool rounds 8 / calls 16, input 16 KiB, tool args 16 KiB,
tool output exposed 16 KiB, request 256 KiB, response 512 KiB, stream line 32 KiB,
event 64 KiB, turn timeout 180 s (5 s connect, 30 s stream idle), storage 64 MiB.

## Dependency policy

PicoHermes code is 100% Rust (`#![forbid(unsafe_code)]`) and ships as a single
standalone binary. Third-party crates may use C/assembly when they are
well-maintained, security-critical and standard: TLS uses `rustls` + `ring`
(the default) and SSH uses `russh` + `ring`. Audited/maintained dependencies are
preferred over language purity; unaudited or exotic native dependencies are
refused. The pure-Rust `rustcrypto` TLS provider remains opt-in experimental.
See [`docs/decisions/0001-tls-provider.md`](docs/decisions/0001-tls-provider.md).

## Known gaps (honest list)

- No 95 MiB VM / physical-board qualification, no 7-day soak; memory numbers in
  `docs/reports/memory-baseline.md` were measured on the x86_64 build host container only.
- TLS uses `rustls` with the audited, maintained `ring` provider by default (native
  C/assembly); opt-in pure-Rust `rustls-rustcrypto` remains experimental (pre-release,
  unaudited). See the dependency-policy note below.
- Context replay sends user/assistant text (tool results are persisted but not replayed).
- Second provider endpoint not yet validated.
- Controlled SSH actions, remote MCP and delegated agents are out of v1 (spec §8).