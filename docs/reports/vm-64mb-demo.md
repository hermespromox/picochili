# PicoChili in a 64 MiB Linux VM — measured 2026-12-22

This is a **real 64 MiB RAM virtual machine** (QEMU `-m 64`, a purpose-built
2.0 MB Linux 6.12 kernel, BusyBox initramfs with the static
`picochili-x86_64-unknown-linux-musl` v0.2.0 release binary). It is the closest
reproducible substitute for a 64 MB SBC (Milk-V Duo / Luckfox Pico class) that
can be run anywhere; it is **not** a physical board run.

## Environment

- Host: Ubuntu 24.04 x86_64, 4 vCPU, TCG emulation (no KVM), date 2026-12-22 UTC
- Guest kernel: Linux 6.12.0 x86_64, `tinyconfig` + serial/PCI/e1000/initrd/devtmpfs
  built from kernel.org source (`vmlinuz` = 2,053,120 B)
- Guest RAM: QEMU `-m 64` → `MemTotal: 53,908 kB`
- Rootfs: initramfs (gz 3.89 MB): BusyBox static + `picochili` 0.2.0 (6,019,392 B)
- Network: QEMU user networking (`-nic user,model=e1000`), guest 10.0.2.15 → host 10.0.2.2
- LLM endpoint: TLS mock provider (`scripts/mock_openai.py`) with a throwaway CA
  installed as `ca_file` — the agent loop, TLS client and SSE parser all run in the guest

## Raw console output (verbatim)

```text
=== PICOCHILI 64 MiB LINUX VM DEMO
kernel: Linux 6.12.0 x86_64  qemu -m 64
MemTotal:          53908 kB
MemFree:           39952 kB
=== version:
picochili 0.2.0
=== doctor (head):
picochili 0.2.0
config: ok (/cfg.toml)
data_dir: /data
provider: kind=openai-compatible preset=none base_url=https://10.0.2.2:8931/v1 model=mock-model model_turns=enabled
channels: telegram
tools.web: disabled
tools.terminal: disabled
tools.ssh: disabled
=== one-shot agent turn vs remote LLM mock (10.0.2.2):
OK.
run_rc=0
=== daemon idle (3s):
VmHWM:     4624 kB
VmRSS:     4624 kB
MemFree:           38460 kB
MemAvailable:      37152 kB
clean SIGTERM exit
=== daemon stderr:
tasks: recovered=0
=== data dir:
memories scheduler-state.json sessions status.json tasks
=== DONE-64MB-DEMO
```

## Results

| Check | Result |
|---|---|
| Boots and runs in a 64 MiB RAM VM | yes (MemTotal 53,908 kB, ~39 MiB free at startup) |
| `picochili --version` | `picochili 0.2.0` |
| `picochili doctor` | config ok, provider/channels/tools parsed |
| One-shot agent turn against remote LLM endpoint over TLS (mock) | reply `OK.`, exit 0 |
| Idle daemon RSS after 3 s | **4,624 kB (4.5 MiB)** |
| Free RAM with daemon idle | 38,460 kB (MemAvailable 37,152 kB) |
| Clean SIGTERM shutdown | yes (within 6 s) |
| On-disk state created | `memories`, `scheduler-state.json`, `sessions`, `status.json`, `tasks` |

## Reproduce

```sh
# Install host deps
apt-get install -y --no-install-recommends qemu-system-x86 busybox-static cpio \
    gcc make bc flex bison libssl-dev libelf-dev openssl python3
# from the repository root
sh scripts/vm-64mb-demo.sh
```

`scripts/vm-64mb-demo.sh` downloads kernel 6.12, builds the tiny kernel, fetches
the pinned v0.2.0 release binary (or uses `$PICOCHILI_BIN`), starts the TLS mock
provider, builds the initramfs, and runs QEMU `-m 64` with serial output captured
to `$WORK/console.log`.

## Not yet done / limits

- **Physical board** validation (Milk-V Duo, Luckfox Pico): still pending, no
  hardware available in this environment. The earlier live-VM suite
  (`docs/reports/low-memory-vm-e2e.md`) additionally covers Telegram polling,
  approvals, sessions, `/status`, `/new`, provider errors and durable artifacts
  on a 95 MiB Debian VM.
- No swap, no disk, no userland beyond BusyBox in this demo; the test exercises
  the binary, config parsing, a full TLS agent turn and the daemon, not Telegram.
