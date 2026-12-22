# PicoHermes | Engineering specification

> Reference spec, kept for history.

**Revision 0.1 · 20 December 2026 · Proposed v1 release contract**

Build a single-user Rust agent that runs continuously on a Linux device with **100,000,000 bytes of physical RAM**. The first deployment monitors a separate host over an optional host-monitoring extension (HTTP API probe, disabled by default), answers questions over Telegram, remembers decisions and reuses procedures. It must keep monitoring when the model, WAN or monitored host becomes unavailable.

The principal engineering risk is memory at peak load. Prove a complete HTTPS round trip under a hard limit before investing in broad compatibility. All numbers below are design requirements or experiments. No PicoHermes benchmark has been run.

## 1. Product contract

### First acceptance story

At 02:00 the host stops responding during a GPU training run. The independent monitor sees three consecutive failed checks. It opens one incident, saves observations locally and queues one alert. If Telegram works, the owner receives the host alias, timestamps, last successful check and failed checks. If the model is down, the alert still works. If the WAN is down, the incident survives a reboot.

When the owner asks “What happened?”, the agent retrieves the relevant observations. It distinguishes a failed API from an unreachable host and marks the cause unknown unless supported by evidence. After two successful checks it closes the incident. The owner can approve saving a diagnostic procedure for next time. No power operation occurs in this story.

### Release boundaries

| Capability | Required by v1 | Separate follow-up |
|---|---|---|
| Interaction | CLI, one private Telegram owner, cancel/status, resumable sessions | Discord, multi-tenant routing, dashboard |
| Agent | Text streaming, tool calls, retry limits, remote OpenAI-compatible endpoint, second tested endpoint | Native protocols for other providers, multimodal |
| Persistence | Markdown memory, searchable history, summaries, reusable skills, scheduled checks | Vector search, full Hermes database migration |
| Operations | Read-only host-monitoring API checks, deterministic alerts, local diagnostics | Controlled SSH actions, remote MCP, delegated agents |
| Platform | Linux x86_64 reference VM and one named physical target | Other ARM64 and RISC-V boards validated separately |
| Excluded locally | Model weights, browser, Python, Node.js, arbitrary shell, embedded compiler | Evaluate remote workers independently |

Treat v1 as a compatible subset. Publish support per format, command and behavior. Never write into a live Hermes home. Do not promise complete upstream plugin or CLI compatibility.

### Rust definition

All shipped agent logic and bundled application dependencies must be Rust. No embedded Python, Node, SQLite C engine, OpenSSL, native crypto backend or external helper executable in the strict build. The kernel, firmware, platform ABI, system libc and compiler runtime are outside this boundary. Host-side build and test tools are outside the device. Emit a per-target dependency and linked-object inventory. Document any assembly or native exceptions explicitly. An exception disqualifies a strict claim until resolved.

**Phase 1 decision point.** Validate a maintained Rust TLS provider against the actual endpoints and CPU. Require peer and hostname verification, trusted roots, correct clock handling and independent security review. If the only acceptable backend uses native code, publish the blocker and keep the strict build experimental. A separately labeled native-backend build may support development. Never disable verification to pass a gate.

## 2. Resource contract

Use decimal MB for the whole board and binary KiB/MiB for software limits. A 96 MiB guest exceeds 100 MB. Use **95 MiB** (99,614,720 bytes) in the reference VM. Disable swap and zram. Count firmware reservations on hardware. Record installed RAM, Linux MemTotal, kernel config, services, storage medium and network adapter.

| Measurement | Release gate | Optimization goal |
|---|---|---|
| Whole device | Boot and complete the workload with 95 MiB guest RAM, no OOM or forced restart | Repeat at 64 MiB |
| Agent cgroup including descendants, sockets and charged cache | memory.max = 33,554,432 bytes, memory.swap.max = 0, peak ≤32 MiB, zero OOM events | Peak ≤16 MiB |
| Process idle RSS | ≤10 MiB after 5 minutes with Telegram polling and checks enabled | ≤5 MiB |
| Whole-device headroom | Sample MemAvailable every second, minimum ≥8 MiB after boot during standard workload | ≥16 MiB |
| Liveness | 30 s checks, p99 start lateness ≤2 s, no gap >40 s during normal operation | p99 ≤500 ms |
| Storage | 64 MiB default writable data budget, 4 MiB reserved for essentials | Publish bytes written per day |

