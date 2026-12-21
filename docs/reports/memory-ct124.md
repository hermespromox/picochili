# Memory measurement report — reference-host

- Date: 2026-12-21T08:39:11Z
- Worktree: `worktrees/mem` (branch `feat/mem`)
- Tool: `xtask mem` (host-only harness; release `picohermes` binary)

## Exact command

```sh
CARGO_TARGET_DIR=target cargo run -q -p xtask --locked -- mem --json
```

## Environment

reference-host container, 4 vCPU, 32 GiB host. Observed by the harness: kernel `Linux 6.17.13-2-pve`, machine `x86_64`, logical CPUs 4, host `MemTotal` 33554432 kB (~32 GiB). This is the host/container environment, not the 95 MiB reference VM and not physical target hardware.

## Measurement scope

Measured for the release `picohermes` binary, each workload in a fresh cgroup v2 group (`memory.max = 33554432` bytes, `memory.swap.max = 0`), against local in-process mock OpenAI-compatible and Telegram Bot API TLS servers:

1. `run --prompt "hello"` one-shot — peak is the cgroup `memory.peak` read before group removal.
2. Long-lived `daemon --config ...` — `VmRSS` sampled from `/proc/<pid>/status` and cgroup `memory.current` every second for ~20 s (20 samples), then graceful `SIGTERM` and final cgroup `memory.peak` / `memory.events`.

Measured for `run` one-shot and daemon idle only: **no 95 MiB reference VM, no 5-minute idle window, no 7-day soak, no Proxmox hosts configured**.

## Raw JSON

```json
{
  "all_ok": true,
  "binary": "target/release/picohermes",
  "binary_size_bytes": 2724040,
  "cgroup": {
    "available": true,
    "daemon_error": null,
    "memory_max_bytes": 33554432,
    "memory_swap_max_bytes": 0,
    "run_error": null
  },
  "daemon": {
    "cleanup_error": null,
    "command": [
      "daemon",
      "--config",
      "scratch/picohermes-mem-126007-1797842326453840359/config.toml"
    ],
    "current_bytes": 405504,
    "duration_ms": 25057,
    "early_exit": false,
    "exit_code": 0,
    "graceful_shutdown": true,
    "idle_rss_kib": {
      "max": 4792,
      "median": 4792
    },
    "oom": 0,
    "oom_kill": 0,
    "peak_bytes": 1437696,
    "sample_count": 20,
    "sample_interval_ms": 1000,
    "samples": [
      {
        "elapsed_ms": 20,
        "memory_current_bytes": 782336,
        "rss_kb": 4596
      },
      {
        "elapsed_ms": 1020,
        "memory_current_bytes": 626688,
        "rss_kb": 4760
      },
      {
        "elapsed_ms": 2020,
        "memory_current_bytes": 1413120,
        "rss_kb": 4768
      },
      {
        "elapsed_ms": 3020,
        "memory_current_bytes": 901120,
        "rss_kb": 4776
      },
      {
        "elapsed_ms": 4020,
        "memory_current_bytes": 901120,
        "rss_kb": 4776
      },
      {
        "elapsed_ms": 5021,
        "memory_current_bytes": 905216,
        "rss_kb": 4780
      },
      {
        "elapsed_ms": 6021,
        "memory_current_bytes": 913408,
        "rss_kb": 4788
      },
      {
        "elapsed_ms": 7021,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 8021,
        "memory_current_bytes": 1171456,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 9021,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 10021,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 11022,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 12022,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 13022,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 14022,
        "memory_current_bytes": 1179648,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 15022,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 16022,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 17023,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 18023,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      },
      {
        "elapsed_ms": 19023,
        "memory_current_bytes": 917504,
        "rss_kb": 4792
      }
    ],
    "signal": null,
    "startup_wait_ms": 20,
    "stderr": "",
    "stdout": "",
    "swap_current_bytes": 0,
    "swap_peak_bytes": 0
  },
  "daemon_idle_rss_kib": {
    "max": 4792,
    "median": 4792
  },
  "daemon_peak_bytes": 1437696,
  "gates": {
    "cgroup_peak_max_bytes": 33554432,
    "cgroup_peak_pass": true,
    "idle_rss_max_kib": 10240,
    "idle_rss_pass": true,
    "oom_pass": true
  },
  "host": {
    "kernel": "Linux 6.17.13-2-pve",
    "logical_cpus": 4,
    "machine": "x86_64",
    "mem_total_kb": 33554432,
    "note": "host/container environment observed by the harness; not the 95 MiB reference VM"
  },
  "missing_metrics": [],
  "oom_events": {
    "daemon": 0,
    "run": 0
  },
  "oom_kill": false,
  "oom_kill_count": 0,
  "run": {
    "cleanup_error": null,
    "command": [
      "run",
      "--prompt",
      "hello",
      "--session",
      "mem-one-shot",
      "--config",
      "scratch/picohermes-mem-126007-1797842326453840359/config.toml"
    ],
    "current_bytes": 327680,
    "duration_ms": 80,
    "exit_code": 0,
    "oom": 0,
    "oom_kill": 0,
    "peak_bytes": 1388544,
    "signal": null,
    "stderr": "",
    "stdout": "Hello from the mock.\n",
    "success": true,
    "swap_current_bytes": 0,
    "swap_peak_bytes": 0
  },
  "run_peak_bytes": 1388544,
  "schema_version": 1,
  "tool": "xtask-mem"
}
```

## Verdict

PASS — idle RSS median 4792 KiB / max 4792 KiB vs ≤10,240 KiB gate (pass); cgroup peak run 1388544 / daemon 1437696 bytes vs ≤33,554,432 gate (pass); OOM kills 0; missing metrics 0; measured for `run` one-shot and daemon idle only (20 s sampling, no 95 MiB VM, no soak).
