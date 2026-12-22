# PicoChili reference test VM live e2e report

- **PASS** — one-shot run answer — events oom_kill 0
- **PASS** — one-shot cgroup peak < 32MiB, 0 OOM — peak=3887104
- **PASS** — sessions list contains e2e-run — e2e-run	turns=2	last=2026-12-21T13:25:28Z
telegram	turns=3	last=2026-12-21T13:06:38Z
telegram-1797858415-3952	turns=1	la
- **PASS** — idle daemon RSS <= 10240 KiB — rss_max=2928 kB
- **PASS** — idle daemon cgroup peak <= 32MiB — peak=4022272
- **PASS** — MemAvailable min >= 8192 kB — min=12092 kB
- **PASS** — daemon up, telegram polling — cgroup=/sys/fs/cgroup/pico-func procs=7366 7367 
MemAvailable: 16748 kB
- **PASS** — owner message gets model reply — Mock build-host answer: hello e2e
- **PASS** — unauthorized sender -> no model call, no reply — delta=0
- **PASS** — write approval: prompt nonce, not written before, written after /approve — nonce=afe8c90f.. file='approved e2e content'
- **PASS** — /deny refuses write, file absent — approval 7fb3ed7cfab8bd13b57ff807eea682e40d83dd0510d9227fc054aba748ffeeb7 denied
- **PASS** — command /status — PicoChili state=running model_turns=enabled telegram=configured hosts=lab active_turn=false queued=
- **PASS** — command /help — PicoChili commands: /status /cancel /new /resume [id] /help
- **PASS** — command /new — new session: telegram-1797859859-7367
- **PASS** — provider 500 -> bounded error reply (3 attempts) — attempts=3 reply=model transient error after 3 attempt(s) (2 retries): HTTP 5
- **PASS** — /status still served after provider error — PicoChili state=running model_turns=enabled telegram=configured hosts=lab activ
- **PASS** — Host-monitoring API outage -> OPENED alert with timestamps, 0 model calls — delta=0 - 1797859950: PICOCHILI OPENED incident=inc:test:api:1797859950 host=test alias=lab check=api severity=warning | opened_at=1797859950 detected_at=1797859950 la
- **PASS** — recovery -> RESOLVED alert, monitor Healthy — - 1797860010: PICOCHILI RESOLVED incident=inc:test:api:1797859950 host=test alias=lab check=api severity=warning | opened_at=1797859950 detected_at=1797859950 
- **FAIL** — daemon SIGTERM clean, cgroup peak <= 32MiB, 0 OOM, no leftover procs — peak=4153344
- **PASS** — durable session/monitor/status/workspace artifacts present — memories monitor-lab.json outbox.jsonl scheduler-state.json sessions status.json telegram-state.json approved e2e content
## Re-run on the v11 binary (2026-12-22)

Binary: 3,955,328 bytes, built through the project `Dockerfile` (Rust 1.100.1
toolchain on a Debian bookworm base, max GLIBC symbol 2.34) so the artifact runs on
older distros; the host-native build required GLIBC 2.39 and was not deployable on
the Debian 12 test VM.

Suite: **20 passed, 0 failed**.

- one-shot cgroup peak: 4,468,736 bytes, 0 OOM
- idle daemon: RSS max 2,308 KiB, cgroup peak 4,792,320 bytes
- MemAvailable min during run: 13,872 kB
- clean SIGTERM: leftover none, cgroup peak 5,320,704 bytes, 0 OOM
- approval `/approve` + `/deny`, `/status` `/help` `/new`, provider 500 bounded
  retries (3 attempts), incident OPENED/RESOLVED with 0 model calls, durable state
  and workspace files all PASS

Test-harness fix: the cgroup wait loop used `test -s cgroup.procs`, which is always
false for that virtual file (size 0), so the stop script checked leftovers
immediately. It now waits for `cgroup.procs` content to become empty; the daemon
itself shuts down cleanly in ~5-7 s.

## Re-run on the v12/v13 binary (2026-12-22)

Binary: 4,212,680 bytes, built through the project `Dockerfile` (max GLIBC 2.34);
release build with `ring` TLS default and `russh` SSH compiled in.

Suite: **20 passed, 0 failed**.

- one-shot cgroup peak: 2,953,216 bytes, 0 OOM
- idle daemon: RSS max 2,472 KiB, cgroup peak 4,943,872 bytes
- MemAvailable min during run: 12,464 kB
- clean SIGTERM: cgroup peak 5,312,512 bytes, 0 OOM, leftover none

## Re-run on the v14 binary (2026-12-22)

