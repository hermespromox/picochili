# 64 MB board demo runbook

> **STATUS: PROCEDURE NOT YET EXECUTED ON HARDWARE.** Every step below is a
> runbook to follow on a physical 64 MB board. No 64 MB board has been used to
> produce this document; the expected numbers come from the x86_64 reference
> test VM in [`HARDWARE.md`](HARDWARE.md) and
> [`reports/low-memory-vm-e2e.md`](reports/low-memory-vm-e2e.md). Record actual
> results alongside this runbook when you execute it.

## 1. Pick the board and asset

Targets are $5-class 64 MB Linux SBCs. Choose the asset matching `uname -m` on
the board (see [`INSTALL.md`](INSTALL.md)):

| Board example | RAM | `uname -m` | Release asset |
|---|---|---|---|
| Milk-V Duo 64M | 64 MB | `riscv64` | `picochili-riscv64gc-unknown-linux-gnu` |
| Luckfox Pico / Pico Mini A | 64 MB | `armv7l` | `picochili-armv7-unknown-linux-musleabihf` |
| Milk-V Duo S | 512 MB (not 64 MB) | `aarch64` / `riscv64` | `picochili-aarch64-unknown-linux-musl` / riscv64 asset |

Prefer the static musl asset where available (armv7/aarch64) so the board's
glibc version does not matter. RISC-V currently ships a glibc asset; check that
the board rootfs has a compatible glibc or build a matching static binary.

## 2. Prepare the board OS

- Use a minimal Linux image (Buildroot, OpenWrt, or small Alpine). Keep the
  rootfs and kernel small; 64 MB is shared with the kernel, init, networking
  and SSH.
- Make sure SSH or a serial console works and the clock is set (NTP or `date`);
  TLS validation fails on large clock skew.
- Verify free memory before starting:

```sh
free -m || cat /proc/meminfo | head
uname -a
uname -m
```

## 3. Install the binary

### Option A: `install.sh`

```sh
curl -fsSL https://raw.githubusercontent.com/hermespromox/picochili/main/install.sh \
  | sh -s -- --version v0.1.0 --dir /usr/local/bin
```

`install.sh` maps `uname -m` to the asset, downloads `SHA256SUMS`, verifies the
checksum, and installs `picochili` mode 755. It needs `curl` or `wget`, POSIX
`sh`, and `sha256sum`; if the minimal rootfs lacks them, use Option B from a
host.

### Option B: manual transfer + SHA-256 check

On a host with the release artifacts (or built with `cross`):

```sh
scp picochili-<arch> SHA256SUMS root@<board>:/tmp/
ssh root@<board>
cd /tmp
sha256sum -c --ignore-missing SHA256SUMS
install -m 0755 picochili-<arch> /usr/local/bin/picochili
```

On the board also confirm `picochili --version` runs.

## 4. Minimal config, user and directories

Create an unprivileged service user and layout (busybox/Alpine):

```sh
addgroup -S picochili
adduser -S -G picochili -h /var/lib/picochili -s /sbin/nologin picochili

install -d -m 0750 -o root -g picochili /etc/picochili
install -d -m 0700 -o picochili -g picochili /etc/picochili/secrets
install -d -m 0700 -o picochili -g picochili /var/lib/picochili
install -d -m 0750 -o picochili -g picochili /srv/picochili/work
```

### Option A: `picochili setup --non-interactive`

```sh
PICOCHILI_DATA_DIR=/var/lib/picochili \
PICOCHILI_WORKSPACE=/srv/picochili/work \
PICOCHILI_PRESET=openrouter \
PICOCHILI_MODEL=<model-id> \
PICOCHILI_KEY_FILE=/etc/picochili/secrets/model \
picochili setup --non-interactive --output /etc/picochili/config.toml
```

(Adjust `PICOCHILI_*` variables; `setup` accepts `PICOCHILI_API_KEY` to
write the key file and other `PICOCHILI_*` variables for Telegram/tools. Run
`picochili setup --help` or inspect `setup.rs` for the full list.) For a
`--from`-style local test with a mock provider, setting `PICOCHILI_BASE_URL`
and `PICOCHILI_PRESET` lets you point at a local HTTPS endpoint.

### Option B: manual `0600` config

