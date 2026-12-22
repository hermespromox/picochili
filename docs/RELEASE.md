# Release process

Releases are cut from tags matching `v*` (for example `v0.1.0`) on `main`.
The workflow is `.github/workflows/release.yml`; it can also be started
manually with `workflow_dispatch` (builds and tests only, no release is
published unless a `v*` tag is pushed).

## Workflow jobs

1. **test** — `ubuntu-latest`: `cargo fmt --all --check`,
   `cargo clippy --workspace --all-targets --locked -- -D warnings`,
   `cargo test --workspace --locked`.
2. **build** — matrix of cross builds via `cross 0.2.5`
   (`cross build --release --locked --target <target> --bin picohermes`).
   Each binary is uploaded as the artifact `picohermes-<target>`.
3. **release** — downloads the artifacts, writes `SHA256SUMS`, builds release
   notes (checksums + `README.md`, plus `LICENSE` when present) and creates the
   GitHub Release for the tag with `gh release create`, attaching the four
   binaries and `SHA256SUMS`.

The Rust toolchain is pinned by `rust-toolchain.toml` (`1.100.1`), and both
jobs install that exact version. `Cargo.lock` is honoured with `--locked`.

## Release assets (fixed names)

The installer (`install.sh`) relies on these exact names:

| Asset | Target | Notes |
| --- | --- | --- |
| `picohermes-x86_64-unknown-linux-musl` | `x86_64-unknown-linux-musl` | static (musl), built via cross |
| `picohermes-aarch64-unknown-linux-musl` | `aarch64-unknown-linux-musl` | static (musl) |
| `picohermes-armv7-unknown-linux-musleabihf` | `armv7-unknown-linux-musleabihf` | static (musl, hard-float), 32-bit ARM |
| `picohermes-riscv64gc-unknown-linux-gnu` | `riscv64gc-unknown-linux-gnu` | dynamically linked (glibc) |
| `SHA256SUMS` | — | `sha256sum` format, filenames only, one line per asset |

Assets are downloadable from both:

- `https://github.com/hermespromox/picohermes/releases/download/<tag>/<asset>`
- `https://github.com/hermespromox/picohermes/releases/latest/download/<asset>`

## Known cross-build failures (cross 0.2.5)

These targets are **not** in the release matrix and are not marked
`continue-on-error`; they fail on `cross 0.2.5`:

- `armv7-unknown-linux-gnueabihf` — the cross image fails to run build scripts
  (`GLIBC_2.25 not found`).
- `riscv64gc-unknown-linux-musl` — toolchain/linker error in `zeroize`/`cfg-if`.

Use the musl targets above, or upgrade `cross` / its images before adding these
targets back.

## Cutting a release

1. Ensure `main` is green in CI (`ci.yml`: fmt, clippy, tests, cross smoke) and
   `Cargo.toml` workspace version matches the tag.
2. Tag the current `main` commit and push the tag:

   ```sh
   git fetch origin
   git checkout main && git reset --hard origin/main
   git tag -a vX.Y.Z -m "picohermes vX.Y.Z"
   git push origin vX.Y.Z
   ```

3. Watch the `release` workflow finish; it creates the GitHub Release and
   attaches the five assets.

## Local build / manual publication

Build each target locally with cross:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_INCREMENTAL=0
export CARGO_TARGET_DIR=target
export CROSS_CONTAINER_ENGINE=docker

for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl \
         armv7-unknown-linux-musleabihf riscv64gc-unknown-linux-gnu; do
  cross build --release --locked --target "$t" --bin picohermes
done
```

Collect the assets and checksums (also works with pre-built binaries named
`picohermes-<target>` or `<target>/release/picohermes`):

```sh
scripts/release-assemble.sh dist \
  target/x86_64-unknown-linux-musl \
  scratch/dist
```

Create the release manually if the workflow cannot run:

```sh
gh release create vX.Y.Z --title "picohermes vX.Y.Z" \
  --notes-file release-notes.md \
  dist/picohermes-x86_64-unknown-linux-musl \
  dist/picohermes-aarch64-unknown-linux-musl \
  dist/picohermes-armv7-unknown-linux-musleabihf \
  dist/picohermes-riscv64gc-unknown-linux-gnu \
  dist/SHA256SUMS
```

Verify before announcing:

```sh
file dist/picohermes-*
dist/picohermes-x86_64-unknown-linux-musl --version
gh release view vX.Y.Z
curl -fsSIL https://github.com/hermespromox/picohermes/releases/latest/download/SHA256SUMS
```

## Verifying downloads (checksums)

```sh
tag=v0.1.0
base="https://github.com/hermespromox/picohermes/releases/download/$tag"
tmp=$(mktemp -d)
curl -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS"
curl -fsSL "$base/picohermes-x86_64-unknown-linux-musl" \
  -o "$tmp/picohermes-x86_64-unknown-linux-musl"
(cd "$tmp" && sha256sum -c SHA256SUMS --ignore-missing)
```

The installer performs the same `SHA256SUMS` check before installing the
binary; a mismatch aborts without installing.
