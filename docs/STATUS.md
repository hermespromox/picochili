# Status

_Last update: 2026-12-21 (spec rev 0.1). x86_64 build host container + reference test VM
(95 MiB configured, MemTotal 59.6 MiB) measurements — no physical board, no 7-day soak.
Nothing below is a hardware support claim for other targets._

| Area | State |
|---|---|
| P0.1 pinned upstream refs | **DONE** — Nous `4d7a63f2cf6ccba9cb480e1274bfb8dc1fad29f8`, Lumio `9a145877cacfde43efa07115536b71c51344de75` (`docs/pinned-references.md`, `docs/compatibility-matrix.md`) |
| P0.2 golden fixtures | **DONE** — 9 sanitized fixtures (`fixtures/golden/`), replay via `xtask replay` and `scripts/q02-smoke.sh` |
| P0.3 95 MiB VM image | **partial DONE** — reference test VM (Debian 12, 1 vCPU, 95 MiB configured, serial logs, cgroup v2, persistent disk); boot × 3 clean boots and recorded image not done; host-side VM automation absent |
| P0.4 baselines + negative control | **negative control DONE** (`xtask negative-control`): cgroup v2, 32 MiB limit, child OOM-killed (signal 9, `oom_kill=1`, `memory.peak=33554432`). Empty-OS/guest baselines not run |
| P1.1 CLI + doctor + one-shot | **DONE** — `run --prompt` works end-to-end against a mock OpenAI TLS server (e2e test) |
| P1.2 bounded HTTPS + SSE | **DONE** — `pico-wire` HttpClient + SSE decoder + OpenAI adapter + Telegram + optional host-monitoring API client; rejected certs/hostname mismatch, oversized head/line/response, early EOF covered |
| P1.3 DNS/TLS/cancel loops | partial — cancel + reconnect covered in unit/integration tests; no live-endpoint smoke, no incorrect-clock/expired-roots test, no connection pool (Connection: close) |
| P1.4 size vs speed profiles | release (`opt-level=z`, LTO, panic=abort, strip) binary **2,724,040 bytes**; `release-fast` profile defined but not benchmarked |
| P2 sessions/context | **DONE (host)** — segmented JSONL store, recovery, index rebuild, search, summaries, bounded context with omission notice, MEMORY.md/USER.md, skills; 1 GiB fixture not tested |
| P3 agent loop + tools | **DONE (host)** — turn runner (retries/cancel/rounds/calls/repeat), 6 workspace tools, policy intersection, approvals; model-agnostic, one provider endpoint only |
| P4 memory/skills/migration | **DONE (host)** — revision-checked memory, SkillStore propose/approve/rollback, `import-hermes` dry-run/apply/rollback |
| P5 Telegram/scheduler/outbox | **DONE (live on reference test VM)** — long poll service with dedupe/owner filter (replayed update IDs ignored across reboot), durable outbox, interval+UTC scheduler, missed-run cap, spend cap; exercised against a scripted Telegram mock, not the real Bot API |
| P6 host monitoring (optional extension) | **DONE against a host-monitoring API mock on the reference test VM** — classification, incident engine (open 3, resolve 2), templated model-free alerts (0 model calls during outage), degraded mode; one real read-only probe against a real host is still required by the spec |
| P7 qualification | **preview only** — release binary + docs + reference test VM live run; no physical board, no 7-day soak, no signed release |

## Memory (x86_64 build host container — 4 vCPU, 32 GiB host)

Measured with `xtask mem` against local mock OpenAI + Telegram TLS servers, fresh
cgroup v2 per run (`memory.max=33554432`, `memory.swap.max=0`):

- `run --prompt "hello"` one-shot: cgroup peak **1,388,544 bytes** (~1.32 MiB), exit 0, OOM 0
- `daemon` idle (20 s): VmRSS median **4,792 KiB** (~4.7 MiB), max 4,792 KiB; cgroup peak **1,437,696 bytes** (~1.37 MiB); 0 OOM; graceful SIGTERM
- binary release size **2,724,040 bytes**

Details and raw JSON: `docs/reports/memory-baseline.md`. (RSS includes shared file-backed
pages; cgroup charge counts anon + per-cgroup cache, hence the gap.)

## Memory (reference test VM, 95 MiB configured, MemTotal 59.6 MiB, no swap)

Fresh cgroup per run (`memory.max=33554432`, `memory.swap.max=0`), same mocks over
TLS from the x86_64 build host, live 2026-12-21 (`docs/reports/low-memory-vm-live.md`):

- `run --prompt` one-shot: cgroup peak **3,887,104 bytes** (~3.71 MiB), exit 0, 0 OOM
- `daemon` idle 5 min (Telegram polling + 30 s host-monitoring API probe): VmRSS max **2,928 KiB**
  (~2.86 MiB), cgroup peak **4,022,272 bytes** (~3.84 MiB), MemAvailable min
  **12,092 kB** (~11.8 MiB), 0 OOM, SIGTERM clean in 5 s
- binary release size **2,769,480 bytes**
- full live scenario suite: 19/20 PASS (the 1 FAIL was the harness stopping the
  `runuser` wrapper; direct daemon SIGTERM verified green)

## Multi-provider / multi-channel extension (v4, beyond spec v1 boundaries)

Spec v1 required only Telegram + one OpenAI-compatible endpoint (others were
"separate follow-up"). Extension delivered and unit-tested:

- Providers: `anthropic` (Messages API streaming + tool translation), `gemini`
  (`streamGenerateContent?alt=sse` + functionCall/usage mapping), OpenAI-compatible
  `preset` table (openrouter, deepseek, xai, groq, mistral, together, ollama, lmstudio).
  `doctor` shows kind/preset/effective base_url (never keys).
- Channels: Discord, Slack, Mattermost, Matrix clients in `pico-wire` + generic
  `ChatService` in `pico-gateway` (owner+chat filter, durable per-channel dedupe and
  cursor, edited ignored, commands `/status /help /new /resume /cancel`, approvals,
  3900-byte UTF-8 chunks). `[channels.*]` config; daemon runs each alongside Telegram.
- Tests: workspace **505 passed / 0 failed / 1 ignored**; fmt + clippy `-D warnings`
  clean; release binary **2,903,928 bytes**. Verified live only through `doctor`
  against a preset config; the new providers/channels have no live endpoint or real
  bot test yet (unit tests + contract only). Slack/Discord/Mattermost polling needs
  the bot to be a member of the configured chat; attachments/threads are ignored.
- Not implemented from Hermes' 21 platforms: email, whatsapp (bridge/Cloud webhook),
  signal (external bridge), sms, teams, google_chat, line, irc, ntfy, a2a, bluebubbles,
  simplex, buzz, photon, raft, whatsapp_cloud — most need an inbound HTTP webhook
  server or an external bridge, which is the next wave.

## P0/P1 feature wave wired in the binary (v10)

- `picochili tui` (ratatui/crossterm), `[mcp]` stdio/HTTP servers (specs `mcp__server__tool`),
  hooks (`[hooks] hooks=[...]`, block/modify on `tool_before`), `picochili auth login|status|logout`
  (OAuth device code, `xai-oauth` preset), provider failover (transient-only, `[[provider.fallback]]`),
  `[tools.subagent]` `delegate` tool (read-only default, 8 KiB cap), `run --attach` images
  (AttachmentStore, OpenAI/Anthropic/Gemini parts), doctor/status lines.
- Workspace: **733 passed / 0 failed / 1 ignored**; fmt + clippy `-D warnings` clean;
  release binary **3,946,128 bytes** (~3.8 MiB). Doctor verified live with deepseek preset,
  fallback, web tools, searxng, subagent, hook, telegram.
- Known gaps: TUI does not route `/approve`/`/deny` commands to the backend (uses WriteGate::Denied);
  MCP/subagent run on worker threads; no live MCP server e2e; hooks inline list only (no dir);
  SSH was blocked under the earlier pure-Rust policy (russh needs C crypto) — no longer
  blocked under the v13 dependency policy; P2 items not started.

## Full integration wave (v5)

- Providers: 34 OpenAI-compatible presets (all Hermes OpenAI-compatible plugins),
  `preset_requires_native_auth` flags anthropic/azure-foundry/bedrock/vertex/openai-codex
  (non-Bearer auth not implemented yet).
- Channels added: WhatsApp Cloud, Twilio SMS, Google Chat, LINE, Teams (Bot Framework
  token), ntfy, IRC, Email (IMAP/SMTP) — new bounded webhook HTTP server in `pico-wire`
  (shared-secret auth, 413/400/405/503, timeouts, concurrency cap) + generic
  `WebhookChannel` in `pico-gateway`; wired in daemon config `[channels.*]`.
- Tests: workspace **573 passed / 0 failed / 1 ignored**; fmt + clippy `-D warnings`
  clean; release binary **3,230,776 bytes**. `doctor` verified on a config with
  `preset=openrouter`, whatsapp_cloud, ntfy and irc (`channels: telegram, whatsapp_cloud,
  ntfy, irc`). All v5 channels are unit/config tested only — no live endpoint run.
