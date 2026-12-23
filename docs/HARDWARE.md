# Hardware guide — where PicoChili can run

PicoChili is a single stripped Rust binary aimed at very small Linux systems.
The reference test environment is a 95 MiB RAM guest with a 32 MiB cgroup cap;
the cheapest single-board computers (SBCs) sit lower still, at 64 MB of RAM.
This page lists realistic low-cost targets, states the measured memory budget
honestly, and gives cross-compile and minimal-rootfs recipes.

> **Status:** the memory numbers below are historical measurements on the
> x86_64 reference test VM (v11–v16 binaries); current release assets are
> listed in the README and `docs/STATUS.md`. Cross-compilation for ARM and
> RISC-V is covered by CI builds (compile only, not executed). PicoChili has
> **not yet been validated on physical 64 MB boards** — see
> [First boot checklist](#first-boot-checklist) when you try one.
>
> **Profiles (v0.2.2):** `minimal` (no TUI/SSH) stays a single Rust binary and
> must fit the 64 MiB no-swap QEMU smoke (`scripts/vm-64mb-demo.sh`,
> `scripts/regression-gates.sh`); `standard` adds TUI+SSH; `workstation` is
> everything currently splittable. See [`DISTRIBUTION.md`](DISTRIBUTION.md).
> Evidence levels are kept separate: **compiled** cross-builds, **emulated**
> QEMU 64 MiB runs, **host/live-provider** runs, and **physical device** runs
> (still pending). Idle memory/startup comparisons do not prove functional
> parity; optional profiles and real workflows are measured separately.

## Cheapest boards

Prices and availability are **observed Dec 2026, vary by retailer, and exclude
shipping, storage (SD card/eMMC), and power supply**. Board revisions and
BSP/kernel support change; verify RAM, networking, and Linux image before
buying.

| Board | Price (observed) | RAM | CPU | Linux / notes |
|---|---|---|---|---|
| Milk-V Duo 64M | ~$5 | 64 MB | RISC-V, 1 GHz | Mainline-ish Linux via vendor BSP; SD card required; networking over USB RNDIS/USB gadget (no onboard Ethernet). |
| Luckfox Pico Mini A | ~$10 | 64 MB | ARM Cortex-A7 | Linux via vendor SDK; needs SD storage and networking (no onboard Ethernet; use USB networking or an add-on). Check board revision. |
| Milk-V Duo S | ~$10 | 512 MB | ARM64 / RISC-V | Linux; onboard Ethernet; more headroom and easier networking — a good first board if 64 MB is not required. |
| Luckfox Pico | ~$12 | 64 MB | ARM Cortex-A7 | Linux via vendor SDK; onboard Ethernet; still needs SD storage. |

A 64 MB board is a realistic target for the agent process alone. Remember that
the kernel, init, sshd/agent tooling, page cache, and any local extras share the
same 64 MB; keep the image minimal and avoid running a desktop or container
runtime on the board.

## Measured memory budget

From the v11 end-to-end run on the reference test VM
([`reports/low-memory-vm-e2e.md`](reports/low-memory-vm-e2e.md)):

| Measurement | Value | Approx. |
|---|---|---|
| Release binary (`picochili`, v16) | 5,649,544 bytes | ~5.39 MiB |
| One-shot run, cgroup peak | 2,891,776 bytes | ~2.76 MiB |
| Idle daemon, RSS max | 2,008 KiB | ~1.96 MiB |
| Idle daemon, cgroup peak | 5,615,616 bytes | ~5.36 MiB |
| Clean SIGTERM shutdown, cgroup peak | 6,844,416 bytes | ~6.53 MiB |
| MemAvailable min during run (95 MiB reference VM) | 12,312 kB | ~12.02 MiB |

Measured on the v16 binary (ring TLS + native SSH reachable from the binary),
Docker-built artifact. Binary history: 3,955,328 B (v11), 4,212,680 B (v12),
5,442,008 B (v14, `ssh_exec` linked in), 5,530,296 B (v15), 5,649,544 B (v16).
Idle cgroup peak stays around 4.9–5.6 MB across all versions.

**Cross-compiled artifacts** (built with `cross` 0.2.5 from the v16 tree; not yet
run on hardware — no emulator or board validation in this repo):

| Target | Size | Notes |
|---|---|---|
| `riscv64gc-unknown-linux-gnu` | 4,366,760 bytes | glibc dynamic, ELF 64-bit RISC-V |
| `armv7-unknown-linux-musleabihf` | 4,557,092 bytes | statically linked, stripped |
| `aarch64-unknown-linux-musl` | 4,605,600 bytes | statically linked, stripped |

Known cross-build failures at the time of writing: `armv7-unknown-linux-gnueabihf`
(the 0.2.5 cross image fails running build scripts: `GLIBC_2.25 not found`) and
`riscv64gc-unknown-linux-musl` (toolchain/linker error in `zeroize`/`cfg-if`).
Workarounds: use the musl targets above, or a newer `cross` image.

**What these numbers exclude:** OS and kernel memory, filesystem/page cache
outside the measured cgroup, init and other userspace processes, and the remote
LLM. Model inference and network I/O happen over HTTPS to the provider, so the
local process only holds the request/response buffers (bounded by the hard
limits in the README).

**64 MB boards:** the agent's own footprint (~4.3–5.1 MiB cgroup peak) fits
comfortably inside 64 MB, leaving room for a small kernel and minimal rootfs.
That makes 64 MB boards a realistic target, but it is **not yet validated on
hardware** — expect to tune kernel size, rootfs, and networking per board.

## Cross-compiling

The workspace release profile already enables `opt-level = "z"`, LTO,
`codegen-units = 1`, `panic = "abort"`, and `strip = true`, so release binaries
are already size-optimized.

### GNU targets (glibc)

These are the same targets built by the `cross-smoke` job in
[`.github/workflows/ci.yml`](../.github/workflows/ci.yml):

```sh
cargo install cross --locked   # needs Docker or Podman

cross build --release --locked --target riscv64gc-unknown-linux-gnu --bin picochili
cross build --release --locked --target armv7-unknown-linux-gnueabihf --bin picochili
cross build --release --locked --target aarch64-unknown-linux-gnu --bin picochili
```

Artifacts land in `target/<target>/release/picochili`.

> **glibc compatibility:** a binary built against a newer glibc will not start
> on an older rootfs (e.g. Buildroot or Debian stable). The v11 reference binary
> was built through the project `Dockerfile` and needed only GLIBC ≤ 2.34. For
> tightly pinned vendor SDK rootfs, prefer the static musl targets below or
> build in a container whose glibc matches the target.

### Static musl targets

Musl builds avoid the target's glibc version entirely and are the recommended
option for minimal rootfs images:

```sh
cross build --release --locked --target riscv64gc-unknown-linux-musl --bin picochili
cross build --release --locked --target armv7-unknown-linux-musleabihf --bin picochili
cross build --release --locked --target aarch64-unknown-linux-musl --bin picochili
```

Confirm the result with `file target/<target>/release/picochili` (expect
"statically linked" for musl) before copying it to the board.

### Capability profiles and size-trimming features

The umbrella crate now exposes documented profiles:

```sh
cargo build --release --locked --bin picochili                                  # standard (default): TUI + SSH
cargo build --release --locked --no-default-features --features minimal --bin picochili
cargo build --release --locked --features workstation --bin picochili
```

- `minimal` removes the TUI (`ratatui`/`crossterm`) and native SSH (`russh`);
  the runtime `[profile] preset = "minimal"` reports optional surfaces disabled.
- `standard` adds TUI + native SSH.
- `workstation` currently equals `standard` at the Cargo level; MCP, extensions,
  channels, browser, voice, A2A, documents, orchestra and semantic memory are
  still linked into the umbrella crate (not yet feature-split) and are
  config-gated. `doctor` reports this honestly per capability.
- `pico-wire`: `default = ["ring"]` — the audited `rustls` + `ring` TLS
  provider. The optional `rustcrypto` provider is pure Rust, experimental,
  unaudited, pre-release, and mutually exclusive with `ring`; it is not
  recommended for deployment. Verification is never disabled.

Check `cargo tree`/`cargo bloat` and re-run `scripts/regression-gates.sh` and
the functional tests before shipping a custom feature set.

## Minimal rootfs

Any small Linux userland works: **Buildroot** (full control over kernel and root filesystem size),
**OpenWrt** (readily available for RISC-V/ARM boards, musl-based), or
**Alpine** (musl, compact packages). Keep the systemd-free variants minimal and
avoid extra daemons.

### Install layout and user

Run the daemon as an unprivileged user. On busybox/Alpine systems:

```sh
addgroup -S picochili
adduser -S -G picochili -h /var/lib/picochili -s /sbin/nologin picochili

install -d -m 0750 -o root -g picochili /etc/picochili
install -d -m 0700 -o picochili -g picochili /etc/picochili/secrets
install -d -m 0700 -o picochili -g picochili /var/lib/picochili
install -d -m 0750 -o picochili -g picochili /srv/picochili/work

install -m 0755 picochili /usr/local/bin/picochili
```

Secrets (`key_file`, `token_file`) must be regular files readable only by the
service user (mode `0600`). Keep `data_dir` (`/var/lib/picochili`) writable by
the service user; persistent sessions, workspace state, `status.json`, outbox,
and telegram/scheduler state live there.

### Configuration

Place a minimal configuration at `/etc/picochili/config.toml` (start from
`/etc/picochili/config.example.toml` in the Docker image, or the example
below). Replace every placeholder and keep secrets in separate files:

```toml
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"

[provider]
kind = "openai-compatible"
base_url = "https://llm.example.invalid/v1"
model = "replace-with-tested-model"
key_file = "/etc/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "/etc/picochili/secrets/telegram"
owner_id = 123456789
chat_id = 123456789

[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
```

### CA certificates and TLS

Public TLS trust anchors (Mozilla roots) are **compiled into the binary** via
`webpki-roots`, so a minimal rootfs does **not** need a `ca-certificates`
package for public provider and channel endpoints such as
`api.telegram.org`. Install `ca-certificates` (or copy a bundle to
`/etc/ssl/certs/ca-certificates.crt`) only if other userland tools need it.

For private/self-signed endpoints, PicoChili adds extra roots from the
`ca_file` path in the relevant config section (for example `[provider]`,
Telegram/channel sections, or `[[hosts]]`). Ship that PEM bundle as a `0644`
file readable by the service user (for example
`/etc/picochili/ca/picochili-ca.pem`) and point `ca_file` at it. Certificate
and hostname verification is always enforced.

### Init: systemd unit

```ini
# /etc/systemd/system/picochili.service
[Unit]
Description=PicoChili agent daemon
After=network-online.target
Wants=network-online.target

[Service]
User=picochili
Group=picochili
ExecStart=/usr/local/bin/picochili daemon --config /etc/picochili/config.toml
Restart=on-failure
RestartSec=5
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/var/lib/picochili /srv/picochili/work

[Install]
WantedBy=multi-user.target
```

Enable with `systemctl enable --now picochili`.

### Init: busybox / Buildroot

```sh
#!/bin/sh
# /etc/init.d/S99picochili
DAEMON=/usr/local/bin/picochili
CONF=/etc/picochili/config.toml
PIDFILE=/var/run/picochili.pid

case "$1" in
  start)
    start-stop-daemon -S -b -m -p "$PIDFILE" \
      -c picochili:picochili -x "$DAEMON" -- daemon --config "$CONF"
    ;;
  stop)
    start-stop-daemon -K -p "$PIDFILE" -R 10
    ;;
  restart)
    "$0" stop; sleep 1; "$0" start
    ;;
  *)
    echo "usage: $0 {start|stop|restart}"; exit 1
    ;;
esac
```

If your busybox lacks `start-stop-daemon -c`, launch through
`su -s /bin/sh picochili -c "/usr/local/bin/picochili daemon --config $CONF"`
instead. OpenWrt images without busybox init can use a procd script under
`/etc/init.d/`; run the same command as user `picochili`.

## First boot checklist

1. **Architecture and binary:** `uname -m` matches the build target
   (`riscv64`, `armv7l`, `aarch64`); `picochili --help` runs from the target
   rootfs.
2. **Clock:** time is synchronized (NTP or manual `date`). TLS validation fails
   with a large clock skew.
3. **Network and DNS:** outbound TCP 443 to your provider and channel endpoints
   works (for Telegram, `api.telegram.org`); DNS resolves from the board.
4. **Permissions:** `/etc/picochili`, `/etc/picochili/secrets/*`,
   `/var/lib/picochili`, and `/srv/picochili/work` exist with the modes
   above; run the service as `picochili`, not root.
5. **Config check:** `picochili doctor --config /etc/picochili/config.toml`
   reports no configuration/permission errors.
6. **One-shot smoke test:** run a single prompt with
   `picochili run --prompt "Reply with OK" --config /etc/picochili/config.toml`
   against a reachable remote provider, then inspect `exit code`, `status.json`,
   and the session under `data_dir`.
7. **Daemon and memory:** start the service, check `picochili status --json`,
   and compare actual RSS/cgroup usage with the budget above. Confirm no OOM in
   the kernel log (`dmesg | grep -i oom`).
8. **Clean shutdown:** send SIGTERM, verify the daemon exits in a few seconds
   with no leftover process and state remains readable after restart.
9. **Storage:** watch `data_dir` growth against `storage_mib`; use a filesystem
   that survives power loss.

## 64 MiB RAM VM demonstration (2026-12-22, v0.2.0 binary)

A real 64 MiB QEMU guest (custom 2.0 MB Linux 6.12 kernel, BusyBox initramfs)
runs the static v0.2.0 x86_64 binary end to end: `picochili --version`, `doctor`,
one-shot `run --prompt` against a TLS LLM mock (`OK.`, exit 0), and the daemon
at 4,624 kB idle VmRSS with ~38 MiB still free, clean SIGTERM. See
`docs/reports/vm-64mb-demo.md`; reproduce with `scripts/vm-64mb-demo.sh`.
`scripts/regression-gates.sh` enforces median/peak idle `<= 6 MiB` across `>= 3`
runs and flags a `> 1 MiB` regression from the recorded baseline; the CI job
publishes raw console logs. This is a VM, not a physical SBC: board validation
is still pending.