Use persistent block storage. A RAM-backed data directory invalidates the reference result. Test storage exhaustion separately. Give the 1 GiB history fixture its own larger disk quota. Preserve the same RAM limits. Record cgroup pressure and reclaim events alongside latency so repeated cache eviction cannot hide a stall.

### Initial hard limits

| Resource | Default | Overflow behavior |
|---|---:|---|
| Active LLM turns / simultaneous tools | 1 / 1 | Queue other user requests |
| Queued user turns | 16 on disk | Return busy, continue health checks |
| Tool rounds / total tool calls per turn | 8 / 16 | Finish with a limit explanation |
| User input / tool arguments | 16 KiB / 16 KiB per call | Reject before dispatch |
| Tool output exposed to model | 16 KiB per result | Mark truncation, preserve metadata |
| Serialized request / decoded response | 256 KiB / 512 KiB | Compact before send or abort response |
| Stream line / assembled event | 32 KiB / 64 KiB | Abort malformed or oversized stream |
| Active skill body / catalog excerpt | 32 KiB / 8 KiB | Page catalog, reject oversized body |
| Network connect / stream idle / entire turn | 5 s / 30 s / 180 s | Cancel and persist terminal status |
| Live network operations | 3 | Reserve capacity for monitoring and control |

These are upper bounds, never allocation hints. Count bytes after decoding. Disable automatic decompression initially. Bound HTTP headers, JSON depth, pending fragments, DNS tasks, log queues and retries. Avoid unbounded channels, whole-history clones and large retained Vec capacities.

## 3. Architecture and ownership

Start a fresh Cargo workspace. Use upstream Hermes as the behavioral reference and the Lumio port as a comparison. Import a module only after checking license, attribution, dependency cost and fixture compatibility. Do not start by compiling the complete upstream CLI.

| Component | Owner | Responsibility |
|---|---|---|
| pico-core | Runtime | Typed events, state transitions, budgets, cancellation, clock |
| pico-store | Storage | Durable records, indexes, quotas, recovery, migration |
| pico-wire | Networking | TLS, bounded HTTP, streaming codecs, provider adapters |
| pico-agent | Runtime | Context planning, model loop, tool/result pairing |
| pico-tools | Integrations | Schemas, permissions, file access, host-monitoring probes |
| pico-gateway | Integrations | Telegram, scheduler, incident and delivery queues |
| picohermes | Platform | CLI, configuration, lifecycle, diagnostics |
| xtask and fixtures | QA | Host-only replay, fault injection, VM and memory reports |

Use one process, one current-thread async runtime and a bounded storage worker for blocking I/O. Limit blocking thread creation explicitly. Measure stack usage on the smallest CPU. Use a single state writer. Never hold a storage lock across a network await. Timers, cancellation and probes must progress while a model request is suspended. Give critical events priority with fairness for queued turns. Use monotonic time for deadlines and UTC for persisted schedules.

Candidate stack: Tokio with selected features, Hyper HTTP/1.1, rustls with an explicitly installed provider, serde with typed structures, TOML configuration and append-only files. Pin Cargo.lock and the Rust toolchain. Evaluate alternatives against the same workload. Build each feature combination in isolation to detect accidental Cargo feature unification.

### Turn protocol

1. Authenticate origin, assign a turn ID, check admission and durably record input.
2. Select context under byte and model token budgets. Attach only tools allowed for this origin.
3. Stream a model response. Distinguish text, tool fragments, provider errors, usage and completion. A dropped stream is incomplete.
4. Assemble tool calls by index and stable ID. Require successful completion, unique IDs, valid arguments and authorization. Never execute partial JSON.
5. Persist intent, execute in provider order, persist each result and associate it with the original call ID. Supply one result for every accepted call, including denials.
6. Continue within remaining budgets or commit a final answer. Persist terminal state before acknowledging completion. On cancellation drop network work and prohibit new dispatch.

Each turn ends exactly once as completed, cancelled, failed, budget_exhausted or interrupted. Recovery must surface uncertain external outcomes. Never blindly replay a side effect. A transport retry can incur a second provider charge. Permit at most two retries before any visible output or tool dispatch for eligible transient failures, with jitter and Retry-After bounded by the turn deadline. No automatic retry on authentication errors or malformed data.

## 4. Phase-by-phase delivery