- Not integrable without external bridge/runtime: WhatsApp (whatsapp
  bridge), Signal (signal-cli), Simplex, BlueBubbles (macOS), Buzz, Photon, Raft.
  LINE HMAC signature verification, Teams JWT validation and attachment/thread handling
  are not implemented (shared-secret path auth only, behind a TLS reverse proxy).

## TLS provider and dependency policy

**Policy change (2026-12-22, Addendum v13): `ring` is the default TLS provider;
the pure-Rust `rustcrypto` provider is an opt-in experiment.** PicoChili code stays
100% Rust and ships as a single standalone binary, but third-party crates may use
C/assembly when they are well-maintained, security-critical and standard (rustls +
ring, russh + ring). The default `pico-wire` build uses the audited, maintained
`ring` provider via `rustls`; the experimental `rustcrypto` provider
(`rustls-rustcrypto 0.1.0-pre.0`, pre-release, unaudited) is selectable with
`--no-default-features --features rustcrypto`. Verification is never disabled.
Historical measurements made with the `rustcrypto` default remain below and in
`docs/reports/` as the **rustcrypto opt-in experiment**; the workspace test count
below (573 passed), `tests/e2e.rs` (11 passed) and `tls` tests (142 passed) were
recorded on that experiment. See `docs/decisions/0001-tls-provider.md` and
`docs/reports/p1-tls.md`.

## Not done / known gaps

- Physical board, 7-day soak (Q07), 64 MiB repeat (Q08), three clean boots from a recorded image, 1 GiB history on a separate disk, empty-OS baseline
- Real Telegram Bot API test, real OpenAI-compatible endpoint smoke, second provider endpoint, incorrect-clock/expired-roots tests, connection pool
- One real read-only host-monitoring API probe (P6 exit) against an actual host; incident story so far proven against a host-monitoring API mock on the reference test VM
- `release-fast` profile benchmark; summaries wired in `run`; outbox timeline coalescing (summary/provider/policy gates otherwise done in preview)
- No vector search; no SSH actions/MCP (out of v1)

## Live reference test VM run (2026-12-21)

See `docs/reports/low-memory-vm-live.md` and `docs/reports/low-memory-vm-e2e.md`: 5-minute idle
daemon RSS 2.86 MiB / cgroup peak 3.84 MiB / MemAvailable min 11.8 MiB, one-shot
peak 3.71 MiB, 19/20 scenario checks (harness-only SIGTERM failure, verified
clean when signalling the daemon pid directly). Notes: after a guest kernel panic
(caused by earlier `sshd` OOM kills when staging binaries in `/tmp` tmpfs), durable
state survived and `telegram-state.json` dedupe correctly ignored replayed updates.
# Status and verification

Native read-only process observability is described in [MONITORING.md](MONITORING.md):
`status` tool, Telegram `/status`, and `picochili status --json` sample Linux
procfs on demand without granting the model workspace access to `status.json`.
Unknown token/cost fields remain unavailable, not zero.

## Wave v12–v13 (2026-12-22) — P2 integration, native SSH, dependency policy

- **Dependency policy (v13)**: PicoChili code remains 100% Rust, standalone binary;
  C/assembly is allowed for well-maintained security-critical dependencies:
  TLS default is `rustls` + `ring`, SSH uses `russh` + `ring`. The pure-Rust
  `rustcrypto` TLS provider is opt-in experimental.
- **Native SSH** (`pico-tools`, feature `ssh`, on by default): real `russh` client
  with strict `known_hosts` verification (unknown/mismatch/`@revoked` refused
  pre-connect), 0600 key file, single exec channel, bounded stdout/stderr, exit code,
  15 s timeout, dedicated worker thread. Binary delta +122 KB on that branch.
- **Semantic memory** (`[memory.semantic]`): embeddings client + cosine index,
  `memory index` / `memory search`, optional `memory_search` tool.
- **Voice** (`[voice]`): `voice transcribe FILE` / `voice speak TEXT --out FILE`.
- **A2A** (`[a2a]`): agent card + task endpoints served by the daemon; optional
  `run_turn` completes tasks via a bounded read-only turn.
- **Browser tool** (`[tools.browser]`): `browser_navigate` / `browser_eval` through a
  loopback-only CDP client (HTTP discovery + WebSocket).
- **Web UI** (`[webui]`): single-page inline chat UI + `api/chat`, served behind the
  webhook server secret; backed by a bounded read-only one-shot turn.
- **Hardware guide**: `docs/HARDWARE.md` (cheap 64 MB boards, measured budget,
  cross-compile and minimal-rootfs recipes).
- Gates: fmt/clippy clean, workspace **820 passed / 0 failed / 1 ignored**, release
  binary **4,214,592 bytes** host / 4,212,680 bytes Docker build; live reference VM
  e2e **20/20** (`docs/reports/low-memory-vm-e2e.md`).
- Known gaps: `voice.ca_file` parsed but not applied (no custom CA in voice client);
  A2A/webui run-turn is read-only by design; hardware board validation pending.

## Wave v14 (2026-12-22) — closing logged gaps

- **`[tools.ssh]` in the binary**: `enabled=false`, `known_hosts_file`, `key_file`,
  `max_output_bytes=16384`, `timeout_secs=15`; `ssh_exec` {host, command} is exposed
  only when enabled and goes through the same owner approval broker as `terminal`
  (canonical arg digest, full host+command notice, `/deny` refuses before any
  connection). Doctor line `tools.ssh: enabled hosts=<known_hosts path>|disabled`
  (no secrets). Host-key refusal now surfaces as `Denied`.
- **Voice custom CA**: `VoiceConfig.ca_file` applied to STT + TTS, missing/empty/
  oversized file rejected before network I/O; loopback self-signed HTTPS test.
- **Loopback SSH server tests**: in-process `russh` server — exec success
  (exit code/stdout/stderr), host-key mismatch denied, unknown host refused,
  timeout `timed_out`, truncation `truncated`; no aws-lc-rs in the tree.
- Gates: fmt/clippy clean, workspace **833 passed / 0 failed / 1 ignored**, release
  binary **5,439,824 bytes** host / 5,442,008 bytes Docker build (SSH linked in:
  +1.23 MB vs v12, RAM unchanged); live reference VM e2e **20/20**
  (`docs/reports/low-memory-vm-e2e.md`).

## Wave v15 (2026-12-22) — user experience

- **Web UI + approvals**: `GET api/tools`, `GET api/approvals`,
  `POST api/approvals/{id}` {"approve":bool}; HTML page has Tools and Approvals
  panels (2 s poll, Approve/Deny buttons, inline assets, < 32 KiB); endpoints capped
  (64 tools / 32 approvals / 4 KiB body), 400/404/413/502 mapping.
- **TUI completion**: `ChatBackend::submit_command`; `/approve <id>` and `/deny <id>`
  route to the backend (no model call), tool/approval events render with a prefix.
- **OpenAI Codex auth**: authorization-code + PKCE S256 flow in `pico-wire::oauth`
  (`AuthCodeFlow`, `pkce_pair`, `build_authorize_url`, `parse_callback_query`,
  `exchange_code`, `refresh_with`, `wait_for_callback` loopback listener);
  `picochili auth login openai-codex` stores tokens (0600) and the provider preset
  uses them; `auth status` never prints tokens.
- **Auto semantic memory**: `[memory.semantic] auto_refresh` (default true when
  enabled) — debounced (60 s) background re-index of memories + session summary,
  single worker, never blocks replies.
- **Setup wizard**: `picochili setup [--output PATH] [--non-interactive] [--force]`;
  validates first, writes 0600 config + secret files atomically (relative `--output`
  resolved to a real parent dir), then runs doctor; `PICOCHILI_*` env for
  non-interactive mode.
- Gates: fmt/clippy clean, workspace **874 passed / 0 failed / 1 ignored**, release
  binary **5,532,208 bytes** host / 5,530,296 bytes Docker; live VM e2e **20/20**
  (`docs/reports/low-memory-vm-e2e.md`).
- README "What works", CLI list and "Known gaps" refreshed for v6–v15.

## Wave v16 (2026-12-22) — advanced features

- **Browser automation**: `pico-ext::automation` multi-step scripts (Navigate, Click,
  Type, WaitFor, Eval, ExtractText), <= 16 steps, per-step and total timeouts, text
  caps; `browser_run` tool wired under `[tools.browser]` (args <= 8 KiB, JSON
  `{ok, results}`).
- **Persistent tasks**: `pico-store::tasks` (`TaskStore`, per-task JSON 0600, 500
  tasks max, checkpoints <= 64 KiB, corrupt files skipped and reported);
  `picochili tasks list|show|add|resume|abandon`; daemon startup calls
  `recover_interrupted()` and logs `tasks: recovered=N`.
- **Multi-agent orchestration**: `pico-agent::orchestrator` (<= 8 agents, sequential
  or parallel capped at 4 threads, shared budget, FailFast/ContinueOnError);
  `[tools.orchestra]` -> `delegate_agents` tool with read-only bounded sub-agents.
