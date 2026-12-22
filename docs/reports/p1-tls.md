# P1.2/P1.3 report — bounded codecs and rustls TLS provider

Date: 2026-12-20
Worktree: local checkout, branch `feat/wire`
Scope: `crates/pico-wire`, plus this report. ADR `docs/decisions/0001-tls-provider.md`
is owned by another agent and was not edited.

All numbers below come from commands run in this worktree on this host
(x86_64 Linux, rustc/cargo 1.100.1, shared target dir). Where something was not built, run or
reviewed, it is marked **unverified** rather than inferred.

> **Policy-change note (2026-12-22, Addendum v13):** the dependency policy now allows
> C/assembly in well-maintained, security-critical third-party crates. `ring` is the
> `pico-wire` default TLS provider; the pure-Rust `rustcrypto` provider is retained as
> an **opt-in experiment**. Measurements below made with `rustcrypto` are kept as
> historical results of the **rustcrypto opt-in experiment**.

## What was implemented

### `crates/pico-wire/src/sse.rs` — incremental SSE decoder

- Bytes in, complete events out. State tolerates arbitrary chunk boundaries:
  split multi-byte UTF-8, split CRLF, CR-only, LF and CRLF line endings, and
  fragmented UTF-8 BOM at stream start.
- Hard caps, enforced while buffering (not as allocation hints):
  - line: 32 KiB (`MAX_LINE_BYTES`, excluding terminator);
  - assembled event: 64 KiB (`MAX_EVENT_BYTES`, data + event type + id).
- Supports multiple `data:` lines joined with `\n`, comments/keepalive lines,
  `event:`, `id:` (persists across events), `retry:` (decimal `u32` only), and
  the blank-line dispatch rule (a blank line without data resets event type).
- Split JSON is handled at the transport level: tests feed a JSON object split
  across chunks and across multiple `data:` lines and parse the joined data
  with `serde_json`. JSON parsing itself remains the consumer's job.
- Early EOF: `finish()` returns `Err(SseError::Incomplete)` if a line is
  partial or an event has pending fields without its terminating blank line.
  Incomplete data is never emitted as a complete event.
- Strict rejection: invalid UTF-8, NUL byte, non-empty line without `:`,
  non-numeric/overflowing `retry`, oversized line/event. Unknown well-formed
  fields are ignored per SSE extension rules. A decoder that has failed is
  poisoned.

### `crates/pico-wire/src/http.rs` — bounded HTTP/1.1 response reader

- Async buffered reader (`HttpReader<R>`) for a response head and body.
- Fixed caps:
  - total head <= 16 KiB (`MAX_HEAD_BYTES`);
  - one header line <= 8 KiB (`MAX_HEADER_LINE_BYTES`);
  - <= 64 headers (`MAX_HEADERS`);
  - decoded body <= 512 KiB (`MAX_RESPONSE_BYTES`).
- Strict parsing: `HTTP/1.0` / `HTTP/1.1` status line with 3-digit code
  200–599 (1xx rejected), token header names, obsolete line folding rejected,
  bare CR/LF in head rejected, control characters rejected.
- Framing: `Content-Length` values must be decimal, consistent when repeated,
  and <=512 KiB (rejected during head parse); `Transfer-Encoding` must be
  exactly `chunked` and is rejected when combined with `Content-Length`;
  chunk sizes are bounded hex with a 1 KiB chunk-line limit, checked against
  remaining 512 KiB budget before reading data, followed by a mandatory CRLF;
  trailers are bounded by the same header caps; close-delimited bodies stop at
  EOF and are capped at 512 KiB.
- No automatic decompression: the HTTPS GET sends `Accept-Encoding: identity`,
  and a response with any non-identity `Content-Encoding` is rejected so the
  decoded-byte bound cannot be bypassed.

### `crates/pico-wire/src/tls.rs` — rustls 0.23 HTTPS client

- `TlsClient::new(Option<&[u8]>)` / `from_root_pem_file`: trust store is
  `webpki-roots` (observed 112 anchors) plus optional custom PEM roots loaded
  through `rustls-pemfile` (invalid PEM, empty bundle, invalid DER and a
  bundle over 256 KiB are rejected).
- Provider is always supplied explicitly with
  `ClientConfig::builder_with_provider(Arc::new(crypto_provider()))` and the
  test server uses the same explicit builder. `rustls` is compiled with
  `custom-provider`, so no implicit built-in provider can be used.
- Peer and hostname verification always on: `with_root_certificates` +
  `with_no_client_auth`; `ServerName` is derived from the URL host (DNS name
  or IP literal). There is no custom verifier or "dangerous" configuration
  API. Certificate validity uses rustls' default `TimeProvider` (system clock);
  incorrect-clock behaviour is not exercised by these tests (**unverified**).
- Bounds/timeouts: URL <= 8 KiB and visible ASCII; connect + TLS handshake
  capped at 5 s; request/response I/O capped at 30 s; caller-supplied total
  timeout wraps the operation. One bounded HTTPS GET; no redirects, no
  connection pool and no SSE streaming adapter yet.