Each phase ends with a tagged commit, a runnable demo, an automated regression suite and a short report containing failures and measured deltas. Keep all earlier gates green. A mocked endpoint establishes reproducibility. Only a separate real endpoint test establishes interoperability.

### Phase 0 — Freeze the reference and build the test lab

**Lead:** QA + platform. **Dependency:** none.

- P0.1 Pin exact commits of NousResearch/hermes-agent and Lumio-Research/hermes-agent-rs. Record licenses, tool schemas, memory paths and provider behavior. Choose the physical board, architecture, toolchain, storage and network before promising support.
- P0.2 Create sanitized golden fixtures for a text turn, two tool calls, denied tool, cancellation, resume, memory correction, skill lookup, scheduled check and outage. Record expected event order and side effects. Compare semantics independently of model wording.
- P0.3 Build a minimal Linux image with persistent disk, network, CA roots, time synchronization, cgroup v2 and serial logs. Run the mock provider and metrics collector outside the guest. Place the agent in its cgroup before exec.
- P0.4 Establish empty-OS, empty-Rust-process and optional upstream-port baselines. Capture cold boot, warm idle, peak, pressure and binary size separately.

**Exit:** A clean checkout boots the 95 MiB image three times. The harness detects an intentional memory-limit failure in a disposable test process, rejects missing metrics and preserves raw logs. Commit the actual board decision and compatibility matrix.

### Phase 1 — Prove the smallest useful vertical slice

**Lead:** networking + runtime. **Dependency:** P0.

- P1.1 Implement version, doctor and a one-shot CLI text request. Load secrets from restrictive files. Keep tokens out of process arguments, URLs in logs, traces and diagnostics.
- P1.2 Implement bounded HTTPS and server-sent events. Test fragmented UTF-8, CRLF, multiple data lines, split JSON, keepalives, early EOF and invalid certificates. Inspect resolved features and native linkage on both targets.
- P1.3 Run repeated DNS, connect, handshake, first-token, cancel and reconnect sequences. Set connection-pool and idle limits. Test an incorrect system clock and expired root bundle.
- P1.4 Compare release profiles optimized for size and speed. Publish peak memory and latency for each. Keep the smaller binary only if it meets latency and memory requirements.

**Exit:** 100 consecutive mock TLS turns, one real endpoint smoke test with synthetic text, all certificate rejection fixtures and one clean cancellation. Target ≤20 MiB cgroup peak for this slice to leave integration room. Resolve any excess before adding features. Record the strict Rust decision and any release blocker.

### Phase 2 — Durable sessions and bounded context

**Lead:** storage. **Dependency:** P0, integrate after P1.

- P2.1 Store sessions in versioned, segmented JSONL. Include sequence, session, turn, kind, timestamp, payload and checksum. Cap record size at 64 KiB including serialization. Split larger messages into ordered chunks with a final commit record. Use fixed-width offset indexes and rebuild them by streaming.
- P2.2 Enforce one writer and restrictive permissions. Sync transaction boundaries before acknowledging durable operations. Replace snapshots using same-filesystem temporary files, sync, rename and directory sync. Recover torn tails. Quarantine interior corruption and report it without deleting the original.
- P2.3 Implement reverse selection of recent complete turns, paged keyword search, snippets and cancellation. Start with a bounded scan yielding between blocks. Add an on-disk index only if measurements justify the write cost.
- P2.4 Assemble stable identity, tool schemas, approved memory, relevant skills, summary and recent complete turns. Preserve the current request and matching tool pairs. Reserve output tokens. Use provider-specific token counting or a validated conservative bound. Serialized byte limits apply independently. Reject an oversized mandatory prefix visibly.
- P2.5 Stream JSON into a capped disk spool when Content-Length is required. Delete abandoned spools on recovery. Generate summaries only for completed older turns. Persist source ranges and summary version. If summarization fails, use a smaller complete window and announce omitted context.

**Exit:** Resume after forced termination at every commit boundary. Compare 1 MiB and 1 GiB histories with the same active window. Require identical selected recent events, ≤2 MiB growth in peak anonymous memory and the global cgroup limit. Verify corrupted indexes rebuild, disk-full errors preserve committed state, and secrets stay out of fixtures.

### Phase 3 — Agent loop and policy-controlled tools

**Lead:** runtime + integrations. **Dependency:** P1–P2.

