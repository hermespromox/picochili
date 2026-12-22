# Phase 0 QA report — host harness, negative control and golden fixtures

## Phase header

- **Phase / commit / target / feature set:** Phase 0 (P0.2 complete; host-harness
  portion of P0.3/P0.4). Branch `feat/qa`; commit containing this report (see
  `git log -1 --format=%H`). Host-only `xtask` debug build, workspace
  `--locked`; target inspected is the host/container ELF `x86_64-unknown-linux-gnu`,
  **not** the 95 MiB reference VM or physical board.
- **Measured environment (x86_64 build host container on 4 vCPU / 32 GiB host):**
  `Linux 6.17.13`, `x86_64`, 4 logical CPUs, `MemTotal` 33,554,432 kB
  (32 GiB), cgroup v2 mounted read-write at `/sys/fs/cgroup` with the `memory`
  controller available. All numbers below were observed in this build-host container;
  none are device benchmarks or 95 MiB VM results.
- **Reference commits and fixture versions:** upstream reference commits are
  not pinned in this work order. Golden fixture schema version `"1"`; nine
  fixtures under `fixtures/golden/` (IDs `p0.2-01` through `p0.2-09`).

## Implemented behavior

- **`xtask replay <fixture.json>`** — self-contained semantic state model
  (does not import stub crates). Replays all nine P0.2 scenarios: text turn,
  two tool calls, denied tool, cancellation, resume, memory correction, skill
  lookup, scheduled check, outage. Compares ordered event objects, ordered side
  effects, terminal status and wording-independent semantic flags; ignores
  model wording. Exits 0 pass, 1 fail, 2 usage.
- **`xtask cgroup -- <command...>`** — creates a fresh cgroup v2 group
  `picohermes-<pid>-<nanos>`, sets `memory.max=33554432` and
  `memory.swap.max=0`, verifies both read back, places the child in
  `cgroup.procs` **before exec** (safe self-exec shim handshake over Unix
  socket; no `unsafe`, no `pre_exec`), then samples every second and once
  immediately after exit: `memory.current`, `memory.peak`,
  `memory.events`, `memory.stat`, `memory.pressure`, `memory.swap.current`,
  `memory.swap.peak`, `/proc/<pid>/status` `VmRSS` and `/proc/meminfo`
  `MemAvailable`. Reads final peak/events before group removal, kills
  stragglers if needed, removes the group, reports missing metrics loudly
  (`verdict.ok=false`, exit 1). Child stdout is suppressed so stdout is always
  one JSON report; child stderr stays attached.
- **`xtask negative-control`** — launches the same harness with a child that
  allocates and touches 64 MiB (`alloc_bytes=67108864`) under
  `memory.max=33554432`; passes only when the child is killed by signal 9,
  `memory.events.oom_kill >= 1`, metrics are complete and cleanup succeeded.
  If sub-cgroup creation fails, it reports the exact error, runs the workload
  unconstrained as an honest fallback observation, and exits 1 without faking
  success.
- **`xtask inventory`** — direct workspace dependencies from
  `cargo metadata --format-version 1 --locked --offline`, ELF arch parsed from
  the binary header, `ldd` lines and `nm -D` symbol summaries for each built
  `picohermes`/`xtask` binary found in the target directory; labels `xtask` as
  host-only tool and states clearly that host inspection is not target-device
  validation.
- **`scripts/q02-smoke.sh`** — reproducible Phase 0 smoke gate (all fixture
  replays, 8 MiB cgroup smoke, 64 MiB negative control, inventory); raw JSON
  reports go to `$QA_OUT_DIR` (default `target/qa-out`, gitignored). This is
  **not** the full Q02 five-minute/100-turn workload.

### Known differences and limits

- P0.3 minimal 95 MiB VM image, persistent disk, serial logs and external mock
  provider/metrics collector are not built here.
- P0.4 empty-OS / empty-Rust-process baselines on the 95 MiB guest are not
  measured here. Only host harness and synthetic workload numbers are reported.
- Replay is a tiny contract state model, not integration against the stub
  crates; it pins the Phase 0 event/side-effect contract for later runtime work.
- `nm` reports dynamic symbols only; strict-build proof of no static native or
  assembly code still needs the Phase 1 unstripped artifact review. Current
  workspace direct dependencies are all Rust crates; `ldd` shows only platform
  runtime libraries (`libc`, `libgcc_s`, loader, vdso).

## Reproduction command and artifact location

```sh
cd <picohermes checkout>
export CARGO_TARGET_DIR=<shared-target-dir>
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked          # xtask: 9 tests passed
cargo build --locked -p picohermes -p xtask
QA_OUT_DIR=<qa-out> scripts/q02-smoke.sh
# negative control directly, full JSON:
"$CARGO_TARGET_DIR/debug/xtask" negative-control
```

Observed artifacts from this run were written under
`<qa-out>/` and `<qa-runs>/`
(ephemeral, not committed); rerunning the script regenerates them.

## Measured results (x86_64 build host container)