Binary: 5,442,008 bytes, built through the project `Dockerfile` (max GLIBC 2.34);
ring TLS + native `russh` SSH linked in (`[tools.ssh]` available behind owner
approval).

Suite: **20 passed, 0 failed**.

- one-shot cgroup peak: 4,153,344 bytes, 0 OOM
- idle daemon: RSS max 2,240 KiB, cgroup peak 5,496,832 bytes
- MemAvailable min during run: 12,348 kB
- clean SIGTERM: cgroup peak 5,971,968 bytes, 0 OOM, leftover none

## Re-run on the v15 binary (2026-12-22)

Binary: 5,530,296 bytes, Docker build (max GLIBC 2.34); v15 user-experience
features included (web UI tools/approvals, TUI commands, Codex PKCE auth,
auto-refresh semantic memory, setup wizard).

Suite: **20 passed, 0 failed**.

- one-shot cgroup peak: 2,793,472 bytes, 0 OOM
- idle daemon: RSS max 2,320 KiB, cgroup peak 5,287,936 bytes
- MemAvailable min during run: 14,688 kB
- clean SIGTERM: cgroup peak 6,709,248 bytes, 0 OOM, leftover none

## Re-run on the v16 binary (2026-12-22)

Binary: 5,649,544 bytes, Docker build (max GLIBC 2.34); v16 features included
(browser automation scripts, persistent task store + daemon recovery,
multi-agent orchestration, document reading).

Suite: **20 passed, 0 failed**.

- one-shot cgroup peak: 2,891,776 bytes, 0 OOM
- idle daemon: RSS max 2,008 KiB, cgroup peak 5,615,616 bytes
- MemAvailable min during run: 12,312 kB
- clean SIGTERM: cgroup peak 6,844,416 bytes, 0 OOM, leftover none

## v17 binary attempt (2026-12-22) — incomplete

Deployed the v17 Docker-built binary (5,751,256 bytes, sha256
`be27fbf8eb1115fff74ecaaf6ff504b165ef79389fb9bc4803c383f7da345ac9`) to the
reference VM. The suite completed 3 checks (one-shot answer OK, one-shot cgroup
peak 4,628,480 bytes 0 OOM, sessions list OK) and then the VM stopped answering
SSH (ping OK, banner timeout) — consistent with a guest out-of-memory panic on
the ~60 MiB guest. No v17 check failed; the run is simply incomplete. A reset
from the VM host and a fresh run are required; the last full green run is the
v16 one above.

### v17 re-run (2026-12-22, after the guest recovered)

The reference VM answered SSH again without a host-side reset (uptime unchanged);
the earlier stall was transient memory pressure on the ~60 MiB guest. Fresh suite
on the same v17 Docker binary (5,751,256 bytes, sha256 `be27fbf8…`):
**20 passed, 0 failed**.

- one-shot cgroup peak: 4,452,352 bytes, 0 OOM
- idle daemon: RSS max 2,552 KiB, cgroup peak 5,955,584 bytes
- MemAvailable min during run: 11,568 kB
- clean SIGTERM: cgroup peak 6,692,864 bytes, 0 OOM, leftover none

### v17b final binary (2026-12-22, Bedrock provider + OpenClaw import merged)

Docker-built binary 5,846,624 bytes, sha256
`61e3a5b201ba8fd87a9dc3aa3074b7872509fa80549d3e367e3eae9bb33ad97c`.
Suite: **20 passed, 0 failed**.

- one-shot cgroup peak: 4,435,968 bytes, 0 OOM
- idle daemon: RSS max 2,604 KiB, cgroup peak 5,668,864 bytes
- MemAvailable min during run: 12,236 kB
- clean SIGTERM: cgroup peak 6,656,000 bytes, 0 OOM, leftover none

### v18 PicoChili 0.2.0 binary (2026-12-22)

Docker-built binary 5,903,800 bytes, sha256
`e27c882bac88b31094c4dbfc338977e35fb66533985682f2f4ba90bda3791437`, deployed as
`/usr/local/bin/picochili` (`picochili 0.2.0`). Suite: **20 passed, 0 failed**.

- one-shot cgroup peak: 5,521,408 bytes, 0 OOM
- idle daemon: RSS max 3,000 KiB, cgroup peak 5,750,784 bytes
- MemAvailable min during run: 12,920 kB
- clean SIGTERM: cgroup peak 6,397,952 bytes, 0 OOM, leftover none

Two harness-only issues were fixed during the run (not product bugs): the mock
Telegram state file could be read while truncated, and two assertions still
matched the old `PicoHermes state=running` banner string; both were updated in
the lab harness.