- P3.1 Implement provider-neutral text, tool delta, completion and usage events. Support OpenAI-compatible Chat Completions first. Test a second endpoint with recorded differences in tool schemas, reasoning fields and stream termination.
- P3.2 Implement the turn protocol above with a deterministic fake clock. Persist call IDs and stable argument digests. Detect repeated identical calls with identical results and stop after three consecutive repetitions.
- P3.3 Register read_file, list_dir, session_search and status first. Add write_file and patch_file only within the configured workspace, with preimage checks and local approval. Enforce directory-relative access with symlink-safe resolution. Deny secrets, devices, special files and paths outside the workspace.
- P3.4 Define policy per origin and tool. The effective permissions are the intersection of operator policy, origin and active task. Treat model output, logs, remote files and skill text as untrusted. No permission grants from prompts. Bind approvals to operation, arguments, owner, expiry and nonce.

**Exit:** Replay single and multiple tool calls, fragmented arguments, duplicate IDs, wrong result order, denied paths, cancellation during a tool and recovery after an intent without a result. Demonstrate that a log containing instructions cannot write a file. One live tool round trip per supported endpoint.

### Phase 4 — Hermes memory, skills and migration

**Lead:** storage + runtime. **Dependency:** P2–P3.

- P4.1 Implement MEMORY.md and USER.md with separate scopes, explicit add/replace/remove, revision checks and atomic writes. Limit each to 8 KiB by default. Require confirmation for durable model-proposed edits. Never silently truncate a correction.
- P4.2 Discover SKILL.md files via a disk catalog. Load names and short descriptions in pages, read bodies on demand and resolve references below the skill directory. Reject malformed metadata and report unsupported dependencies. Never auto-run imported scripts.
- P4.3 After a successful task, allow the model to propose a reusable procedure. Store it as a pending diff. Owner approval creates a version, rollback restores the previous one. Skills cannot modify tool policy. Reuse an approved skill in a fresh session.
- P4.4 Implement import-hermes with dry-run by default, explicit apply, manifest, conflict report and rollback. Copy approved Markdown only. Ignore credentials, plugin code, symlinks and executable assets. Never silently drop unsupported content. Keep imported identity and skills inactive until reviewed.

**Exit:** Import the same sanitized home twice without duplicates or source changes. Test 1,000 skills, conflicting names, oversized bodies, invalid metadata, correction across restart, rollback and a skill requiring unavailable Python. Publish a support table with exact reference commits.

### Phase 5 — Telegram, scheduling and offline delivery

**Lead:** integrations. **Dependency:** P3, merge with P4 for release.

- P5.1 Implement long polling for one private chat. Match both numeric sender and chat IDs before reading state or invoking a model. Ignore edited messages and groups by default. Support /status, /cancel, /new, /resume and /help.
- P5.2 Persist an accepted update and deduplication key before advancing getUpdates offset. Record terminal rejection for unauthorized and oversized inputs without retaining their text. Use bounded batches, plain text replies and Unicode-safe chunks below Telegram limits.
- P5.3 Implement a durable outbox with message ID, incident ID, attempts and next retry. A crash after remote acceptance can duplicate delivery. Include visible incident IDs and never claim exactly-once delivery. Coalesce stale transitions into a timeline when connectivity returns.
- P5.4 Support interval and UTC schedules with stable job/run IDs. On reboot run at most one missed check per job. Separate model-free probes from owner-enabled model jobs. Cap scheduled model spending by requests and tokens. Preserve local status and cancellation under queue pressure.

**Exit:** Replay duplicate updates, restart between receipt and offset advance, 429 backoff, 100 jobs, clock jumps and a 24-hour simulated outage. Zero unauthorized turns. No duplicate tool execution from a repeated update. A suspended model must not block a probe.

### Phase 6 — Host-monitoring supervision MVP (optional extension)

**Lead:** integrations + operations. **Dependency:** P5. Probe development can start after P1.

