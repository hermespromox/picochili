# Reference test VM (95 MiB RAM) live validation — 2026-12-21

Target: reference test VM (95 MiB RAM), 1 vCPU, configured 95 MiB, **MemTotal 60,988 kB (~59.6 MiB)**,
MemAvailable ~12–18 MiB, no swap/zram, Debian 12 / kernel 6.1.0-50-cloud-amd64,
cgroup v2 unified (`memory` controller active), /dev/vda1 469 MiB (42 MiB free),
no Python. Agent runs as uid 1000 `picohermes`; all workloads in a fresh cgroup v2
with `memory.max=33554432`, `memory.swap.max=0`.

Mocks (OpenAI-compatible SSE, Telegram Bot API, host-monitoring API) run on the
x86_64 build host (ports 8650/8651/8652) behind a proper CA + leaf certificate.
Test driver: `vm_e2e.py` (on the build host), raw report:
`docs/reports/low-memory-vm-e2e.md`.

## Resource results (cgroup 32 MiB, 0 OOM everywhere)

| Workload | Gate | Measured |
|---|---|---|
| `run --prompt` one-shot (TLS + SSE + store) | peak ≤ 32 MiB | **3,887,104 bytes** (~3.71 MiB), exit 0 |
| `run --prompt` one-shot (repeat) | peak ≤ 32 MiB | 3,665,920 bytes (~3.5 MiB) |
| daemon idle 5 min (Telegram poll + 30 s host-monitoring API probe) | RSS ≤ 10 MiB | **rss_max 2,928 KiB** (~2.86 MiB) |
| daemon idle 5 min | cgroup peak ≤ 32 MiB | **4,022,272 bytes** (~3.84 MiB) |
| whole-device headroom during idle | MemAvailable min ≥ 8 MiB | **12,092 kB** (~11.8 MiB min) |
| daemon SIGTERM (direct to daemon) | clean exit | exit in **5 s**, `running=false`, `telegram_polling=false`, 0 leftover pids, peak 3,842,048 |
| binary | — | 2,769,480 bytes (after trailing-usage fix) |

## Functional results — 19/20 PASS

Passed: one-shot answer; `sessions list`; telegram polling; owner message →
model reply; unauthorized sender (`from_id=999`) → no model call, no reply;
write approval (prompt with nonce, file absent before `/approve`, file written
after, content verified); `/deny` → no file; `/status`, `/help`, `/new`;
provider HTTP 500 → 3 attempts (2 retries) + bounded error reply, `/status`
still served; host-monitoring API 503 via `api_fail` flag → `PICOHERMES OPENED
incident=inc:test:api:… host=test alias=lab check=api severity=warning` with
`opened_at/detected_at/last_success_at/failed_checks` and **0 model calls**
during the outage; flag cleared → `RESOLVED` alert with `resolved_at`,
monitor back to `Healthy`; durable artifacts present.

The single FAIL was a **harness defect**, not the agent: the stop script sent
SIGTERM to every pid in the cgroup including the `runuser` wrapper, which
SIGKILLs its child before the daemon can write terminal status. Verified
separately by signalling the `picohermes` pid directly (row above).

## Crash / reboot findings

- Earlier attempt to reboot with `sudo reboot` died with `Failed to connect to
  bus` (logind/dbus unavailable in the guest); the VM then became unreachable.
  Operator-side VM start reported `already running`: the guest kernel had
  **panicked** (`Out of memory and no killable processes... Kernel panic - not
  syncing: System is deadlocked on memory`) after repeated OOM kills of `sshd`
  (uid 1000) during earlier binary copies staged in `/tmp` (tmpfs). VM reset recovered it. Serial log kept at
  `/var/log/picohermes-serial-panic-1797859076.log`.
- After the crash, durable state survived on disk: session records,
  `monitor-lab.json`, `outbox.jsonl`, `scheduler-state.json`,
  `telegram-state.json`, workspace `note.txt` (19 bytes).
- `telegram-state.json` keeps `offset` + `seen` update IDs: after reboot the mock
  replayed updates 1001+ and the daemon correctly ignored them (dedupe across
  restart), which is why the first automated run failed until the harness also
  reset that file.
- `status.json` keeps `"running": true` after a crash (no process to update it);
  `picohermes status` derives effective liveness from the pid (`stale_pid`).

## Not covered here

Real OpenAI-compatible endpoint, real Telegram bot, real host-monitoring API endpoint,
7-day soak (Q07), 64 MiB repeat (Q08), 1 GiB history on a separate disk,
physical board. This is a single reference test VM, not a hardware support claim.