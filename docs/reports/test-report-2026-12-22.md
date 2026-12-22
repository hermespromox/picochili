# Test report — 2026-12-22

Environment: x86_64 build host container (Linux 6.17, 71 GiB root disk), Rust
toolchain, shared `CARGO_TARGET_DIR=<shared-target-dir>`,
`CARGO_INCREMENTAL=0`, `[profile.dev] debug = 0`, TLS provider measured with the
rustcrypto opt-in experiment (`--no-default-features --features rustcrypto`).

> **Policy-change note (2026-12-22, Addendum v13):** `ring` is now the default
> `pico-wire` TLS provider (audited, maintained; C/assembly allowed for
> security-critical deps). Results in this report were measured with the earlier
> pure-Rust default and are re-labeled as the **rustcrypto opt-in experiment**.

## Commands

```
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --bin picohermes
```

## Results

- `cargo test --workspace --locked`: **733 passed, 0 failed, 1 ignored**, 58 test
  suites (unit + integration), exit code 0.
- The single ignored test is a pre-existing `pico-store` test (not new).
- `cargo fmt --all --check`: clean.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean.
- Release binary: `target/release/picohermes` = **3,946,128 bytes** (~3.8 MiB).

### `doctor` smoke test (release binary)

Config: deepseek preset provider + `[[provider.fallback]]` openrouter backup,
telegram, `[tools.web]` searxng, `[tools.subagent]` enabled, one inline hook.

```
provider: kind=openai-compatible preset=deepseek base_url=https://api.deepseek.com/v1 model=deepseek-chat model_turns=enabled
telegram: configured (owner identity present)
channels: telegram
tools.web: enabled search=searxng
tools.terminal: disabled
tui: available
mcp: 0 enabled servers
hooks: 1
oauth: xai-oauth stored=false
subagent: enabled
attachments_dir: <data_dir>/attachments
```

## Flaky test fixed: `pico-ext` `event_json_reaches_hook_stdin`

- Symptom: failed intermittently under the full parallel test run with
  `assertion failed: outcome.errors.is_empty()`.
- Error exposed by adding the error list to the assertion:
  `hook 'capture': spawn failed: Text file busy (os error 26)`.
- Root cause: classic `ETXTBSY` race — the test writes an executable script and
  spawns it while other threads in the same process fork; a forked child inherits
  the still-open write handle and `execve` fails with `Text file busy`.
- Fix (production code, `crates/pico-ext/src/hooks.rs`): `run_hook` retries the
  spawn up to 20 times with 10 ms backoff on `ExecutableFileBusy`/`ETXTBSY` before
  reporting a spawn error. Test assertion now prints `outcome.errors`.
- Verification: 12 consecutive `cargo test -p pico-ext --lib` runs clean, then the
  full workspace suite green.

## Known gaps (tracked in docs/ROADMAP.md)

- No live end-to-end run for MCP servers, TUI, OAuth device flow (requires real
  provider), hooks in daemon, or the v4/v5 chat channels (need real bot tokens).
- TUI does not forward `/approve` / `/deny` to the backend yet.
- SSH tool is parser-only: `russh` requires C crypto (ring/aws-lc-rs), which the
  earlier pure-Rust policy refused. Under the v13 dependency policy (2026-12-22)
  C/assembly is allowed for security-critical deps, so SSH is no longer blocked;
  native `ssh_exec` is tracked separately.
- P2 items (embeddings/semantic memory, CDP browser, A2A, voice, web UI) and
  distribution (Dockerfile, CI cross-build matrix, SDK docs) are not started.