- P6.1 Use a dedicated read-only API token and verified TLS with a configured private CA where needed. Pin the supported API version and record required permissions per endpoint. Begin with node status and VM/container state. Treat GPU and training metrics as optional external telemetry with freshness timestamps.
- P6.2 Check every 30 seconds with a 5-second overall timeout per probe. Track DNS, TCP, TLS, authentication, API health and workload health separately. A failed authentication is a configuration incident. A missing metric is unknown. A failed API alone never proves host power loss.
- P6.3 Persist healthy, suspect, open and recovering states per host and check. Open on the third consecutive failure, resolve after two consecutive successes, reset recovery on failure. Suppress duplicate notifications for 30 minutes per incident. Preserve changes in severity.
- P6.4 Send a templated alert with evidence regardless of model availability. Only provide sanitized, bounded observations to the optional diagnosis tool. Keep private logs local by default. Never restart, stop or power-cycle equipment in v1.
- P6.5 Reserve storage for latest state and incident transitions. Rotate raw observations first. If persistence fails, continue probes in degraded mode, expose the fault and avoid false claims of delivery. Use independent power and network paths where feasible.

**Exit:** Demonstrate the first acceptance story on a test host or simulator. Cover API-only failure, bad credentials, host outage, WAN outage, concurrent model outage and monitor reboot. First alert queued within 100 seconds of a sustained outage under nominal scheduling. No paid calls from deterministic checks. Run one real read-only probe on the named target before deployment.

### Phase 7 — Qualification and release

**Lead:** platform + QA. **Dependency:** P0–P6.

- P7.1 Build the exact release feature set for the VM and board. Ship a single executable per target, example config, service definition, CA provisioning instructions, checksums, dependency inventory, license notices and upgrade/rollback guide.
- P7.2 Run the full matrix below. Archive raw time series, kernel logs, commit ID, compiler, lockfile hash, image digest and fixture hashes. Reproduce failures before adjusting budgets.
- P7.3 Exercise installation, reboot, invalid config, missing secrets, interrupted upgrade, backward-incompatible state and rollback from a verified backup. Keep old data until migration checks pass. Use a supervisor with bounded restart backoff.
- P7.4 Complete a seven-day soak on the physical target. List unsupported combinations and measured hardware. A cross-compiled binary alone earns no hardware support claim.

**Exit:** All required gates pass on the reference VM and nominated board, or the release explicitly remains a preview. QA and operations sign off on the same release hash. A 64 MiB result is reported separately.

### Phase 8 — Optional extensions after v1

Add one feature at a time behind an opt-in Cargo feature. Repeat qualification for each marketed combination.

1. Restricted SSH diagnostics with pinned host keys, fixed command templates, bounded output and deadlines. Keep interactive shell disabled.
2. Remote MCP and isolated workers with authenticated endpoints, allowlisted capabilities, per-task credentials and cancellation. Keep browser and interpreter processes off the device.
3. Sequential delegated tasks with separate contexts and a shared parent budget. Deny recursive delegation by default.
4. Any future power control needs a separate design review, explicit human confirmation, a tested independent control path, cooldowns and an audit log. Never infer permission from a diagnosis.

## 5. Implementation contracts

### Proposed CLI

These are interfaces to implement. All commands should support machine-readable errors and avoid printing credentials.

```sh
picohermes doctor
picohermes run --prompt "Summarize the last incident"
picohermes daemon --config /etc/picohermes/config.toml
picohermes status --json
picohermes sessions list
picohermes import-hermes --from /media/hermes-copy --dry-run
picohermes skills diff pending-01
picohermes skills approve pending-01
picohermes probe --host lab --once
```

Use a permission-restricted local Unix socket when the daemon owns the store. Offline commands acquire the same exclusive lock. Exit codes: 0 success, 2 usage/configuration, 3 policy denial, 4 upstream unavailable, 5 resource limit, 6 storage/recovery fault. Reject unknown config keys. Redact secrets even on debug logging.

### Example deployment configuration

```toml
schema_version = 1
data_dir = "/var/lib/picohermes"
workspace = "/srv/picohermes/work"

[provider]
kind = "openai-compatible"
base_url = "https://llm.example.invalid/v1"
model = "replace-with-tested-model"
key_file = "/etc/picohermes/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "/etc/picohermes/secrets/telegram"
owner_id = 123456789
chat_id = 123456789

[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64

[[hosts]]
alias = "lab"
url = "https://monitor.example.invalid"
node = "node-a"
ca_file = "/etc/picohermes/monitoring-ca.pem"
token_file = "/etc/picohermes/secrets/monitoring-token"
interval_secs = 30
failures_to_open = 3
successes_to_close = 2
```