- **Documents**: `pico-tools::documents` (md/json/csv/tsv/log/text/html extraction,
  binary refusal, HTML strip without new deps); `[tools.documents]` ->
  `document_read` confined to the workspace.
- Doctor lines for documents/orchestra/tasks, no secrets.
- Gates: fmt/clippy clean, workspace **938 passed / 0 failed / 1 ignored**, release
  binary **5,647,424 bytes** host / 5,649,544 bytes Docker; live VM e2e **20/20**
  (`docs/reports/low-memory-vm-e2e.md`).
- Cross-compilation: `cross build --target riscv64gc-unknown-linux-gnu --bin picochili`
  produced a 4,366,760-byte RISC-V ELF (not yet run on hardware).

## Wave v17 (2026-12-22) — launch readiness

- **First public release**: GitHub Release `v0.1.0` (tag on `206a54c`) with
  `picochili-x86_64-unknown-linux-musl` (5,765,376 B) and the cross builds
  `aarch64-unknown-linux-musl` (4,605,600 B), `armv7-unknown-linux-musleabihf`
  (4,557,092 B), `riscv64gc-unknown-linux-gnu` (4,366,760 B) + `SHA256SUMS`;
  all assets verified downloadable (HTTP 200, sha256sum -c OK).
  `.github/workflows/release.yml` rebuilds them from a `v*` tag with tests +
  cross matrix; `docs/RELEASE.md` documents the process.
- **One-command installer**: `install.sh` (POSIX sh) with OS/arch detection,
  checksum verification (refusal + cleanup on mismatch), `--dir/--version/
  --base-url/--dry-run/--uninstall`; 11-case local fixture test suite passes
  (`scripts/test-installer.sh`); `docs/INSTALL.md`.
- **Office documents**: `pico-tools::documents` now extracts PDF (text layer,
  FlateDecode), DOCX and XLSX via an in-memory zip reader (`flate2` pure-Rust
  backend only); caps (500 entries / 4 MiB entry / 16 MiB total, 200 PDF streams),
  zip-slip and encrypted-file refusals; synthesized-fixture tests.
- **Tasks auto-resume & Telegram**: `tasks run <id> [--force]` executes a real
  turn in session `task-<id>` with checkpoint/attempts; `[tasks] auto_resume`
  + `max_attempts` recovery on daemon start (sequential background task);
  Telegram `/approve` `/deny` confirmed wired to the approval broker (unit + e2e
  tests); inbound Telegram voice/audio notes (download cap 10 MiB → STT →
  `[voice] <transcript>`), optional spoken replies via `voice_replies` (sendVoice
  cap 1 MiB, text fallback); doctor lines for all of it.
- **Cloud auth helpers**: `pico-wire::sigv4` (AWS Signature V4, official test
  vector) and `pico-wire::bedrock` (Converse body/response mapping, endpoint
  builder, env credentials) — not yet wired into a provider preset.
- **Repo**: MIT `LICENSE` added; README installation section refreshed with the
  one-liner and the v0.1.0 asset table.
- Gates: fmt/clippy clean, workspace **981 passed / 0 failed / 1 ignored**,
  release binary **5,759,616 bytes** host / 5,751,256 bytes Docker;
  installer fixture suite 11/11.
- Live VM e2e for the v17 binary: **did not complete** — the 95 MiB reference
  VM became unreachable over SSH (ICMP still answers; consistent with a guest
  memory panic) midway through the run. Last complete VM run remains **v16
  20/20**; a re-run is pending a host-side VM reset.

### v17 VM e2e (re-run) — 20/20

After the earlier transient stall (guest unreachable over SSH under memory
pressure, up without reset), the same v17 binary passed the full suite:
**20 passed, 0 failed** — one-shot peak 4,452,352 B; idle RSS 2,552 KiB;
idle cgroup peak 5,955,584 B; MemAvailable min 11,568 kB; SIGTERM peak 6,692,864 B.

## Wave v17b (2026-12-22) — closing launch blockers

- **AWS Bedrock is a real provider**: `pico-wire::bedrock::BedrockClient` signs
  Converse requests with SigV4 over rustls (optional CA file, bounded bodies,
  timeout, credentials from `AWS_*` env or 0600 `key_file`); `[providers.bedrock]`
  (`region` default us-east-1, `model_id` default `amazon.nova-micro-v1:0`);
  non-streaming single-message replies, tools not forwarded; doctor line
  `provider: bedrock region=… model=… creds=env|file|missing`; mock HTTPS tests.
- **`picochili import-openclaw`**: tolerant OpenClaw-style import (JSONL
  conversations → sessions, markdown/JSON memory files → memory store), dry-run
  default, `--apply`, `--rollback`, `--force` re-apply keeps the original backup;
  bounded (5000 files / 64 MiB), symlinks refused, path traversal sanitized;
  `docs/IMPORT-OPENCLAW.md`.
- **Benchmarks**: `scripts/bench.sh` + `scripts/mock_openai.py` measure the
  release binary on the build host; `docs/BENCHMARK.md` holds the real numbers
  (size 5,759,616 B, `--version` median 1.35 ms, doctor median 1.74 ms, idle
  daemon VmRSS 6,244 kB, one-shot vs local mock 60 ms / 6,736 kB peak RSS) and
  states that Hermes/OpenClaw/PicoClaw were not measured, with the method for a
  fair comparison.
- **64 MB demo runbook**: `docs/DEMO-64MB.md` (asset choice, install, minimal
  config, cgroup check, checklist) marked NOT YET executed on hardware.
- Gates: fmt/clippy clean, workspace **998 passed / 0 failed / 1 ignored**,
  release binary **5,854,984 bytes** host / 5,846,624 bytes Docker; live VM e2e
  **20/20** on the final binary (one-shot peak 4,435,968 B; idle RSS 2,604 KiB;
  idle cgroup peak 5,668,864 B; MemAvailable min 12,236 kB; SIGTERM peak
  6,656,000 B).

## Wave v18 (2026-12-22) — PicoChili rebrand

- Renamed PicoHermes -> PicoChili everywhere (crate/binary `picochili`, env
  `PICOCHILI_*`, paths `/etc/picochili` `/var/lib/picochili`
  `~/.config/picochili` `~/.local/share/picochili`, release assets
  `picochili-<target>`, repo `github.com/hermespromox/picochili`, version 0.2.0).
  `import-hermes` and upstream Hermes references unchanged.
- Backward compatibility: legacy `PICOHERMES_*` env vars still read with one
  deprecation warning per var; `picochili migrate [--dry-run]` plus automatic
  startup detection copies legacy config/sessions/memories/credentials/tasks
  without moving, overwriting or deleting anything (manifest 0600, 5000 files /
  256 MiB caps, symlink refusal). `docs/MIGRATION.md`.
- Brand: official PicoChili pixel mascot pack (28 state SVGs + preview) under
  `assets/brand/mascot/`; emblem/favicon/logos/banner derived from
  `picochili-logo.svg`; web UI embeds the pixel emblem inline + data-URI
  favicon (page < 24 KiB); `docs/BRAND.md`.
- Landing page: `site/` (vanilla HTML/CSS/JS, self-hosted fonts, interactive
  mascot states, measured benchmarks, live GitHub stars/contributors with
  fallback) + `.github/workflows/pages.yml`.
- Gates: fmt/clippy clean, workspace **1012 passed / 0 failed / 1 ignored**.
- Binaries: host release 5,912,160 B; Docker build 5,903,800 B; cross
  x86_64-musl 6,023,488 B, aarch64-musl 4,798,184 B, armv7-musl 4,774,228 B,
  riscv64-gnu 4,567,592 B.
- Live VM e2e on the 0.2.0 binary: **20 passed, 0 failed** — one-shot peak
  5,521,408 B, idle daemon RSS max 3,000 KiB, idle cgroup peak 5,750,784 B,
  MemAvailable min 12,920 kB, SIGTERM peak 6,397,952 B.
- Bench (host, 0.2.0): binary 5,912,160 B; `--version` median 1.45 ms;
  `doctor` median 1.88 ms; idle daemon VmRSS 6,260 kB; one-shot vs local mock
  60 ms / 6,572 kB peak RSS. No regression vs 0.1.0 (1.35-1.45 ms, 6.2 MB RSS).

### Post-release verification (2026-12-22)

- Public install fixed: `curl ... install.sh | sh` without `--version` 404'd
  because it requested `/releases/download/latest/...`; it now resolves
  `latest` to `/releases/latest/download/...`. Covered by installer tests.
  Verified in a fresh `debian:bookworm-slim` container: default install →
  `picochili 0.2.0` → `picochili setup --non-interactive` → `doctor` OK →
  `--uninstall` OK, SHA-256 matching the published `SHA256SUMS`.
