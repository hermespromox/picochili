# Installing picohermes

Prebuilt Linux binaries are published on GitHub Releases for `x86_64`,
`aarch64` (arm64), `armv7` (armhf/musl) and `riscv64` (gc, glibc). Each release
also publishes a `SHA256SUMS` file; the installer always downloads and verifies
it before installing anything.

## One-liner

```sh
curl -fsSL https://raw.githubusercontent.com/hermespromox/picohermes/main/install.sh | sh
```

This downloads the latest release asset for your architecture, verifies its
SHA-256 checksum, installs `picohermes` (mode 755) to
`${XDG_BIN_HOME:-$HOME/.local/bin}`, and prints a `PATH` hint if that directory
is not on your `PATH`. No `sudo` is used or assumed.

Requirements: Linux, POSIX `sh`, `curl` or `wget`, and `sha256sum`.

## Options

```sh
curl -fsSL https://raw.githubusercontent.com/hermespromox/picohermes/main/install.sh \
  | sh -s -- [options]
```

| Flag | Meaning |
| --- | --- |
| `--dir DIR` | Install directory (default `${XDG_BIN_HOME:-$HOME/.local/bin}`) |
| `--version TAG` | Release tag to install, e.g. `v0.1.0` (default `latest`) |
| `--base-url URL` | Base releases URL (default `https://github.com/hermespromox/picohermes/releases`) |
| `--dry-run` | Print the resolved asset/URLs/install path; do not download or install |
| `--uninstall` | Remove `picohermes` from the install directory |
| `-h`, `--help` | Show usage |

You can also download the script and run it locally:

```sh
curl -fsSLO https://raw.githubusercontent.com/hermespromox/picohermes/main/install.sh
sh install.sh --version v0.1.0 --dir "$HOME/.local/bin"
```

## Platforms and asset names

The installer maps the machine architecture to these fixed assets:

| Architecture | Asset |
| --- | --- |
| `x86_64` | `picohermes-x86_64-unknown-linux-musl` |
| `aarch64` / `arm64` | `picohermes-aarch64-unknown-linux-musl` |
| `armv7l` / `armv7*` / `armhf` | `picohermes-armv7-unknown-linux-musleabihf` |
| `riscv64` | `picohermes-riscv64gc-unknown-linux-gnu` |

Other operating systems or architectures are refused with a clear error and
exit status 1. Assets are fetched from
`<base-url>/download/<version>/<asset>`.

## Checksum verification

The installer downloads `SHA256SUMS` first, looks up the entry for the selected
asset, downloads the asset into a temporary directory, and compares
`sha256sum <asset>` against the published value. On mismatch it prints both
hashes, removes the temporary directory, and exits non-zero without installing
anything.

To verify a release manually:

```sh
curl -fsSLO https://github.com/hermespromox/picohermes/releases/download/v0.1.0/SHA256SUMS
curl -fsSLO https://github.com/hermespromox/picohermes/releases/download/v0.1.0/picohermes-x86_64-unknown-linux-musl
sha256sum -c --ignore-missing SHA256SUMS
```

## First run

After installing (and adding the install directory to `PATH` if prompted):

```sh
picohermes setup
```

`setup` walks through configuration, then `picohermes doctor` can verify the
installation.

## Testing the installer

`scripts/test-installer.sh` serves fixture assets with a local
`python3 -m http.server` and exercises architecture mapping, checksum
verification, mismatch refusal, unknown-arch refusal, `--dry-run` and
`--uninstall`:

```sh
sh scripts/test-installer.sh
```

The tests (and nothing else) use the `PICOHERMES_TEST_ARCH` environment
variable, a documented test hook that overrides `uname -m` architecture
detection in `install.sh`.