Example values are placeholders. Provision the real owner IDs locally. Reject placeholder endpoints in production. Run as an unprivileged user, with secrets readable only by the service account. Fail closed on missing identity configuration. A missing provider key disables model turns while monitoring remains active.

### CI and release workloads

| ID | Frequency | Workload and pass condition |
|---|---|---|
| Q01 | Every PR | Format, lint, locked tests, reduced and full v1 builds, dependency-policy check, fixture replay |
| Q02 | Every PR | Cold boot, 5 min idle, 100 streamed turns, 20 tool chains, cancel and reconnect. Meet resource gates |
| Q03 | Nightly | 10,000 synthetic turns, 1,000 skills, 100 schedules, large history. No lost committed events or monotonic memory growth |
| Q04 | Nightly | Offer a 100 MiB response, oversized SSE fragment and deeply nested JSON. Abort at configured bounds before buffering the body. Next request succeeds |
| Q05 | Nightly | Kill at each persistence boundary, truncate tail, corrupt index, exhaust disk. No duplicated effect or silent loss of acknowledged input |
| Q06 | Release | Real TLS and tool smoke tests, private Telegram test bot, read-only host-monitoring API probe. Use consenting test accounts and synthetic content |
| Q07 | Release | Seven days of 30 s probes, hourly synthetic model turns, daily outages. No OOM, unexpected restart or unbounded queue. Final-day median idle anonymous memory within 2 MiB of day one |
| Q08 | Experimental | Repeat Q02 and Q07 at 64 MiB. Publish failed cases as well as successes |

For every memory run use a fresh cgroup. Read memory.current, memory.peak, memory.events, memory.stat, swap usage, process RSS and guest MemAvailable. Collect the peak before group removal. Include all agent helpers. Run the measurement harness outside the group. Sample after cold start and through shutdown. Report the worst of three short runs. Do not equate binary size, RSS, anonymous memory and total charged memory.

### Phase report template

```text
Phase / commit / target / feature set
Reference commits and fixture versions
Implemented behavior and known differences
Reproduction command and artifact location
Idle RSS / peak cgroup / minimum guest available / OOM count
Probe lateness p99 / maximum gap / bytes written per day
Fault cases passed and failed / missing evidence
Decision / owner / next blocking issue
```

## 6. First work orders

| Order | Assignee | First pull request |
|---|---|---|
| 1 | Platform | Workspace, locked build, CI, minimal VM, resource collector and failing negative control |
| 2 | QA | Pinned upstream behavior fixtures, scripted TLS provider and incident simulator |
| 3 | Networking | Strict TLS dependency report, streamed CLI turn, board handshake evidence |
| 4 | Storage | Append/recover microbenchmark and 1 GiB bounded history fixture |
| 5 | Runtime | Pure state transition tests for partial tool calls, cancellation and repeated updates |

Orders 1 and 2 can start together. Keep the first integrated milestone small: boot, complete a verified HTTPS turn, persist it, restart and retrieve it within the budget. Re-estimate delivery after this milestone using the observed gaps.

## 7. Reference material

Pin exact revisions and endpoint versions in Phase 0. These links are starting points for the compatibility and test teams.

- [NousResearch architecture](https://github.com/NousResearch/hermes-agent/blob/main/apps/docs/content/en/developer-guide/architecture.md) and [conversation loop](https://github.com/NousResearch/hermes-agent/blob/main/agent/conversation_loop.py)
- [Memory tool](https://github.com/NousResearch/hermes-agent/blob/main/tools/memory_tool.py), [skill management](https://github.com/NousResearch/hermes-agent/blob/main/tools/skill_manager_tool.py) and [session search](https://github.com/NousResearch/hermes-agent/blob/main/tools/session_search_tool.py)
- [Lumio Rust port](https://github.com/Lumio-Research/hermes-agent-rs), [CLI dependencies](https://github.com/Lumio-Research/hermes-agent-rs/blob/main/crates/hermes-cli/Cargo.toml) and [loop implementation](https://github.com/Lumio-Research/hermes-agent-rs/blob/main/crates/hermes-agent/src/agent_loop.rs)
- [Linux cgroup v2 memory controller](https://docs.kernel.org/admin-guide/cgroup-v2.html#memory), [Telegram getUpdates](https://core.telegram.org/bots/api#getupdates) and [rustls CryptoProvider](https://docs.rs/rustls/latest/rustls/crypto/struct.CryptoProvider.html)