- **64 MiB RAM VM demo**: real QEMU `-m 64` guest (Linux 6.12 tiny kernel
  2.0 MB, BusyBox initramfs, static v0.2.0 binary) boots, runs `doctor`, a
  full one-shot agent turn over TLS to a remote LLM endpoint (reply `OK.`,
  exit 0), and the daemon idle at **4,624 kB RSS** with a clean SIGTERM.
  Raw output and reproduce script: `docs/reports/vm-64mb-demo.md`,
  `scripts/vm-64mb-demo.sh`. Physical SBC validation (Milk-V Duo, Luckfox
  Pico) remains pending — no board available.

### Comparator benchmark (2026-12-22)

Same host, same harness (`scripts/compare-bench.sh`, raw outputs under
`docs/reports/bench-comparators-2026-12-22/`), pinned release artifacts:
PicoChili v0.2.0 vs PicoClaw v0.3.1, ZeroClaw v0.9.1, Hermes Agent v1.0.8 and
OpenClaw 2026.12.18. PicoChili 6.0 MB footprint / 1.95 ms CLI startup /
4,524 kB idle RSS vs PicoClaw 36.8 MB / 20.3 ms / 29.7 MB, ZeroClaw 82.4 MB /
28.9 ms / 39.6 MB, Hermes 495.9 MB + 108 MB Python / 356 ms / 281 MB, OpenClaw
630.0 MB + 202 MB Node / 137 ms / 1,770 MB. Caveats (runtime floors, install
methods, readiness times, not-measured turns) are in `docs/BENCHMARK-COMPARATORS.md`.

### Fix: OpenRouter end-to-end (2026-12-23)

First live test against the real OpenRouter API (`openai/gpt-4o-mini`, streaming)
returned the correct answer but exited 4 with `stream event received after
completion`: OpenRouter repeats the terminal chunk (finish_reason `stop` again,
plus usage) after the first finish chunk. `ToolCallAssembler` now records a
trailing `Usage` event and ignores a repeated `Completion` event; any other event
after completion stays a protocol error. Verified live: plain prompt, arithmetic,
a tool-calling turn (`list_dir` on the workspace) and persisted sessions all exit 0.

### Release v0.2.1 (2026-12-23)

CI-built release published by the tag workflow (fmt/clippy/tests + 4 cross builds + publish all green):
`picochili-x86_64-unknown-linux-musl` 6,015,296 B, `aarch64` 4,798,184 B, `armv7` 4,770,132 B,
`riscv64` 4,567,592 B + `SHA256SUMS`. Verified: `install.sh` (default latest) installs 0.2.1;
the downloaded 0.2.1 binary completed a live OpenRouter turn (exit 0).

### Parity backlog — PC-01 / issue #1 (Telegram activity heartbeat)

- `pico-wire::telegram::Bot::send_chat_action` (`sendChatAction`).
- `pico-gateway::telegram::activity::activity_loop`: immediate `typing`, refresh every 4 s, stop via `Notify`; failures are best effort (reported, never fatal).
- `daemon.rs`: heartbeat starts only when a Telegram-originated turn actually begins executing in the turn worker (never while queued, never for other channels), and is dropped before the final reply is enqueued.
- Tests: `telegram::activity` cadence/stop/failure (paused clock, mock API), Send check.

### Parity backlog — PC-02 / issue #2 (Telegram streaming replies and bounded tool progress)

- `pico-wire::telegram::Bot::edit_message_text` (`editMessageText`, plain text without `parse_mode`); bot menu now advertises `/verbose` and `/streaming`.
- `pico-gateway::telegram::progress`: bounded in-memory `ProgressState` (tail of visible answer text capped at 3000 UTF-16 units, at most 8 compact sanitized tool summary lines, never persisted/queued per token) + throttled coalescing `progress_loop` over one editable status message. 429 honors `Retry-After`; repeated edit failures or a missing `message_id` degrade to final-only without duplicate finals; the final status is a compact honest marker (`complete` / `cancelled` / `failed`) so durable outbox replies stay the single complete copy.
- `picochili::run::execute_turn_events`: forwards visible `TextDelta` and tool lifecycle (`ToolStarted` / `ToolSucceeded` / `ToolFailed`) names only — never arguments, hidden prompts or chain-of-thought fields. `daemon.rs` turn worker now feeds these compact events into the Telegram progress task; cancelled replies with partial text get an explicit `[cancelled]` suffix.
- `/verbose [off|summary|tools]` and `/streaming [on|off]` runtime toggles; `[channels.telegram]` gains `streaming` (default `true`) and `progress` (default `summary`) with serde validation.
- Tests: progress throttle/coalesce, 429 retry, edit-failure and missing-`message_id` final-only fallback, empty chunks, Unicode/markup bounds, tool sanitization, command toggles, cancelled final text, dedupe/offset persistence across restart, and `editMessageText` wire mapping. Footprint: no new crates; per-turn progress state is bounded (~3.6 KiB max) and written only to memory.
### Parity backlog — PC-09 / issue #7 (durable agent-run registry)

- `picochili::agent_runs`: JSON registry under `<data_dir>/agents` (0600 records, 0700 root), states `queued/running/blocked/completed/failed/cancelled/interrupted`, session/owner scoping, paginated listing, oldest-terminal retention (64 runs) and results stored separately (`agents/results/<id>.txt`, 8 KiB cap).
- Non-blocking `spawn` returns a stable run ID immediately; child runs on its own worker thread (no runtime per idle child). `list`/`status`/`wait` (condition variable, bounded timeout)/`result` service methods plus the model-facing `agents` tool when `[tools.subagent] enabled`; synchronous `delegate` remains unchanged.
- Daemon startup runs `recover_agents_on_start` (`agents: recovered=N`): non-terminal runs become explicit `interrupted`, never false `completed`.
- Duplicate `request_id` spawns are idempotent under a spawn lock; terminal records are never overwritten by late completion events.
- Tests: restart recovery, prompt return + wait/result, duplicate/concurrent spawns, scope isolation, pagination, retention, bounded results.

### Parity backlog — PC-10 / issue #8 (stop, steer, continue)

- `pico-agent::subagent`: bounded `SteerMailbox` (4 messages x 2 KiB), `RunControl` deadline (`timeout_at` races the provider stream), explicit `SubAgentCheckpoint` emitted around every tool dispatch and safe iteration boundary, and `run_controlled`.
- Steering is appended as plain user content at the next safe iteration, drained once, acknowledged idempotently by sequence and cannot change the allowlist or write gate.
- Continuation resumes from the last safe checkpoint with a fresh bounded `DelegationBudget`; completed tool results are retained and pending/unfinished calls are marked "not replayed" instead of executed again.
- `AgentRunManager::stop` cancels the run and every owned descendant in the same owner/session (never siblings or other sessions), propagates through each active `CancelToken`, and terminal records reject late completion overwrites. `steer` persists once before delivery; `resume` requires an eligible status plus stored checkpoint.
- Model-facing `agents` tool adds `stop` / `steer` / `resume` (`continue`) alongside the registry operations; checkpoints live under `agents/checkpoints/<id>.json` (128 KiB cap).
- Tests: safe-boundary steering + policy non-elevation, mailbox bounds, cancellation between tool calls, provider deadline, checkpoint continuation without tool replay, parent→child cancellation, sibling isolation, late completion, steer persistence/ack, resume eligibility and timeout forwarding.

### Parity backlog — PC-13 / issue #11 (`/agents` live supervision)

