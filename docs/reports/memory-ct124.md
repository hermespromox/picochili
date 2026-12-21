# Memory measurement report — reference-host

- Date: 2026-12-21T08:29:25Z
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
  "binary_size_bytes": 2660632,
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
      "scratch/picohermes-mem-107048-1797841740694414819/config.toml"
    ],
    "current_bytes": 126976,
    "duration_ms": 25055,
    "early_exit": false,
    "exit_code": 0,
    "graceful_shutdown": true,
    "idle_rss_kib": {
      "max": 4732,
      "median": 4728
    },
    "oom": 0,
    "oom_kill": 0,
    "peak_bytes": 1671168,
    "sample_count": 20,
    "sample_interval_ms": 1000,
    "samples": [
      {
        "elapsed_ms": 20,
        "memory_current_bytes": 782336,
        "rss_kb": 4532
      },
      {
        "elapsed_ms": 1020,
        "memory_current_bytes": 872448,
        "rss_kb": 4696
      },
      {
        "elapsed_ms": 2020,
        "memory_current_bytes": 1134592,
        "rss_kb": 4708
      },
      {
        "elapsed_ms": 3020,
        "memory_current_bytes": 1126400,
        "rss_kb": 4712
      },
      {
        "elapsed_ms": 4021,
        "memory_current_bytes": 892928,
        "rss_kb": 4716
      },
      {
        "elapsed_ms": 5021,
        "memory_current_bytes": 897024,
        "rss_kb": 4720
      },
      {
        "elapsed_ms": 6021,
        "memory_current_bytes": 901120,
        "rss_kb": 4724
      },
      {
        "elapsed_ms": 7021,
        "memory_current_bytes": 905216,
        "rss_kb": 4728
      },
      {
        "elapsed_ms": 8021,
        "memory_current_bytes": 905216,
        "rss_kb": 4728
      },
      {
        "elapsed_ms": 9021,
        "memory_current_bytes": 905216,
        "rss_kb": 4728
      },
      {
        "elapsed_ms": 10022,
        "memory_current_bytes": 905216,
        "rss_kb": 4728
      },
      {
        "elapsed_ms": 11022,
        "memory_current_bytes": 905216,
        "rss_kb": 4728
      },
      {
        "elapsed_ms": 12022,
        "memory_current_bytes": 905216,
        "rss_kb": 4728
      },
      {
        "elapsed_ms": 13022,
        "memory_current_bytes": 901120,
        "rss_kb": 4728
      },
      {
        "elapsed_ms": 14023,
        "memory_current_bytes": 905216,
        "rss_kb": 4732
      },
      {
        "elapsed_ms": 15023,
        "memory_current_bytes": 1159168,
        "rss_kb": 4732
      },
      {
        "elapsed_ms": 16023,
        "memory_current_bytes": 905216,
        "rss_kb": 4732
      },
      {
        "elapsed_ms": 17023,
        "memory_current_bytes": 905216,
        "rss_kb": 4732
      },
      {
        "elapsed_ms": 18023,
        "memory_current_bytes": 647168,
        "rss_kb": 4732
      },
      {
        "elapsed_ms": 19024,
        "memory_current_bytes": 905216,
        "rss_kb": 4732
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
    "max": 4732,
    "median": 4728
  },
  "daemon_peak_bytes": 1671168,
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
      "scratch/picohermes-mem-107048-1797841740694414819/config.toml"
    ],
    "current_bytes": 348160,
    "duration_ms": 80,
    "exit_code": 0,
    "oom": 0,
    "oom_kill": 0,
    "peak_bytes": 1306624,
    "signal": null,
    "stderr": "",
    "stdout": "Hello from the mock.\n",
    "success": true,
    "swap_current_bytes": 0,
    "swap_peak_bytes": 0
  },
  "run_peak_bytes": 1306624,
  "schema_version": 1,
  "tool": "xtask-mem"
}
```

## Verdict

PASS — idle RSS median 4728 KiB / max 4732 KiB vs ≤10,240 KiB gate (pass); cgroup peak run 1306624 / daemon 1671168 bytes vs ≤33,554,432 gate (pass); OOM kills 0; missing metrics 0; measured for `run` one-shot and daemon idle only (20 s sampling, no 95 MiB VM, no soak).
