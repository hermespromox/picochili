# Benchmark

Local, reproducible measurements produced by [`scripts/bench.sh`](../scripts/bench.sh)
against the release binary on the build host. Re-run the script to reproduce;
every number below is copied from its actual output.

- **Date (UTC):** 2026-12-22T14:16:40Z
- **Host:** `Linux 6.17 x86_64` (Ubuntu 24.04 container, 4 vCPUs)
- **CPU:** Intel(R) Core(TM) i5-8400T CPU @ 1.70GHz (4 vCPUs visible)
- **Binary:** `target/release/picochili` (release build from this tree)
- **Binary SHA-256:** `ff06b810bf8fd9adcabfd9a4fb8ef0c3b7cf5a01951062d91e119aaf1258009a`

## Measured results

| Measurement | Value |
|---|---|
| Binary size (`picochili` release) | 5759616 bytes (~5.49 MiB) |
| Binary SHA-256 | `ff06b810bf8fd9adcabfd9a4fb8ef0c3b7cf5a01951062d91e119aaf1258009a` |
| `--version` startup, median of 20 runs | 1.35 ms (p95 1.50 ms) |
| `doctor --config <minimal>` startup, median of 20 runs | 1.74 ms (p95 1.82 ms) |
| Idle `daemon` VmRSS after 3 s | 6244 kB (~6.10 MiB) |
| Idle `daemon` cgroup v2 `memory.peak` | 1048576 bytes (~1.00 MiB) |
| One-shot `run --prompt` vs local mock SSE (wall) | 60.00 ms |
| One-shot `run --prompt` vs local mock SSE (peak RSS) | 6736 kB (~6.58 MiB) |

Raw script output for this run:

```text
| Measurement | Value |
|---|---|
| Binary size (`picochili` release) | 5759616 bytes (~5.49 MiB) |
| Binary SHA-256 | `ff06b810bf8fd9adcabfd9a4fb8ef0c3b7cf5a01951062d91e119aaf1258009a` |
| `--version` startup, median of 20 runs | 1.35 ms (p95 1.50 ms) |
| `doctor --config <minimal>` startup, median of 20 runs | 1.74 ms (p95 1.82 ms) |
| Idle `daemon` VmRSS after 3 s | 6244 kB (~6.10 MiB) |
| Idle `daemon` cgroup v2 `memory.peak` | 1048576 bytes (~1.00 MiB) |
| One-shot `run --prompt` vs local mock SSE (wall) | 60.00 ms |
| One-shot `run --prompt` vs local mock SSE (peak RSS) | 6736 kB (~6.58 MiB) |

Host: Linux 6.17 x86_64
Date (UTC): 2026-12-22T14:16:40Z
Binary: target/release/picochili
Daemon shutdown: clean SIGTERM
Run output: OK.
```

## How the measurements are taken

`scripts/bench.sh` creates a temporary directory with a minimal valid config
(loopback HTTPS for the one-shot test, a non-network production-shaped endpoint
for `doctor`/`daemon`), a `0600` key file, and isolated `data_dir`/`workspace`.

- **Binary size / SHA-256:** `stat -c %s` and `sha256sum` on the release binary.
- **Startup:** 20 fresh `picochili --version` and 20 fresh
  `picochili doctor --config <minimal>` invocations, each timed with
  `time.perf_counter()` around `subprocess.run`; median and p95 reported.
- **Idle daemon:** `picochili daemon --config <minimal>` is started inside a
  fresh child cgroup (write own PID to `cgroup.procs`, then `exec`, so all
  post-exec allocations are charged to it). After 3 s idle we sample
  `/proc/<pid>/status` `VmRSS` and the cgroup's `memory.peak`, then send
  `SIGTERM` and wait. If the cgroup cannot be created or delegated, the script
  reports that `memory.peak` is unavailable and only reports `VmRSS`.
  **Caveat for this host:** `memory.peak` here charges only anon/kernel memory
  (`memory.stat` showed `file` ≈ 12 kB while `VmRSS`/`RssFile` was ≈ 5.6 MiB);
  mapped executable pages were already in the host page cache and this kernel
  setup did not charge them to the child cgroup. Treat the `memory.peak`
  figure as an anon/kernel lower bound for the idle daemon and `VmRSS` as the
  process footprint.