- Telegram `/agents [list [offset]|show ID|stop ID|steer ID message|resume ID|help]` parser in `pico-gateway` (validated run ids, bounded 2 KiB steer text, static invalid-usage reasons, never echoes raw oversized text); `agents` added to `setMyCommands`.
- Same `AgentRunManager` registry backs Telegram, generic chat channels, TUI (`TuiBackend::submit_command`) and Web UI (`GET {path}api/agents`, `POST {path}api/agents/{id}` `{action: stop|steer|resume}` plus an Agents panel with Stop/Steer/Resume buttons; page remains under the 24 KiB cap).
- Compact status lines show id, name, status, elapsed time, turns, tool count, last tool, terminal reason and result reference; `/agents show` is metadata/references only (no raw reasoning or full transcript). Telegram progress updates use the coalescing outbox with incident id `agent:<run-id>` (no per-token message); actions are scoped to owner + session (Web UI scopes by owner and the record's own session).
- Tests: 3-child completed/failed/cancelled view, session isolation, delayed/duplicate progress idempotence + bounded observer events, Telegram command handling, TUI command handling, Web UI API/panel/validation, gateway parser. Fake runner used for all automated tests; no live real-provider run was executed in this environment (no provider credential configured) — that acceptance check remains open.
### Parity backlog — PC-11 / issue #9 (scoped child toolsets/provider/workspaces)

- Typed `AgentToolset` (`read_only` default, `research`, `reviewer`, owner-authorized `engineering`) with parent-exposed policy intersection in `FilteredToolExecutor`; delegation tools always denied; children never widen parent permissions or receive parent transcript (opt-in bounded parent context <= 4 KiB).
- Per-run provider/model override validated against `[tools.subagent] allowed_models` / `allowed_providers` and the configured parent provider before any network/process/file effect; denied toolsets/models fail closed before workspace creation.
- Isolated child workspace (`<workspace>/.picochili/agents/<child>` or confined `workspace_subdir`, symlink components refused), isolated session/memory data directory, confined terminal cwd; no global CWD mutation. MCP servers cleared unless engineering + `allow_mcp`.
- Child approvals route through the parent owner `ApprovalBroker` retaining canonical argument digest and binding the exact child workspace root; read-only stays `WriteGate::Denied` by default.
- Tests: toolset authorization/model override, research web tools, reviewer confinement/symlink refusal, engineering owner-approval write confinement, read-only denial, parent policy intersection, bounded context. Footprint: no new crates/runtime; only small config fields and lazily built child tools.

### Parity backlog — PC-12 / issue #10 (shared resource accounting and admission)

- `pico-agent::resources`: central `ResourcePool` with atomic reservations for turns, tool calls, output bytes, estimated/actual tokens, optional spend, wall time and concurrency. Reservations are acquired under one short accounting lock (never held across I/O/child execution), settled/unused returned on `settle`/`Drop`; poisoned locks fail closed.
- `SubAgentRunner::with_reservation` consumes turns/tool calls/output from the shared parent reservation; `Orchestrator::run_admitted` reserves per child, settles after completion, and enforces concurrency admission. `[tools.orchestra] max_parallel` defaults to `1` (minimal) and requires explicit opt-in `2`/`4` (standard); admission uses injected/`/proc/meminfo` available RAM with sequential fallback and clear refusal under the 12 MiB floor.
- Deterministic failure accounting: `OrchestrationResult` reports `skipped` children with reasons and `running_at_end == 0`; fail-fast and admission refusal account for every requested child; oversized plans and depth > 2 are refused before any runner starts; `DelegateAgentsTool` shares one pool across repeated calls in a turn.
- Config rejects invalid `max_parallel`; pool limits are derived from `max_agents *` per-child limits. Tests cover concurrent reservation races, quota exhaustion/unused return, minimal 1-child, standard 2/4 admission, constrained-RAM fallback, skipped/failed accounting, repeated orchestration (no state growth) and oversized plans.
- Footprint: no new crates, no orchestration framework, no extra resident threads beyond at most admitted worker threads (minimal profile = 1). 64 MiB minimal profile admission path is unit-tested and stays sequential; raw RSS peaks for 1/2/4-child real-network scenarios were not re-measured in this branch (no 64 MiB VM run), so no memory claim beyond the existing baseline is made here.

### Parity backlog — PC-14 / issue #14 (named, versioned agent profiles)

- `picochili::agent_profiles`: small JSON profiles under `<data_dir>/agent-profiles/` (0600 files, 0700 dir) plus bounded `links.json` (<=256 task links); no resident agent process per profile. Built-in `researcher`, `developer`, `reviewer` defaults are lazily available and can be overridden/disabled.
- Profiles carry instructions, toolset, optional authorized model/provider, optional narrower allowed tools, private memory namespace, confined workspace subdir, turns/calls/output limits and explicit `background` opt-in. Create/update/enable/disable are validated against config, bump version, keep bounded history (<=16 versions) and persist across restart; disabled profiles fail closed at run time and disabled background jobs never autostart.
- `delegate_agents` extended (not a second engine): agent entries accept `profile` plus typed per-run fields; profile routing resolves instructions/toolset/model/limits/namespace, refuses conflicting/widening overrides, rejects disabled/unknown/invalid profiles before any child starts, and returns `profile` + bounded `result_ref` (`agent://<task>/<agent>`) with links persisted. Single `delegate` accepts `profile` too.
- CLI: `picochili profiles list|show <name>|create|update|enable|disable|links` (owner-facing approved controls). Tests: builtin defaults, create/update/disable versioning and restart persistence, fail-closed invalid policies (unknown toolset, delegation/widening tools, unauthorized model, traversal/namespace/oversize), CLI lifecycle, two independent roles with separate contexts/memory namespaces/sessions and result refs, disabled profile refused before child start, links persistence and disabled background no-autostart. Footprint: small lazy config files only; no runtime dependency.

### Parity backlog — PC-17 / issue #17 (durable checkpoints + reconciliation)

- Task store format v2 (`pico-store::tasks`): versioned `StepCheckpoint` records (state, attempts, bounded input/result/idempotency refs, reconciliation status, safe-to-retry flag), task deadlines, retry backoff and durable final result; files without `version` remain readable as v1 and are migrated with backups in `<tasks>/legacy` plus rollback. Bounded append-only checkpoint history with compaction (128 records, pending reconciliation never dropped).
- `ToolStepHooks` in the turn pipeline writes an in-flight checkpoint before every tool dispatch and a result checkpoint after; read-only tools are safely retryable, side-effecting tools recover as `uncertain` and the task as `blocked` until `tasks reconcile <id> [--deny]`.
- `tasks run` enforces deadlines/timeouts, records backoff on retryable failures and stops at the retry ceiling with a readable error; daemon startup migrates then recovers (`tasks: migrated=`, `tasks: recovered=`).
- Footprint: one JSON file per task (no new crate/dependency, no judge service); online state is bounded by the existing 500-task / 128 KiB file caps and 128 checkpoint records.

### Parity backlog — PC-16 / issue #16 (background tasks + side questions)

- Telegram commands `/background <prompt>`, `/btw <question>`, `/task status|stop|resume [id]` (parser + published bot menu); arguments bounded to 1 KiB. Generic chat/webhook channels answer that these are Telegram-only.
- `/background` creates a task in the existing store bound to the authorized chat (`notify_chat_id`) with `[tasks] background_timeout_secs` (default 3600) as deadline and enqueues it on a capacity-1 sequential worker (minimal profile: concurrency off/sequential); tools stay behind the owner approval broker and `/task stop` cancels the active turn token.
- `/btw` runs a bounded read-only turn on a worker thread (daemon turn runner, 30 s, ephemeral session) and replies through the outbox without touching the active turn queue.
- Terminal Done/Failed/Blocked results enqueue one notification per task (`notified` flag; restart interruption notice uses `restart_notified`), delivered through the existing durable outbox (at-least-once, bounded retries; not exactly-once). Temporary WAN loss is absorbed by the outbox; queue size is bounded and `MAX_TASKS` bounds stored tasks.
- Footprint: reuses task store, scheduler and outbox; no broker, no new dependency, +~4.5 KB code path only.

### Parity backlog — PC-15 / issue #15 (standing goals)

- Durable `pico_store::goals` (`GoalStore`, one active goal in the minimal profile): objective, explicit completion criteria with required concrete evidence, task references, checkpoints, notify chat, and persisted `GoalBudget` (`max_turns`, `max_seconds`, `max_tokens` estimated from turn bytes, `max_retries`) plus usage counters. One compact JSON per goal (0600, 64 KiB cap, 32 checkpoints, 16 criteria, corrupt files isolated).
- Telegram `/goal set <objective> | <criterion> | ...`, `/goal status|pause|resume|clear` (parser + bot menu). `/goal set` creates a linked task checklist and enqueues the goal on a capacity-1 sequential worker that runs one criterion per bounded read-only turn (`DaemonGoalRunner`, side effects denied, 60 s per turn).
- Evidence-based completion: only model output prefixed `EVIDENCE: <concrete proof>` satisfies the targeted criterion; vague `DONE`/`NOT_DONE` output costs a retry; a goal is never `completed` while any mandatory criterion lacks evidence. Budget exhaustion, retry ceiling, errors and owner pause/clear exit with a readable state; owner pause is preserved if it arrives during a turn.
- Crash/resume: goal and budget state persist atomically across restarts; re-running `advance_goal` continues from the next missing criterion. Unit tests cover multi-turn advance, pause/resume, missing criteria, turn/time/token/retry exhaustion, fixed-limits worker, and reopen-after-crash.
- Footprint: one active goal, compact JSON record, no judge service, no new dependency; release binary delta not re-measured in this branch (code-only addition, ~15 KB source).
### Parity backlog — PC-18 / issue #18 (user-managed schedules)

- **`/cron list|show|add|update|pause|resume|confirm|run|remove`** on Telegram, generic chat channels and CLI (`picochili cron ...`), backed by one bounded `user-schedules.json` store (max 64 schedules, 128 KiB, 0600, atomic writes).
- **Cron-like rules with explicit timezone/DST**: 5-field cron (`M H DOM MON DOW`), interval and daily rules; `UTC`, fixed `±HH:MM`, `Europe/Paris` and `America/New_York` built-in DST rules (no tzdata crate). Spring-forward nonexistent times shift forward; fall-back ambiguous times run once at the earliest instant and duplicate triggers are suppressed. Listings show next run + timezone.
- **Missed-run policy** per job (`catchup` = one bounded catch-up, `skip`); restart preserves schedule state in `scheduler-state.json`.
- **Policy**: independent session scope + stored skill references; notification destination restricted to the authorized owner chat; external-action schedules stay disabled until explicit confirmation; per-run token budget applied; scheduled/manual runs strip web/terminal/SSH/browser/MCP/orchestra/subagent tools and hooks and use the read-only workspace gate. One existing bounded scheduler timer queue + one turn worker (no thread per schedule).
- **Policy-filtered `schedule_manage` tool** for the model: same bounded store, owner-chat-only destination, confirmation enforced, cannot grant tools or permissions; secret references stay private.
- Tests: DST spring/fall + duplicate triggers, missed catch-up/skip, restart state, cron parser bounds, schedule CRUD/confirmation/restricted config/notification policy.

### Parity backlog — PC-19 / issue #19 (workflow DAG + paged /tasks board)

- **File-backed workflow DAG** (`pico-store::workflow`): one small JSON file per workflow under `<data_dir>/workflows` (max 200 workflows, 128 KiB/file, max 32 nodes, 64 edges, depth 8, 2 parallel eligible nodes; mode 0600, atomic writes). Nodes carry prerequisites, optional role label, durable status, attempts, checkpoint, artifact refs, block/unblock and optional approval gate. No external queue/DB and no code evaluation.
- **Validation before effects**: cycles, self-dependencies, unknown prerequisites, duplicate ids, limits and inconsistent approval states reject the definition before any file is written.
- **State machine**: failed/blocked dependencies block downstream nodes; approvals are durable on the node and are never cleared by retry/resume; denied approval stays blocked; restart recovery marks `Running` nodes `Interrupted` and they are eligible to resume with durable status.
- **CLI** (`picochili workflow list|show|add|run|resume|block|unblock|approve|deny|remove`) and **Telegram/chat `/tasks`** board (`/tasks [board] [page]`, `show`, `run`, `block`, `unblock`, `approve`, `deny`, `remove`), paged and bounded (10 entries/page, max page capped). Step execution reuses the task turn pipeline (`execute_turn_streaming`, read-only `WriteGate::Denied`, one durable session per step); role/agent assignment is carried as a bounded prompt label — named agent-registry routing depends on PC-09/PC-10 APIs not merged here.
- **Daemon**: startup `workflows: recovered=N` marks interrupted nodes and (with `[tasks] auto_resume`) sequentially resumes interrupted workflows; no extra runtime thread per workflow.
- **Web UI**: `GET {path}api/tasks`, `GET {path}api/tasks/{page}[/{page_size}]` bounded board endpoint + Tasks panel with Prev/Next paging in the single-page UI; backend combines persistent tasks and workflows.
- Tests: cyclic/invalid graphs rejected before effects, node/edge/depth/parallel limits, failed dependency blocking, approval gate retry/resume enforcement, restart recovery/resume, paged board bounds (store, CLI, Telegram helper, Web UI endpoint).


### Parity backlog — PC-21 / issue #21 (automatic bounded context compaction)

- `pico-agent::context`: `extract_pinned_facts` (lines starting with `PIN:`, `PINNED:` or `!` in MEMORY.md, capped at 2 KiB) and `compact_turns` (recent complete, pairing-valid turns kept whole with tool call/result pairs; older/incomplete/invalid turns summarized; pinned facts preserved at the head of the bounded summary).
- `run.rs`: automatic summary generation now includes pinned facts; summary persistence failures fall back to the deterministic summary with a visible `warning:` notice instead of failing the turn; existing versioned summaries are reused so repeated compaction stays bounded. Original durable transcript is never deleted.
- `/compact`: explicit bounded compaction in Telegram/generic channel commands (`pico-gateway::telegram::Command::Compact`), reporting kept/dropped turns, summary version and source sequence range.
- Live history replay now reconstructs assistant tool calls and tool-role results from persisted events; turns with invalid/incomplete pairing are marked incomplete and omitted visibly instead of splitting pairs.
- Tests: pinned-fact compaction preserving tool pairs and repeated-compaction bounds, live history tool-pair reconstruction/invalid-pair omission, summary failure fallback + warning, explicit `/compact` report/reuse, command parsing.

### Parity backlog — PC-22 / issue #22 (`/memory` recall, corrections, tombstones)

- `/memory show|search|add|edit|forget|pending|confirm|reject` wired in Telegram + generic chat commands (`Command::Memory`); writes are explicit owner commands with revision-checked atomic updates, and model proposals still require `confirm`.
- `memory_cli::search`: bounded local lexical recall over `MEMORY.md`, `USER.md` and session events with source (`MEMORY.md`/`USER.md`/`session:<id> turn=<n>`), date, capped excerpts (240 chars), capped results (10) and capped output (4 KiB). Cross-owner searches are refused. Works with no embedding provider; optional semantic search remains the existing `memory search` CLI/tool.
- Corrections (`edit`/`replace`) update visible memory immediately. `forget` removes the fact and writes an atomic bounded tombstone list (`memories/tombstones.json`, 500 max) that filters both lexical recall and semantic indexing (`semantic_cli::collect_documents`); a corrupt tombstone file fails closed.
- CLI: `memory edit`, `memory forget`, `memory recall`; `pico-store::SearchMatch` now exposes event timestamps for dated source results.
- Known gap: normal session lookup still uses the existing bounded streaming keyword search (`Store::search`), not a separate full-text index; the semantic index remains atomic/opt-in.
- Tests: add/edit/forget/search with sources and dates, cross-owner refusal, tombstone filtering across memory + sessions, output caps, corrupt tombstone fail-closed.

### Parity backlog — PC-20 / issue #20 (`/skills`, workflow proposals, review and rollback)

- `/skills list|show|diff|approve|rollback|run` wired in Telegram + generic chat commands (`Command::Skills`) and CLI (`skills show`, `skills run`); `show`/`run` load one `SKILL.md` on demand (32 KiB cap), refuse inactive skills and skills requiring unavailable runtimes; `list` reports conflicts and active/inactive state.
- Verified completed turns with tool evidence automatically create a pending Markdown-only skill proposal (`propose_verified_workflow`, deterministic `workflow-<hash>` name, body capped at 4 KiB with scope/evidence/procedure, no executable assets). Failed tool turns referenced against an active skill create a bounded correction candidate (`propose_failure_correction`) instead of auto-running anything. Bootstrapped via `run.rs` owner notices; approval/rejection/rollback remain owner-controlled.
- Duplicate skill names are reported by `list` and refused for `show`/`run`; versioned approve creates vN and `rollback` restores the parent; imported skills stay inactive until reviewed.
- Footprint: lazy Markdown loading only, pending proposal body <= 4 KiB, catalog paging unchanged (8 KiB excerpt cap); no embeddings/always-on worker.
- Tests: workflow proposal review/approve/reuse/rollback, inactive skill refusal, duplicate/conflict detection, failure correction candidate stays pending, unavailable runtime dependency refusal.

### Parity backlog — PC-23 / issue #23 (post-task feedback, rate-limited reflection, evaluation)

- New `[learning]` config (`reflection_enabled = false` by default, `reflection_min_interval_secs = 300`, `reflection_max_per_day = 8`, `memory_opt_out = false`), validated at config load.
- `learning.rs`: every finished turn records a compact bounded `TaskFeedback` (success/failure, correction cue, reusable flag, 240-char observation/prompt excerpt, <= 8 tool names, atomic JSON ring of 200 records). No model call and no always-on worker.
- Optional reflection runs only when `reflection_enabled = true`, is rate-limited by interval and per-day count, and only on eligible tasks (user correction, failed task, reusable tool success). It creates pending memory/skill proposals for owner approval only; it never edits executable code, policy or permissions, and `memory_opt_out` suppresses memory proposals. Wired into `run.rs` post-task path; pending notices flow to Telegram/channel replies.
- Evaluation helper `learning::evaluate_responses` over `REPEATABLE_TASK_SET` reports before/after success, estimated extra tokens and negatives/regressions honestly. Known gap: the evaluation suite is exercised in unit tests with fixture responses; no live-model CLI eval runner is wired.
- Tests: disabled-by-default reflection + bounded feedback ring, approved correction changes visible memory (rejected stays inactive), rate-limit/daily cap/disable/memory opt-out, failed-task skill correction proposal, evaluation report with a negative regression.
- Footprint: feedback/reflection JSON files are small and bounded; reflection is deterministic and local; no local training, embeddings or extra worker.

### Parity backlog — PC-24 / issue #24 (tool registry, `/tools`, pipelines)

- Unified typed tool metadata (`pico-tools::registry`): groups, locality (local vs off-device), capability, mutation/approval flags, argument fields, MCP-prefixed discovery validation; diagnostics explain unavailable/disabled/policy-denied tools and never include secrets.
- `picochili tools list|show <name>` and Telegram `/tools [list|show <name>]`; `[tools] disabled = [...]` narrows the model-visible toolset (parent config is inherited by child agents).
- Declarative bounded pipelines (`[[tools.pipeline]]`, `pico-tools::pipeline`): <= 8 static steps, `{{input}}`/`{{prev}}` substitution, simple `when` conditionals, no scripting/eval; unknown/unsafe names, recursive steps (`pipeline`/`delegate`/`delegate_agents`), malformed schemas, disabled-step escalation and oversized input/output rejected; steps keep existing approval gates.
- Optional `[tools.runner]` external runner is diagnostic/metadata only (off-device locality); unavailable/missing runner does not break core turns. No interpreter/WASM/Python/Node/browser engine added to the minimal binary.
- Tests: registry metadata/MCP names, pipeline validation/substitution/conditions, disabled-tool denial/diagnostics, pipeline execution/conditions/escalation/oversize, runner-unavailable turn continuity, `/tools` parsing.

### Parity backlog — PC-25 / issue #25 (developer workflow tools)

- `content_search` (`pico-tools::devtools`): workspace-confined bounded text search — rejects traversal/absolute/secret paths and symlink escapes, skips binary/symlink files and `.git`/`target`/`node_modules`, caps scanned files (2000), file size (256 KiB), hits (200) and output (16 KiB) with an explicit truncation flag.
- `[tools.git] enabled = true` -> read-only `git_status` / `git_diff` tools (argv only, no shell, relative path filter validated, timeout, capped stdout/stderr, actionable "git is not available" message when missing). Git is invoked only when enabled.
- `[tools.presets]` configured build/test command presets (`run_preset` by preset name only; argv fixed by owner, no model-supplied arguments or shell interpolation): owned child process lifecycle (kill only that child on timeout, concurrent invocations independent, bounded stdout/stderr with truncation marker, non-zero exit reported as exit_code, missing binary yields actionable error) and owner approval gate (Denied/AutoApprove/approval broker).
- Read-only daemon turns disable presets. Tests: search bounds/protections, git enabled gating/missing-repo, preset timeout/output/missing/failed exit/concurrency/unrelated process survival, approval round-trip, end-to-end small repo search -> approved patch -> git_diff -> preset check, invalid config rejection.

### Parity backlog — PC-26 / issue #26 (versioned skill manifest marketplace)

- `pico-ext::skill_manifest`: minimal versioned manifest (`manifest_version=1`, name, version, relative source, SHA-256, capability `requires`, compatibility range, description) and local mirror `index.json` (`index_version=1`, <= 500 entries, <= 256 KiB bounded parse); capability allow-list (`skills`, `workspace*`, `memory`, `documents`, `tools`, `network`, `git`) rejects interpreters/browser/plugin execution (e.g. `python`); compatibility ranges (`>=`, `<=`, `>`, `<`, `=`, `*`) checked against the running version.
- CLI `skills search|inspect|install|update|remove` (plus existing list/propose/diff/approve/rollback): explicit `[skills] registry` local directory/`file://` mirror, `offline = true` fail-fast; paginated search (`--page/--limit`, bound 1..=100); inspect reports trust/checksum/requires/compatibility/installed version; install/update dry-run validate without writing; versioned install/update through `SkillStore::install_skill` keeps rollback history; remove is dry-run capable and refuses non-empty skill directories.
- Package safety: bounded package (<= 32 files, <= 256 KiB total, SKILL.md <= 32 KiB), checksum verified, symlink package/nested symlink refused, traversal source refused, malformed/oversized index rejected, executable/plugin assets never installed (recorded as inactive and reported), skill name must match `SKILL.md`; installer writes only local data/state, reads no credentials and transmits nothing; local skills remain usable without registry/offline.
- `skills list` now reports trust=local|registry, required capabilities, manifest version and inactive asset count. Tests: manifest/index/validation/compatibility/capability, search/inspect/dry-run/install/update/rollback/remove round trip, malformed/oversized/traversal/symlink/hash/oversize/incompatible/unsupported rejection, offline/missing registry with local skill intact.

### Parity backlog — PC-27 / issue #27 (operational dashboard, diagnostics)

- **TUI**: `/sessions`, `/tasks`, `/agents`, `/approvals`, `/usage`, `/capabilities`, `/debug local` commands with explicit pagination (`page/N`, 10 rows per page) and Ctrl+1..5 shortcuts; `/help` lists command discovery. Backend snapshot is read-only and bounded.
- **Web UI** (still optional + secret-protected): static inline page extended with agents, paginated sessions/tasks, usage, approvals, capabilities (disabled features shown explicitly), and a `Show /debug local` panel; no external assets or bundler/runtime. New read-only endpoints: `api/sessions/{page}`, `api/tasks/{page}`, `api/agents/{page}`, `api/usage`, `api/capabilities`, `api/debug/local`; invalid pages 400, writes 405.
- **Diagnostics**: `/debug local` / `api/debug/local` is generated from non-secret metadata only, passed through `Redactor` (token assignments, Bearer, URL userinfo scrubbed), capped at 16 KiB, marked `upload: false`, with an explicit review-before-sharing notice. No upload or hidden-reasoning path.
- **Tests**: `pico-ext` 76 passed (new pagination/capability/debug/HTML tests), `pico-tui` 19 passed (new dashboard pagination, `/debug local`, keyboard shortcuts), `picochili` lib 182 passed (updater/profile/ops/diagnostics + existing).
- **Footprint**: rendered page stays below the 24 KiB inline cap; dashboard rows capped at 500 (10/page); existing `pico-ext`/`pico-tui` crates reused, no new runtime dependency.

### Parity backlog — PC-28 / issue #28 (profiles, safe upgrade, regression gates)

- **Profiles**: umbrella features `minimal` / `standard` (default) / `workstation`; `tui` (`pico-tui`) and `ssh` (`pico-tools/ssh`) are genuinely optional. Runtime `[profile] preset` parses/validates the same names. `doctor` (text + JSON) reports build/runtime profile, target, per-capability enabled/disabled detail, and states the honest limitation that MCP/extensions/channels/browser/voice/A2A remain compiled into the umbrella crate for now. Minimal feature check passes without TUI/SSH.
- **Upgrade**: `picochili update --check|--apply|--rollback` (Telegram/generic `/update [check|apply]` and TUI `/update [check|apply]`: `/update` applies when a newer release exists, `/update check` is read-only). Check only reads `SHA256SUMS` + current hash (no writes); apply refuses unsupported OS/arch before I/O, verifies exact target checksum, stages with preserved permissions, preserves `<name>.previous`, atomically replaces, health-checks `--version`, and rolls back on failure; recovers stale staged/interrupted swaps; HTTPS-only base URL, no privilege escalation/restart handoff automatic.
- **Regression gates**: `scripts/regression-gates.sh` (size budgets x86-64 <= 7 MiB, ARMv7 <= 6 MiB; QEMU idle median+peak <= 6 MiB over >=3 runs; >1 MiB baseline regression fails) with `docs/reports/regression-baseline.json` and `.github/workflows/regression.yml` (minimal x86 size, four-target cross size, separate x86 host artifact smoke, QEMU idle job publishing labelled raw logs).
- **Docs**: new `docs/DISTRIBUTION.md`; stale README/ROADMAP/HARDWARE/compatibility-matrix updated; Cargo workspace license set to MIT to match LICENSE/README (was Apache-2.0). Docs distinguish compiled / emulated / host-live / physical evidence and state idle comparisons do not prove functional parity.
- **Tests**: `picochili` lib 182 passed including update staging/rollback/read-only check/permissions/checksum mismatch, diagnostics redaction, profile preset parsing, doctor capability lines; existing integration suites pass (daemon_e2e 10, e2e 13, etc.). `cargo fmt --all` and clippy `-D warnings` clean for `-p pico-ext -p pico-tui -p picochili`.
- **Footprint**: no release/cross binary was rebuilt here (build instruction forbids `cargo build --release`/cross); minimal feature set omits `ratatui`/`crossterm`/`russh`. CI gates enforce measured byte budgets on future builds; physical-board validation remains pending.
### Parity backlog — PC-03 / issue #3 (typed Telegram command registry)

- `pico-gateway::telegram::command`: typed registry (`COMMANDS`, `CommandSpec`, `CommandHandler`, `CommandCapability`, `CommandFeatures`) with names, aliases, argument usage, compact help, capability gates and lazy `menu_entries`/`help_text`. Added `/start`, `/version`, `/reset`, `/help [topic]`; existing `/status /new /resume /cancel /help` and their parsing preserved. Unknown names are bounded/sanitized; malformed commands get a safe explanation.
- `setMyCommands` menu is built from the registry at daemon startup (`Bot::set_my_commands_list`, `TelegramApi::set_my_commands` takes the list); `pico-wire::telegram::BOT_COMMANDS` remains as the default table and is sync-tested against the registry.
- `/start`, `/help`, `/version`, `/reset` answer without an LLM call and without mutating session history; owner/chat authorization still runs before dispatch (`telegram_service` tests cover unauthorized `/start` and `/cmd@botname`).
- Tests: registry duplicate name/alias rejection, undocumented/unhandled rejection, menu sync, legacy help prefix, bounded malformed commands. Binary/RSS unchanged (static metadata only; no new deps).

### Parity backlog — PC-04 / issue #4 (model, reasoning and usage controls)

- New `picochili::session_controls`: compact per-session state (`data_dir/session-controls.json`, atomic write, capped at 64 LRU entries, corrupt file recovers empty) storing model override, reasoning level and bounded cumulative token/cost counters for the session and current UTC day.
- `/model [list|reset|provider:model]`: accepts only configured providers (main + fallbacks) and validated model ids; invalid input leaves the existing override intact; applies to the next turn via an effective config copy without touching history or other sessions. `/model reset` returns to config defaults.
- `/think [off|low|medium|high|reset]`: OpenAI-compatible providers with `supports_reasoning_effort = true` receive `reasoning_effort` on the request (new optional `ChatRequest.reasoning_effort`); otherwise the reply explicitly says unsupported and keeps the previous setting.
- `/usage [session|today]`: shows provider-reported input/output tokens; missing usage (no reported call) is labelled missing, never zero; cache tokens are labelled missing when the provider does not report them; estimated cost in USD uses optional integer prices (`price_input_micros_per_million` / `price_output_micros_per_million`) and is labelled unavailable when unset.
- Tests: per-session isolation + restart recovery, invalid provider/model preservation, unsupported reasoning, missing-vs-zero usage/day reset, bounded/corrupt state recovery, OpenAI request body `reasoning_effort` only when set, daemon handler wiring. No new crates or runtime dependency.

### Parity backlog — PC-05 / issue #5 (stop, managed queue, steering)

- `/stop` is an alias of `/cancel` in the registry (same cancel handler; existing command preserved). Cancellation still signals the active `CancelToken` and never claims termination while work is running. Whole-tree child cancellation remains PC-10's scope (not merged): the cancel token is passed to the turn runner and checked by tools/subagents that honor it, but owned child processes do not yet get a propagated kill — reported as a dependency stub.
- `pico-gateway::telegram::PromptQueue`: bounded FIFO owner queue (capacity `limits.queue_depth`, ids never reused) with `list|add <text>|edit <id> <text>|rm <id>|clear`. Plain Telegram text and `/queue add` share the queue; the turn worker pops the oldest pending prompt before executing, so edits/removals only touch pending entries and cannot mutate the in-flight prompt. Overflow is rejected with `(depth/capacity pending)` counts. `/queue clear` only clears pending prompts and explicitly says the active turn is not cancelled. Pending prompts are in-memory only: on daemon restart the queue starts empty (documented in the module and `/help` scope).
- `/steer <message>` stores up to 4 bounded messages (2048 bytes each) for the active turn; `pico_agent::run_turn` drains them at the next safe loop boundary before the next model call and appends them as extra user messages (original prompt/history preserved, persisted once with the turn outcome, capped at 4 per turn). Steering is plain conversation input and cannot grant tool permissions; approvals/write gates are unchanged. Chat channels other than Telegram return a safe "only available on Telegram" explanation.
- Tests: queue FIFO/edit-in-flight/overflow/clear-id-monotonicity, daemon queue + steer bounds and session capture, steering injection at the next boundary without replacing prior input, existing cancel/stop coverage, queue-full reply count. No polling thread per request; no new dependencies.

### Parity backlog — PC-08 / issue #13 (sessions, rename, retry, undo, compact entry point)

- `picochili::sessions`: streaming metadata-only paged listing (`paged_sessions`, 5 per page, max 256 tracked sessions, no message payloads retained), paged keyword search through the existing store index, streaming early-cancel existence check, persisted display-name sidecar (`data_dir/session-names.json`, 256-entry cap, unique names, safe charset) and alias resolution.
- `/sessions [page|search <text> [cursor]]` lists metadata or searches bounded snippets; `/rename [name]` sets/shows the display alias; `/resume <id|name>` now rejects missing sessions and resolves display aliases; `/retry` reuses the last non-steering user prompt with the read-only config (writes denied, web/terminal/subagent/browser/orchestra/MCP/hooks disabled) and prefixes the reply to state side-effecting tools were disabled; `/undo` appends an append-only Note `undone_turn` marker (history records are retained/reversible, `read_history` ignores marked turns, reply states external actions are NOT reverted); `/compact` reports the PC-21 dependency is disabled in this build and leaves history unchanged.
- Existing `/new`, `/reset` and session switch keep their current-session captures for queued/in-flight turns (no silent reroute). Tests: paged list/search/existence after reopen, alias persistence/uniqueness, append-only undo selection, daemon handler list/rename/resume-by-alias/missing-session/retry/undo/compact messages; e2e `/resume` now asserts missing sessions are rejected. Footprint: streaming metadata, existing indexes, no new crate or runtime dependency.

### Parity backlog — PC-06 / issue #6 (Telegram inline approvals and clarifications)

- `pico-wire::telegram::Bot`: `send_message_with_keyboard` (InlineKeyboardMarkup), `answer_callback_query`, `edit_message_text`, `inline_keyboard_markup`.
- `pico-gateway::telegram`: `callback_query` updates validated (owner, private chat, size, 64-byte callback data), dispatched to `TelegramHandler::on_callback`, always acknowledged; malformed payloads route to `on_callback_error` with an alert and no raw data echoed. `PendingCallbacks` is a bounded (128) TTL (300 s) one-shot map bound to owner + chat + session + action digest; callback ids are 16-hex hashes and never expose nonces.
- `picochili::approvals`: `ApprovalBroker` emits keyboard notices delivered immediately through a bounded notifier channel (text-outbox fallback), resolves approve/deny callbacks with one-shot/digest/session checks, and `ClarificationBroker` adds bounded TTL clarification questions with inline choice callbacks plus typed-text fallback wired into the Telegram handler. Safe formatting helpers escape HTML/MarkdownV2 and keep plain-text UTF-16 chunking for model output.
- Tests: callback parser/registry, gateway callback dispatch/ack/edit/dedupe/unauthorized/oversized, broker one-shot/deny/replay/wrong owner-chat-session/expiry, clarification callback/typed/expiry, mock Bot API inline-keyboard approval round trip + replay alert. Real Bot API not exercised.

### Parity backlog — PC-07 / issue #12 (Telegram media and `/voice`)

- **Inbound media**: `pico-gateway::telegram` now extracts owner photos (largest size) and documents with captions and bounded reply-to context (`MAX_MEDIA_DOWNLOAD_BYTES = 5 MiB`, executable/script document types refused explicitly, malformed paths/oversize/unauthorized rejected before `getFile`). Downloads land in the content-addressed `AttachmentStore` (quota 32 entries / 32 MiB, 7-day retention prune, 0600) and documents get a confined `workspace/inbox/<id16>-<name>` copy for tools such as `document_read` (secret-looking names normalized; symlinked inbox refused).
- **Vision routing**: photos are sent as OpenAI/Anthropic/Gemini multimodal parts when `provider_supports_vision()` is true (`[provider] supports_vision`, otherwise conservative model-name heuristic). Non-vision models get an explicit message that the image was stored but not forwarded (no silent loss).
- **Outbound**: `TelegramMedia::send_photo` / `send_document` (multipart, 5 MiB cap) and `/send <workspace-relative path>` through `Workspace::read_bounded_bytes` (traversal, secret paths, device paths, symlinks and oversized files refused). `sendVoice` support is preserved. `download_file_to` streams to a 0600 destination in bounded chunks, refuses 3xx redirects and removes partial files on failure/cap.
- **`/voice on|off|auto`**: parsed in `pico-gateway` (`Command::Voice`), persisted per session in `data_dir/telegram-voice-prefs.json` (0600, 64-session cap, corrupt/missing -> `auto`), applied to text, media and voice-originated turns. TTS failure falls back to the text reply; STT failure replies with an explicit error.
- **Tests**: gateway media extraction/refusal/unauthorized/path validation; attachment store quota+retention, inbox confinement/symlink refusal; voice prefs persistence/0600; daemon e2e with local fake Telegram/OpenAI endpoints for vision photo+caption, non-vision explicit refusal, document -> `document_read`, `/send` success + traversal/secret/symlink refusals, `/voice` persistence across restart, TTS-failure text fallback, and streaming download caps/redirects/temp cleanup.
- **Authorized channel smoke (documented, not run live)**: on a host with a real bot token, send the bot a photo with a caption (vision model configured), a `.txt` document (expect a reply using `document_read`), `/send <file>` from the workspace, and `/voice on` then `/voice` after restarting the daemon; confirm no token appears in logs. Real Bot API/media endpoints were not exercised in this environment.
- **Footprint**: no new crate dependencies, no local media/encoder/inference runtime, `#![forbid(unsafe_code)]` preserved. Bounded state: 128 pending callbacks/caps, 64 sessions voice prefs, 32 attachments / 32 MiB / 7-day retention, 5 MiB media transfer cap; gateway service currently buffers the bounded transfer (streaming-to-disk helper exists on the real transport). Release binary size not re-measured (release builds intentionally not run).