Write `/etc/picochili/config.toml` (mode `0640` or `0600`), with the API key
in a separate `0600` file:

```sh
install -m 0600 /dev/null /etc/picochili/secrets/model
printf '%s\n' '<api-key>' > /etc/picochili/secrets/model
chown picochili:picochili /etc/picochili/secrets/model
```

```toml
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"

[provider]
kind = "openai-compatible"
base_url = "https://llm.example.invalid/v1"   # replace with a real endpoint
model = "<tested-model>"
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

Do not use placeholder hosts/models (`.invalid`, `example.com`) with `doctor`
— production validation rejects them.

## 5. Verify config

```sh
picochili doctor --config /etc/picochili/config.toml
```

Expect no config/permission errors; the report must not print secret values.
Check exit code `0`.

## 6. Expected memory budget

From the reference x86_64 VM (`docs/HARDWARE.md`, v16/v11 measurements; **not**
measured on a 64 MB board):

| Measurement | Reference value |
|---|---|
| Release binary | 5,649,544 bytes (~5.39 MiB) |
| One-shot run, cgroup peak | 2,891,776 bytes (~2.76 MiB) |
| Idle daemon, RSS max | 2,008 KiB (~1.96 MiB) |
| Idle daemon, cgroup peak | 5,615,616 bytes (~5.36 MiB) |
| Clean SIGTERM shutdown, cgroup peak | 6,844,416 bytes (~6.53 MiB) |
| MemAvailable min during run (95 MiB VM) | 12,312 kB (~12.02 MiB) |

The docs summarize the agent's own footprint as roughly **4.3–5.1 MiB cgroup
peak**, which fits inside 64 MB with room for a minimal kernel and rootfs, but
this is unvalidated on hardware. Cross-compiled artifact sizes are 4.37 MB
(riscv64 glibc), 4.56 MB (armv7 musl), 4.61 MB (aarch64 musl).

If the board has cgroup v2 with a writable memory controller, measure in a
dedicated cgroup:

```sh
# as root (or with delegated cgroup access)
CG=/sys/fs/cgroup/picochili-demo
mkdir -p "$CG"
# Ensure the memory controller is available to the parent cgroup, if needed:
# echo "+memory" > /sys/fs/cgroup/cgroup.subtree_control
cat "$CG/memory.peak"   # before / reset by recreating the cgroup
echo $$ > "$CG/cgroup.procs"
exec picochili daemon --config /etc/picochili/config.toml
```

Then from another shell read `$CG/memory.current` and `$CG/memory.peak`. Start
the process inside the cgroup (move-before-exec) so charges land there. If
cgroup v2 is not available, sample `/proc/<pid>/status` (`VmRSS`) and note the
difference.

## 7. Physical checklist

Run each step on the board and record the value/result next to it:

1. **Boot time:** time from power-on to SSH/serial prompt (note image/kernel).
2. **SSH works:** login as root or the service user; confirm clock is synced.
3. **Architecture and binary:** `uname -m` matches the asset; `sha256sum`
   matches the release `SHA256SUMS`; `picochili --version` prints the expected
   version.
4. **Doctor:** `picochili doctor --config /etc/picochili/config.toml` exits
   `0` with no config/permission errors and no secrets in output.
5. **One-shot with mock/local provider:** with a local HTTPS OpenAI-compatible
   mock reachable from the board (or a real provider), run
   `picochili run --prompt "Reply with OK" --config /etc/picochili/config.toml`
   and confirm exit `0`, returned text, `data_dir/status.json`, and the session
   under `data_dir/sessions/`. Record wall time and peak RSS/cgroup peak.
6. **Daemon idle RSS:** start the daemon (manually or via init script from
   `HARDWARE.md`), wait 3 s, sample `VmRSS` and cgroup `memory.peak`/`current`;
   check `picochili status --json`.
7. **OOM check:** `dmesg | grep -i oom` shows no kills during the run.
8. **Clean shutdown:** `SIGTERM` the daemon, verify it exits promptly with no
   leftover process and state is readable after restart.
9. **Storage:** watch `data_dir` growth against `storage_mib = 64`; confirm the
   filesystem survives power loss.
10. **Record results:** paste the measured table next to this runbook and
    update `docs/HARDWARE.md` once the board is validated.