| Measurement | Observed result |
|---|---|
| Fixture replay | 9/9 passed (`scripts/q02-smoke.sh`); `cargo test -p xtask --locked`: 9 passed, 0 failed |
| **Negative control (3 runs)** | All 3 passed: exit 0, `exit.signaled=9`, `oom_killed=true`, `memory.events.oom_kill=1`, `oom=1`, `max=35`, `memory.peak=33,554,432` bytes, `memory.swap.current=0`, `memory.swap.peak=0`, missing metrics `[]`, group removed `true`; duration 42 ms each; post-kill `memory.current` 12,288–139,264 bytes |
| Negative control expected vs limit | Allocated 64 MiB (67,108,864 bytes) under `memory.max=33,554,432` bytes / `memory.swap.max=0` |
| Cgroup smoke, 8 MiB workload, 1.5 s hold (3 runs) | All ok; worst `memory.peak=8,933,376` bytes (8.52 MiB), `memory.swap.current=0`, `memory.swap.peak=0`, `oom_kill=0`, max sampled `VmRSS=11,132` kB, minimum sampled host `MemAvailable=32,597,578` kB, 3 samples/run, missing metrics `[]`, group removed `true` |
| Cgroup smoke duration | 1,525–1,527 ms per run (workload hold 1,500 ms) |
| Missing-metric failure test | Synthetic base dir with `cgroup.controllers=memory` but no metric files: exit 1, `verdict.ok=false`, 6 missing metrics listed (`memory.current`, `memory.events`, `memory.peak`, `memory.pressure`, `memory.stat`, `memory.swap.current`), cleanup error reported |
| Cgroup-unavailable fallback | `--base-dir /sys/fs/cgroup/does-not-exist`: exit 1, exact `mkdir ...: No such file or directory (os error 2)`; negative-control fallback ran unconstrained (exit 0, 141 ms) and still `passed=false` |
| Inventory | 3 built binaries found (`debug/picohermes` 14,461,840 B, `debug/xtask` 10,961,528 B, `release/picohermes` 485,192 B); all ELF64 x86_64 little-endian; `ldd` only `linux-vdso`, `libgcc_s`, `libc`, loader; `nm -D` defined 0, undefined 71/121/62 |
| Whole-device guest headroom | **Not measured** (no 95 MiB reference VM in this work order) |
| Probe lateness / max gap / bytes written per day | **Not measured** (harness/simulator only; no daemon or scheduler) |

### Real negative-control output excerpt

From the three host runs on the x86_64 build host (one representative verdict):

```json
{
  "tool": "xtask-negative-control",
  "expected": {
    "alloc_bytes": 67108864,
    "memory_max_bytes": 33554432,
    "memory_swap_max_bytes": 0,
    "oom_killed": true,
    "detection_requires": ["exit signal 9", "memory.events oom_kill >= 1"]
  },
  "measurement": {
    "cgroup_available": true,
    "cgroup_path": "/sys/fs/cgroup/picohermes-<pid>-<nanos>",
    "samples": [
      {"elapsed_ms": 0, "memory_current_bytes": 0, "memory_peak_bytes": 262144, "process_alive": true, "rss_kb": 240},
      {"elapsed_ms": 41, "memory_current_bytes": 139264, "memory_peak_bytes": 33554432, "process_alive": false, "rss_kb": null, "mem_available_kb": 32606726}
    ],
    "exit": {"success": false, "code": null, "signal": 9, "oom_killed": true},
    "duration_ms": 42,
    "final_metrics": {
      "memory_peak_bytes": 33554432,
      "memory_current_bytes": 139264,
      "memory_swap_current_bytes": 0,
      "memory_swap_peak_bytes": 0,
      "memory_events": {"low": 0, "high": 0, "max": 35, "oom": 1, "oom_kill": 1, "oom_group_kill": 0},
      "remaining_pids": []
    },
    "missing_metrics": [],
    "cleanup_removed": true,
    "cleanup_error": null
  },
  "verdict": {
    "passed": true,
    "cgroup_available": true,
    "oom_kill_count": 1,
    "reason": "expected failure detected: child OOM-killed (signal 9), memory.events oom_kill=1, memory.peak=Some(33554432) bytes <= limit 33554432 bytes"
  }
}
```

(The excerpt omits the full per-sample `memory.stat`, `memory.pressure` and
`memory.oom`/`oom_group_kill` fields; the raw JSON contains them. Regenerate
with `xtask negative-control` for the exact full schema.)

## Fault cases passed and failed / missing evidence

- Passed on host: all nine fixture semantics, including cancelled-round
  non-dispatch, denied-tool no-dispatch, resume non-replay of uncertain tool
  intent, unconfirmed memory edit not written, model-free scheduled check, and
  outage alert delivery exactly once across reboot.
- Passed on host: intentional 64 MiB allocation under 33,554,432-byte limit
  OOM-killed and detected; swap disabled (`swap.current=0`); missing metric
  directory rejected loudly; unavailable cgroup reported with exact error and
  unconstrained fallback; group cleanup verified (no `/sys/fs/cgroup/picohermes-*`
  left behind).
- Missing evidence / not yet run: 95 MiB guest cold boot x3, persistent disk and
  serial-log checks, 5-minute idle RSS, streamed-turn/tool-chain Q02 workload,
  probe lateness/gap, bytes-per-day write accounting, 64 MiB repeat (Q08), and
  strict-build linked-object audit with unstripped artifacts.

## Decision / owner / next blocking issue

- **Decision:** Phase 0 host harness and P0.2 golden fixtures are ready to gate
  CI fixture replay and resource-measurement plumbing. Negative control is
  proven on the x86_64 build host with real cgroup v2 OOM evidence. Numbers are host-container
  numbers only and must not be presented as device results.
- **Owner:** QA (harness/fixtures), with platform for P0.3 VM image and P0.4
  baselines.
- **Next blocking issue:** build and boot the 95 MiB reference VM with cgroup
  v2 and serial logs, then rerun the same harness there to obtain guest
  MemAvailable, cold-boot/warm-idle/peak figures and the first real Q02
  measurement. Also pin upstream reference commits for behavior-diff tracking.