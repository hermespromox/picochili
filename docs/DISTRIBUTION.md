# Distribution, capability profiles and upgrade lifecycle

This page documents the documented `minimal` / `standard` / `workstation`
profiles, the safe `picochili update` lifecycle, and the reproducible
size/memory regression gates. The 64 MiB no-swap contract is unchanged:
the minimal profile stays one pure-Rust binary with bounded state and no
mandatory Python/Node/browser runtime.

## Capability profiles

Build profiles are Cargo features on the umbrella `picochili` crate. Runtime
presets are the optional `[profile] preset = "minimal" | "standard" | "workstation"`
config key (default `standard`); `doctor` reports both together with every
capability and its compiled target.

| Profile | Build command | Included today | Removed / disabled |
|---|---|---|---|
| `minimal` | `cargo build --release --locked --no-default-features --features minimal --bin picochili` | core CLI/daemon/doctor/run, config, store, channels, MCP, extensions (web UI/A2A/browser tools/voice) | interactive TUI (`ratatui`/`crossterm`) and native SSH (`russh`) are not compiled; `[profile] preset = "minimal"` disables configured optional surfaces in reports |
| `standard` (default) | `cargo build --release --locked --bin picochili` | minimal + TUI + native SSH | optional features stay config-gated (web UI, A2A, browser, voice, semantic memory, documents, orchestra) |
| `workstation` | `cargo build --release --locked --features workstation --bin picochili` | everything currently splittable | heavy features remain opt-in through config |

Honest limitation: MCP (`pico-mcp`), extensions/web UI (`pico-ext`), channels,
browser, voice, A2A, documents, orchestra and semantic memory are still linked
into the umbrella crate and are **not yet separable** with individual Cargo
features. Only `tui` and `ssh` are genuinely optional at the umbrella level in
this revision. Their runtime configuration is still validated and reported as
disabled when not configured. `doctor --json` exposes `profile`, `target` and
`capabilities[]` so scripts and operators can see the difference without
guessing.

Runtime profile presets are validated during config parsing; unknown values
are rejected. Profiles do not weaken TLS or tool policy: certificate and
hostname verification remain always on.

## Safe upgrade lifecycle (`picochili update`)

```sh
picochili update --check                         # read-only integrity check
picochili update --apply                         # explicit opt-in replace
picochili update --rollback                      # restore preserved previous binary
picochili update --check --version v0.2.2        # explicit release tag
```

* **Platform refusal:** only Linux on x86_64/aarch64/armv7/riscv64 maps to a
  published asset; other OS/architectures are refused before any network or
  disk access.
* **`--check` never modifies the system:** it fetches only `SHA256SUMS`, hashes
  the currently running binary and reports `up-to-date` or
  `update-available`. No files are created and no daemon is restarted.
* **`--apply` is explicit opt-in:** it fetches the exact target asset, verifies
  its SHA-256 against `SHA256SUMS` before touching the install directory,
  stages a sibling `<name>.staged` file with the existing binary's permissions,
  keeps the previous binary as `<name>.previous`, atomically renames the staged
  file over the target and runs `<target> --version` as a health check. A
  failing health check restores the previous binary atomically and reports the
  rollback.
* **User data is never overwritten:** only the install executable and its
  updater-owned `.previous`/`.staged` siblings are touched; `data_dir`,
  workspace files, config and secrets are untouched.
* **Interrupted swap recovery:** a stale `.staged` file is removed and a
  missing target with a preserved `.previous` is restored before a new apply.
* **No privilege escalation or hidden source:** the updater never invokes
  `sudo` and refuses non-HTTPS base URLs. The default source is
  `https://github.com/hermespromox/picochili/releases`
  (`PICOCHILI_UPDATE_BASE_URL` / `--base-url` override only with HTTPS).
* **Chat `/update`** (Telegram and generic channels) and the TUI `/update`
  command update to the latest release when one exists (verified apply:
  checksum, `<name>.previous` backup, atomic replace, `--version` health check,
  rollback on failure; nothing happens when already up-to-date). `/update check`
  is the read-only variant. After a successful chat apply the daemon sends its
  reply, shuts down cleanly and re-execs the new binary in place (same PID/argv,
  no systemd/sudo required); CLI/TUI applies still need a manual service
  restart.