- Request headers: `Host`, `User-Agent: pico-wire/0.1`,
  `Accept-Encoding: identity`, `Connection: close`.

### Tests and example

- 50 unit tests in `src/sse.rs` (20), `src/http.rs` (21), `src/tls.rs` (9),
  all offline and deterministic. TLS tests use an in-process `tokio-rustls`
  server on `127.0.0.1:0` with an `rcgen` 0.14.12 self-signed cert valid for
  `localhost`; no external network is touched.
- Covered TLS cases: successful handshake + bounded GET, chunked response,
  untrusted self-signed rejection, hostname mismatch (`127.0.0.1` against a
  cert valid only for `localhost`) rejection, invalid/empty custom roots, bad
  URLs (rejected before network), oversized HTTPS response rejection, and 100
  sequential local TLS round trips on a current-thread tokio runtime.
- `examples/footprint.rs` constructs the client and prints provider + trust
  anchor count; used for linked-object inspection without `rcgen`/dev deps in
  the binary.

## Test results (real output)

Commands in the `wire` worktree with a shared `CARGO_TARGET_DIR`:

Default provider (`ring`):

```
$ cargo test -p pico-wire
running 50 tests
...
test result: ok. 50 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.79s
Doc-tests: 0 passed
```

Pure-Rust opt-in provider:

```
$ cargo test -p pico-wire --no-default-features --features rustcrypto
running 50 tests
...
test result: ok. 50 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.17s
Doc-tests: 0 passed
```

Both feature combinations pass the same 50 tests, including the local TLS
success and both certificate rejection cases.

### 100 sequential local TLS round trips

Measured on the unoptimized `test` profile (debug build), current-thread tokio
runtime, one fresh TCP connection + TLS 1.3 handshake per GET against the
in-process server on `127.0.0.1`, 200 response with a 33-byte JSON body.
`peak_rss_kib` is `/proc/self/status` `VmHWM` read at the end of the test;
`/usr/bin/time -v` was run on the same test binary.

| Provider | Loop elapsed | Per trip | VmHWM (test) | `/usr/bin/time -v` max RSS | Wall |
|---|---:|---:|---:|---:|---:|
| `ring` | 748.06 ms | 7.481 ms | 7972 KiB | 7716 KiB | 0.75 s |
| `rustls-rustcrypto` | 5121.65 ms | 51.216 ms | 10096 KiB | 9836 KiB | 5.15 s |

Caveat: these are debug-profile numbers, not release-profile latency. The RSS
figures include the test harness and the `rcgen` cert generator (which itself
uses ring); they are not a measurement of the production binary in the 95 MiB
VM or of the 33,554,432-byte cgroup limit. No target/board measurement was
done (**unverified** for target, cgroup and release latency).

## TLS provider investigation (observed, not assumed)

### Versions observed on the crates.io sparse index on 2026-12-20

- `rustls`: latest observed `0.23.49` (also `0.24.0-dev.4` pre-release exists
  on the index but was not used). Cargo resolved `0.23.49`.
- `tokio-rustls`: `0.26.6`.
- `ring`: `0.17.14` (resolved by `rustls/ring`).
- `aws-lc-rs`: latest observed `1.20.0`; **not built or tested**.
- `rustls-rustcrypto`: latest non-yanked observed `0.1.0-pre.0` (pre-release;
  `0.0.1-alpha` is marked yanked; no stable release observed). Cargo resolved
  `0.1.0-pre.0`; its index metadata declares `rust-version = "1.87"`.
- Dev-only: `rcgen 0.14.12` (`crypto`, `pem`, `ring` features),
  `serde_json 1.0.157`.
- `webpki-roots`: workspace pin `0.26` resolved `0.26.11`, which is a semver
  shim re-exporting `webpki-roots 1.0.12` (therefore both appear in the tree).

### Feature/tree observations

`cargo tree -p pico-wire -e normal --features ring` includes:

- `rustls 0.23.49` with features `custom-provider`, `logging`, `std`, `tls12`
  and `ring`; `ring 0.17.14` with `default`/`alloc`/`dev_urandom_fallback`;
- `tokio-rustls 0.26.6` with only `logging` and `tls12` (no default features,
  so no implicit `aws_lc_rs`);
- `rustls-webpki 0.103.17` built with the ring backend;
- no `aws-lc-rs`/`aws-lc-sys`.

`cargo tree -p pico-wire -e normal --no-default-features --features rustcrypto`
includes `rustls 0.23.49` with `custom-provider`, `logging`, `std`, `tls12`
(no ring feature), plus `rustls-rustcrypto 0.1.0-pre.0` with `std`, `tls12`,
`zeroize` and RustCrypto crates (observed: `aead 0.6.1`, `aes-gcm 0.11.1`,
`chacha20poly1305 0.11.0`, `ecdsa 0.17.1`, `p256 0.14.0`, `p384 0.14.0`,
`rsa 0.10.0`, `ed25519-dalek 3.0.0`, `x25519-dalek 3.0.0`, `sha2 0.11.3`,
`hmac 0.13.0`, `getrandom 0.4.4`). No ring and no `aws-lc-rs` in the normal
dependency graph. (The full `cargo tree -e features` view also shows ring from
the dev-dependency `rcgen`, which is test-only.)

