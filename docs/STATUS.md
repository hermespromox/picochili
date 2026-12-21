# Status

_Last update: 2026-12-21 (spec rev 0.1). Host/container measurements only — no 95 MiB
reference VM, no physical board, no 7-day soak. Nothing below is a hardware claim._

| Area | State |
|---|---|
| P0.1 pinned upstream refs | **DONE** — Nous `4d7a63f2cf6ccba9cb480e1274bfb8dc1fad29f8`, Lumio `9a145877cacfde43efa07115536b71c51344de75` (`docs/pinned-references.md`, `docs/compatibility-matrix.md`) |
| P0.2 golden fixtures | **DONE** — 9 sanitized fixtures (`fixtures/golden/`), replay via `xtask replay` and `scripts/q02-smoke.sh` |
| P0.3 95 MiB VM image | blocked — needs target infrastructure |
| P0.4 baselines + negative control | **negative control DONE** (`xtask negative-control`): cgroup v2, 32 MiB limit, child OOM-killed (signal 9, `oom_kill=1`, `memory.peak=33554432`). Empty-OS/guest baselines not run |
| P1.1 CLI + doctor + one-shot | **DONE** — `run --prompt` works end-to-end against a mock OpenAI TLS server (e2e test) |
| P1.2 bounded HTTPS + SSE | **DONE** — `pico-wire` HttpClient + SSE decoder + OpenAI adapter + Telegram + Proxmox; rejected certs/hostname mismatch, oversized head/line/response, early EOF covered |
| P1.3 DNS/TLS/cancel loops | partial — cancel + reconnect covered in unit/integration tests; no live-endpoint smoke, no incorrect-clock/expired-roots test, no connection pool (Connection: close) |
| P1.4 size vs speed profiles | release (`opt-level=z`, LTO, panic=abort, strip) binary **2,724,040 bytes**; `release-fast` profile defined but not benchmarked |
| P2 sessions/context | **DONE (host)** — segmented JSONL store, recovery, index rebuild, search, summaries, bounded context with omission notice, MEMORY.md/USER.md, skills; 1 GiB fixture not tested |
| P3 agent loop + tools | **DONE (host)** — turn runner (retries/cancel/rounds/calls/repeat), 6 workspace tools, policy intersection, approvals; model-agnostic, one provider endpoint only |
| P4 memory/skills/migration | **DONE (host)** — revision-checked memory, SkillStore propose/approve/rollback, `import-hermes` dry-run/apply/rollback |
| P5 Telegram/scheduler/outbox | **DONE (host logic)** — long poll service with dedupe/owner filter, durable outbox with retry, interval+UTC scheduler, missed-run cap, spend cap; tested with in-memory fakes, not a live bot |
| P6 Proxmox supervision | **logic DONE, live probe not run** — classification, incident engine (open 3, resolve 2), templated model-free alerts, degraded mode; one real read-only probe against a host is still required by the spec |
| P7 qualification | **preview only** — release binary + docs; no VM/board matrix, no soak, no signed release |

## Memory (reference-host, host container — 4 vCPU, 32 GiB host)

Measured with `xtask mem` against local mock OpenAI + Telegram TLS servers, fresh
cgroup v2 per run (`memory.max=33554432`, `memory.swap.max=0`):

- `run --prompt "hello"` one-shot: cgroup peak **1,388,544 bytes** (~1.32 MiB), exit 0, OOM 0
- `daemon` idle (20 s): VmRSS median **4,792 KiB** (~4.7 MiB), max 4,792 KiB; cgroup peak **1,437,696 bytes** (~1.37 MiB); 0 OOM; graceful SIGTERM
- binary release size **2,724,040 bytes**

Details and raw JSON: `docs/reports/memory-ct124.md`. (RSS includes shared file-backed
pages; cgroup charge counts anon + per-cgroup cache, hence the gap.)

## Strict Rust / TLS provider

**OPEN.** Default build uses `ring` (native C/assembly, rustls 0.23). Opt-in
`--no-default-features --features rustcrypto` uses `rustls-rustcrypto 0.1.0-pre.0`
(pure Rust, pre-release, unaudited, ~7× slower in the local debug loop). Verification is
never disabled. See `docs/decisions/0001-tls-provider.md` and `docs/reports/p1-tls.md`.

## Not done / known gaps

- 95 MiB reference VM, physical board, 5-minute idle window, 7-day soak (Q07), 64 MiB repeat (Q08)
- Live Telegram bot test, real OpenAI-compatible endpoint smoke, second provider endpoint
- One real read-only Proxmox probe (P6 exit) and live incident story on a host/simulator
- Summaries wired in `run` (deterministic, persisted, reused), host thresholds wired in daemon monitor, Telegram `/approve`/`/deny` write approvals wired (`--approve-writes` for one-shot CLI), outbox timeline coalescing
- Tool result replay in replayed context depends on what `picohermes run` stores (tool-role messages are persisted; local windows replay them) — no vector search; no SSH actions/MCP (out of v1)
