# PicoHermes

Single-user Rust agent for a Linux device with **100,000,000 bytes of physical RAM**
(reference VM guest: 95 MiB, cgroup memory.max = 32 MiB). Monitors a separate Proxmox
host, answers the owner over Telegram, remembers decisions, reuses approved procedures.
Keeps monitoring when the model, WAN or the monitored host is unavailable.

- Specification: [`docs/spec/PicoHermes-Spec.md`](docs/spec/PicoHermes-Spec.md) (rev 0.1)
- Architecture: one process, current-thread Tokio runtime, bounded storage worker,
  single state writer. All shipped logic in Rust (strict build: no embedded C/Python/Node).
- Status: **Phase 0/1 skeleton — no benchmark has been run yet.** See `docs/STATUS.md`.

## Workspace layout

| Crate | Responsibility |
|---|---|
| `pico-core` | typed events, budgets, cancellation, clock, state transitions |
| `pico-store` | versioned segmented JSONL, indexes, recovery, quotas |
| `pico-wire` | bounded TLS/HTTP, SSE codecs, provider adapters |
| `pico-agent` | context planning, model loop, tool/result pairing |
| `pico-tools` | tool schemas, permissions, workspace file access, Proxmox probes |
| `pico-gateway` | Telegram polling/outbox, scheduler, incident state machine |
| `picohermes` | CLI, config, lifecycle, diagnostics |
| `xtask` | host-only harness: cgroup measurement, fixture replay, negative control |

## Build and test

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --bin picohermes
```

Exit codes: 0 success, 2 usage/config, 3 policy denial, 4 upstream unavailable,
5 resource limit, 6 storage/recovery fault.

## Hard limits (defaults)

active turns 1, queue 16, tool rounds 8 / calls 16, input 16 KiB, tool args 16 KiB,
tool output exposed 16 KiB, request 256 KiB, response 512 KiB, stream line 32 KiB,
turn timeout 180 s, storage 64 MiB.