- **One-shot `run`:** a local Python mock (`scripts/mock_openai.py`) serves
  OpenAI-compatible SSE (`/v1/chat/completions`) over TLS using a throwaway
  self-signed CA + leaf certificate trusted via `provider.ca_file`. The client
  requires HTTPS, so plain HTTP loopback is rejected. Wall time and peak RSS
  come from `/usr/bin/time -v` (the script falls back to
  `resource.getrusage(RUSAGE_CHILDREN)` if `/usr/bin/time` is absent).

Note that the one-shot `run` value is a single invocation and includes process
start, TLS handshake to the local mock, one streamed turn, and persistence.

## What was NOT measured

**Hermes Agent, OpenClaw and PicoClaw were NOT measured.** They are different
runtimes (Python/Node/etc.) with different feature sets, install layouts and
resource profiles, and there is no common measurement harness in this
repository. Any side-by-side number that is not produced by the same harness
would not be a fair comparison.

For a fair comparison, measure each application on the same host with:

1. **Same prompt** and the same model (or the same mock SSE provider) for every
   application.
2. **Same mock latency** and response size, so network/model time does not
   dominate or differ.
3. **Same measurement harness**: identical process launch, identical
   `/usr/bin/time -v` or cgroup setup, identical idle wait period, and the same
   binary/runtime version pinning recorded.
4. **Median + p95 over at least 20 runs** for startup and one-shot wall time,
   and peak RSS (not just steady-state RSS); report the cold/warm cache state.
5. **Recorded host metadata**: CPU model, kernel, OS, container/VM, and exact
   artifact SHA-256 or package versions.

Report those numbers with the raw harness and scripts so others can reproduce
them. Until then, do not quote PicoChili numbers as a speed/memory win over
Hermes, OpenClaw or PicoClaw.


## PicoChili 0.2.0 (2026-12-22, rebrand)

Re-measured on the final 0.2.0 binary (same harness, after the PicoChili
rebrand and legacy-migration code). No regression: startup and RSS are flat
within noise; the release binary grew ~52 KiB for `import-openclaw`, the
Bedrock provider and legacy migration support.

```text
| Measurement | Value |
|---|---|
| Binary size (`picochili` release) | 5912160 bytes (~5.64 MiB) |
| Binary SHA-256 | `4228d372a385e60a9c1bb84162e3e6d11b2f23e59fea9f298d7fcd8b7f857be8` |
| `--version` startup, median of 20 runs | 1.45 ms (p95 1.58 ms) |
| `doctor --config <minimal>` startup, median of 20 runs | 1.88 ms (p95 2.04 ms) |
| Idle `daemon` VmRSS after 3 s | 6260 kB (~6.11 MiB) |
| Idle `daemon` cgroup v2 `memory.peak` | 991232 bytes (~0.95 MiB) |
| One-shot `run --prompt` vs local mock SSE (wall) | 60.00 ms |
| One-shot `run --prompt` vs local mock SSE (peak RSS) | 6572 kB (~6.42 MiB) |

Host: Linux x86_64 (kernel 6.17.13)
Date (UTC): 2026-12-22T15:22:49Z
Binary: target/release/picochili
Daemon shutdown: clean SIGTERM
Run output: OK.
```


Comparator results against PicoClaw, OpenClaw, Hermes Agent and ZeroClaw
are in [BENCHMARK-COMPARATORS.md](BENCHMARK-COMPARATORS.md)
(harness: `scripts/compare-bench.sh`).