## Reproducible memory/size regression gates

`scripts/regression-gates.sh` implements the budgets and is wired into
`.github/workflows/regression.yml`:

| Gate | Budget / rule |
|---|---|
| Stripped **minimal** release (CI size gates), x86-64 | `<= 7 MiB` (7,340,032 bytes), measured actual bytes |
| Stripped **minimal** release (CI size gates), ARMv7 | `<= 6 MiB` (6,291,456 bytes), measured actual bytes |
| Default-profile release **asset** (what `install.sh`/updates download), x86-64 | `<= 8 MiB` (8,388,608 bytes), measured actual bytes (v0.3.5 asset: 7,408,064 bytes) |
| Default-profile release **asset**, ARMv7 | `<= 7 MiB` (7,340,032 bytes), measured actual bytes |
| Other cross targets (aarch64, riscv64) | reported and checksummed; no fixed budget (documented exception) |
| Minimal idle daemon RSS on the 64 MiB no-swap QEMU harness | median and peak `<= 6 MiB` across `>= 3` runs; each run must show `run_rc=0`, a live daemon RSS sample and a clean SIGTERM exit |
| Idle regression | fail/flag if median is `> 1 MiB` above the recorded baseline median (`docs/reports/regression-baseline.json`); the baseline is a recorded numeric median, not `null` |

The minimal-profile budget and the default-profile published asset are separate
measurements: the minimal profile omits TUI and native SSH, so it is smaller
than the binary most users download.

Commands:

```sh
scripts/regression-gates.sh size --binary target/release/picochili --target x86_64-unknown-linux-musl --profile minimal
scripts/regression-gates.sh size --binary dist/picochili-x86_64-unknown-linux-musl --target x86_64-unknown-linux-musl --profile standard
scripts/regression-gates.sh idle-rss --log run1.log --log run2.log --log run3.log
scripts/regression-gates.sh qemu-idle --binary ./picochili-x86_64-unknown-linux-musl --runs 3
```

CI separates compilation from execution explicitly:

* `size-gate-minimal-x86_64` builds the minimal host binary and runs the size gate.
* `cross-size-gates` cross-builds and size-checks all four release targets; these
  artifacts are compiled only, never executed there.
* `host-artifact-smoke` downloads the x86_64 artifact and executes `--version`,
  `doctor --json` and `doctor` under the named `x86_64 host (ubuntu-latest)`
  environment with `providers: mock/none`.
* `qemu-64mb-idle-rss` executes the minimal artifact in the QEMU 64 MiB
  no-swap guest (`mock TLS LLM only`), runs the gate over three runs and
  publishes raw console logs as artifacts.

Raw logs are labelled by environment: `x86_64 host`, `cross-compile (not
executed)`, `QEMU 64 MiB guest` and `providers: mock/none` vs live providers.
Idle memory/startup comparisons do **not** prove functional parity; optional
profiles and real workflows are measured separately rather than inferred from
the minimal idle number. Empty-OS/guest overhead is excluded from process RSS.

## Evidence levels

Documentation and reports distinguish four evidence levels:

1. **Compiled** — cross-compilation and size/checksum checks (all four targets).
2. **Emulated** — QEMU 64 MiB no-swap guest runs (`scripts/vm-64mb-demo.sh`).
3. **Host/live provider** — x86_64 build-host runs against local mocks or real
   provider endpoints (labelled in logs).
4. **Physical device** — physical ARM64/ARMv7/RISC-V boards. Still pending; no
   board available in this repository. Storio/legacy-kernel/Android experiments
   are not claimed as supported.

## Stale-doc fixes in this revision

* Workspace package metadata now declares `MIT`, matching `LICENSE` and README
  (previously `Apache-2.0` in `Cargo.toml`).
* `docs/ROADMAP.md` reflects the v0.2.2 state (64 MiB target, four published
  cross assets, tasks/orchestration/web UI/A2A/voice already wired).
* `docs/compatibility-matrix.md` keeps the v1 baseline table and marks the
  features that v0.2.x now implements beyond that baseline instead of calling
  them unsupported.
* `docs/HARDWARE.md` labels historical binary sizes by version and points to
  current release assets and profile limits.