`rustls 0.23.49`'s `Cargo.toml` maps its `aws_lc_rs` feature to
`dep:aws-lc-rs`, `webpki/aws-lc-rs`, `aws-lc-rs/aws-lc-sys` and
`aws-lc-rs/prebuilt-nasm`; its default features include `aws_lc_rs` and
`prefer-post-quantum`. The workspace and `pico-wire` use
`default-features = false`, so that native backend is not compiled here.
Whether aws-lc-rs builds cleanly with this toolchain or meets the device
footprint is **unverified**.

### Linked/native footprint observations

`ldd` on both release example binaries and both debug example binaries shows
only the C runtime/compiler runtime, with no OpenSSL or crypto shared library:

```
linux-vdso.so.1
libgcc_s.so.1 => /lib/x86_64-linux-gnu/libgcc_s.so.1
libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6
/lib64/ld-linux-x86-64.so.2
```

Unstripped debug `examples/footprint` binaries (no `rcgen` dependency in the
example):

| Provider | `nm | grep -c ring_core_` | `nm -C` lines matching `ring::` | `nm | grep -ci aws_lc` | Debug binary size |
|---|---:|---:|---:|---:|
| `ring` | 119 | 1837 | 0 | 24,457,128 bytes |
| `rustls-rustcrypto` | 0 | 0 | 0 | 36,276,864 bytes |

Debug **test** binaries: the default `ring` test binary has 119 `ring_core_`
symbols; the `rustcrypto` test binary has 51 `ring_core_` symbols because the
dev-only `rcgen` cert generator uses ring, while its provider references are
`rustls_rustcrypto` (519 demangled symbol lines) — the pure-Rust provider
of the rustcrypto opt-in experiment is confirmed ring-free in the example binary.

Release `examples/footprint` binaries built with the workspace release profile
(`opt-level = "z"`, `lto = true`, `codegen-units = 1`, `panic = "abort"`,
`strip = true`):

- ring: 1,011,712 bytes; `ldd` as above; binary is stripped.
- rustls-rustcrypto: 1,002,088 bytes; `ldd` as above; binary is stripped.

Observed conclusion:

- `ring` 0.17.14 statically embeds native C/assembly objects
  (`ring_core_0_17_14_*` symbols include AES/ChaCha/poly1305 assembly
  routines, compiled via `cc 1.15.0`). It is **not** a strict no-native-code
  dependency under spec §1, even though it is statically linked and `ldd`
  shows no crypto shared library.
- `rustls-rustcrypto` 0.1.0-pre.0 (rustcrypto opt-in experiment) is pure Rust in the normal dependency graph
  and passes the same 50 tests, including a full local TLS handshake + GET
  and certificate/hostname rejection, with zero `ring_core_`/ring/aws-lc
  symbols in the example binary. It is a pre-release with no independent
  security review observed by this work; performance and side-channel review
  are **unverified**, and its debug 100-trip loop was ~6.8× the ring debug
  time in this test.
- `aws-lc-rs` is the rustls default upstream and maps to native
  `aws-lc-sys`/prebuilt NASM, but was not built or measured here.

## Chosen provider and why

The crate's default feature is `ring` (`default = ["ring"]`); the pure-Rust
`rustcrypto` provider is an opt-in experiment selectable with
`--no-default-features --features rustcrypto`. Both install their provider
explicitly via `builder_with_provider`; neither ever disables peer or hostname
verification.

Rationale (updated 2026-12-22, Addendum v13): `ring` is the audited, maintained
provider resolved by rustls 0.23.49 and the standard choice for security-critical
TLS; it passes all tests and is substantially faster and lower-RSS in the local
100-trip debug measurement. `rustls-rustcrypto` is proven usable for the same
local TLS flow and gives a pure-Rust option, but the only observed version is
`0.1.0-pre.0` (pre-release) with no independent security review, so it remains
experimental/opt-in rather than the default.

Consequence for the dependency-policy decision: under the 2026-12-22 policy, the
default `ring` build links native C/assembly, which is allowed for
well-maintained, security-critical dependencies. The earlier "strict Rust" claim
is retired; the rustcrypto opt-in experiment remains available for
size/portability tests and still requires review before any production claim.

## Blockers / not done in this scope

- Earlier strict-Rust claim retired by the 2026-12-22 policy (ring links native
  C/assembly, now allowed for security-critical deps); rustls-rustcrypto stays
  pre-release/unreviewed as an opt-in experiment; ADR 0001 is owned elsewhere.
- No target-device or 95 MiB VM / cgroup measurement; only host debug-test
  elapsed/RSS and release binary sizes were measured.
- No live endpoint smoke test, no connection pool/idle limits, no DNS fault or
  cancellation loop, no incorrect-system-clock / expired-root-bundle test
  (P1.3 remaining items), and no release-profile latency benchmark.
- No HTTP/2, redirects, decompression or full SSE-over-HTTP streaming adapter;
  scope was the bounded head/body reader and incremental SSE decoder.