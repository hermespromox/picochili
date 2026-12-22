# ADR 0001 — TLS provider and dependency boundary (superseded)

- Status: **Superseded (2026-12-22) — `ring` is the `pico-wire` default TLS provider; pure-Rust `rustcrypto` is opt-in experimental.** The earlier pure-Rust default decision (2026-12-21) is retained below as historical evidence and measurements.
- Date: 2026-12-20 (decision point); measured outcome 2026-12-21; superseded 2026-12-22 (Addendum v13)
- Evidence collected: 2026-12-20 from crates.io API, docs.rs for `rustls 0.23.49`, and repository files at the commits noted below. Unverified claims are marked explicitly.

## Superseding decision (2026-12-22, Addendum v13)

The dependency policy changed: PicoHermes code stays 100% Rust (`#![forbid(unsafe_code)]`)
and ships as a single standalone binary, but third-party crates may use C/assembly when
they are well-maintained, security-critical and standard (rustls + ring, russh + ring).
Audited/maintained dependencies are preferred over language purity; unaudited or exotic
native dependencies remain refused.

- **`pico-wire` default: `ring` (`default = ["ring"]`).** `ring` is the audited, maintained
  provider resolved by `rustls 0.23` and is the standard choice for security-critical TLS;
  it uses native C/assembly internally, which is now explicitly allowed.
- **`rustcrypto` is opt-in experimental:** kept for size/portability experiments via
  `--no-default-features --features rustcrypto`. It remains pre-release (`0.1.0-pre.0`)
  and unaudited; it is not the default. The two provider features are mutually exclusive.
- Verification is still never disabled, and `--locked` builds are retained.
- The evidence table, measurements and open items below are historical records of the
  2026-12-20/21 evaluation; pure-Rust measurements are re-labeled as the
  **rustcrypto opt-in experiment**.

## Context

Spec §1 requires all shipped agent logic and bundled application dependencies to be Rust, with no embedded Python, Node, SQLite C engine, OpenSSL, native crypto backend or external helper executable in the strict build. Kernel, firmware, platform ABI, system libc and compiler runtime are outside the boundary. Any assembly or native exception must be documented explicitly and disqualifies a strict claim until resolved.

TLS also has hard security requirements: peer and hostname verification, trusted roots, correct clock handling, and independent security review. **Verification must never be disabled to pass a gate.** If the only acceptable backend uses native code, the blocker must be published and the strict build kept experimental; a separately labeled native-backend build may support development.

`rustls 0.23` (current stable line checked: `0.23.49`, published 2026-12-11) does not ship crypto itself; it takes a `CryptoProvider`. Its `CryptoProvider` docs list two built-in providers:

- `rustls::crypto::aws_lc_rs::default_provider` — behind feature `aws_lc_rs`, **enabled by default**.
- `rustls::crypto::ring::default_provider` — behind optional feature `ring`.

`0.23.49` default features are `aws_lc_rs`, `logging`, `prefer-post-quantum`, `std`, `tls12`. The `prefer-post-quantum` feature also enables `aws_lc_rs`. Therefore a default-feature `rustls` dependency pulls native code; the strict build must set `default-features = false` and install an explicit provider. The `custom-provider` feature exists to prevent implicit use of a built-in provider. A `0.24.0-dev.4` prerelease exists on crates.io (2026-12-18) and was not selected or evaluated.

The workspace currently pins `rustls = { version = "0.23", default-features = false }` in the root manifest; `pico-wire` does not yet add a TLS dependency or provider, and no benchmark has been run.

## Evidence: rustls 0.23 providers observed on 2026-12-20

| Crate / provider | Version checked (published) | License | Native C/assembly? | Status and caveats |
|---|---|---|---|---|
| `rustls` | `0.23.49` (2026-12-11) | `Apache-2.0 OR ISC OR MIT` | Protocol crate is Rust; provider determines crypto implementation. Default features select native `aws-lc-rs`. | Maintained; latest stable 0.23.49. Use `default-features = false` and explicit provider. |
| `aws-lc-rs` (rustls built-in, default) | `1.20.0` (2026-12-12); `aws-lc-sys` `0.48.0` | `ISC AND (Apache-2.0 OR ISC)` | **Yes — C and assembly.** `aws-lc-sys` is AWS-LC (based on BoringSSL/OpenSSL); features include `bindgen` and `prebuilt-nasm`. | Mature default, FIPS path; incompatible with strict no-native boundary. |
| `ring` (rustls built-in, optional) | `0.17.14` (2025-03-11) | `Apache-2.0 AND ISC` | **Yes — C and `.S` assembly.** `BUILDING.md` states the build assumes a C/C++ compiler that builds `.S` assembly sources for ARM/AArch64/x86-64 (Visual Studio/clang on Windows). | Widely used; incompatible with strict no-native boundary. Latest release checked is 0.17.14. |
| `rustls-rustcrypto` | `0.1.0-pre.0` (2026-11-09) | `MIT OR Apache-2.0` | **No C/assembly found in `src/`.** README calls it a pure-Rust provider using RustCrypto primitives; source scan found no `asm!`, `global_asm!`, `cc::` or `extern "C"` in `src/`. A `build.rs` exists only in `validation/local_ping_pong_openssl` (OpenSSL interop test), not in the provider crate. | **Pre-release**; README warns `USE THIS AT YOUR OWN RISK! DO NOT USE THIS IN PRODUCTION`. Lists 9 cipher suites (TLS 1.2/1.3 ECDHE/TLS13 with ECDSA/RSA and AES-GCM/ChaCha20), calls itself incomplete, and notes neither rustls nor RustCrypto crates are formally verified/FIPS-certified. MSRV 1.87. |
| `rustls-pure` | `0.15.6` (2026-11-30) | `MIT` | README: no C, no assembly, no ring/aws-lc-rs even in tests; `#![forbid(unsafe_code)]` in provider. Dependencies are RustCrypto/`ml-kem` crates; README states CPU instructions are selected at runtime in Rust. Not independently audited here. | Pure-Rust alternative, but **TLS 1.3 only and no RSA signature verification** (ECDSA P-256/P-384 or Ed25519 chains only). README explicitly says it is **not suited to a client connecting to arbitrary public websites** and has **not had an outside security audit**. Repo created 2026-11-18; young, small project. |
| `rustls-graviola` / `graviola` | `0.4.6` (2026-12-04) | `Apache-2.0 OR ISC OR MIT-0` | **Yes — inline assembly.** Graviola README says no C compiler/assembler tooling is needed, but it incorporates s2n-bignum assembler routines; source contains `core::arch::asm!` in `graviola/src/low/aarch64/` (and x86_64). | x86_64/aarch64 only with required CPU features (x86_64: aes, ssse3, avx, avx2, adx, bmi2, pclmulqdq); very new. Not "no assembly"; fails strict claim unless the assembly exception is accepted and documented. |
| `ic-rustls` / `IronCrypto` | `0.11.0` (2026-12-16) | `AGPL-3.0-or-later` | Metadata claims pure-Rust (not independently verified here). | Strong copyleft license (AGPL) and very new (repo created 2026-09); not shortlisted without legal/security review. |
| `rustls-provider-libcrux-pq` | `0.1.1` (2026-10-16) | `MIT OR Apache-2.0` | Built on libcrux crates; not audited here. | Only two releases (0.1.x), MSRV 1.94; niche/post-quantum focus; not shortlisted at this stage. |
| `boring-rustls-provider` | `5.0.1` (2026-06-18) | (not checked) | **Yes — BoringSSL native.** | Not compatible with strict boundary; not shortlisted. |

Crates.io search also surfaced wrapper/proxy crates (`typeduck-codex-utils-rustls-provider`, `zerobox-utils-rustls-provider`); these are application support packages, not independent providers, and were not evaluated.

## What "no native code" would require

1. Depend on `rustls 0.23` with `default-features = false` (no `aws_lc_rs`, no `ring`, no `fips`, no `prefer-post-quantum`), enabling only features actually needed (at least `std`; `tls12` only if an endpoint requires it). Build configs with `ClientConfig::builder_with_provider(...)` or install one explicit process default via `CryptoProvider::install_default()`; consider `custom-provider` so no built-in provider can be selected implicitly.
2. Use a provider whose implementation and transitive crypto dependencies require no C compiler, assembler, `cc` build script, `asm!`/`global_asm!`, or `ring`/`aws-lc-sys`. On current evidence the only candidates are `rustls-rustcrypto` and `rustls-pure` (each with material caveats above); `rustls-graviola` still contains assembly and is not strict-clean.
3. Preserve verification: trusted root set (`webpki-roots` bundled Mozilla roots or explicitly configured private CA such as a private monitoring CA), hostname verification through rustls/webpki, correct system-clock handling, and tests for expired roots/wrong clock/invalid certificates. Never use an accept-all verifier, and never disable verification or hostname checks for a gate.
4. Produce a per-target dependency and linked-object inventory: `cargo tree`/`cargo metadata`, build in a clean environment without a C compiler/assembler to expose native build scripts, inspect sources/dependencies for inline assembly, and record linked objects/symbols. Check both the x86_64 reference VM and the named board.
5. Obtain independent security review of the selected provider and its crypto primitives, as Spec §1 requires. Neither pure-Rust candidate documents an external audit; `rustls-rustcrypto` explicitly warns against production use, and `rustls-pure` explicitly says it has not had an outside audit and omits RSA certificate verification.

## Decision point (Phase 1)

**At the Phase 1 decision point no provider was selected by this ADR.** Phase 1 (P1.2–P1.4) was to evaluate the candidates against the same bounded HTTPS/SSE workload on the 95 MiB reference guest and the named board, then choose one provider or record a blocker. Measurements and linked-object evidence were designated for `docs/reports/p1-tls.md`. The measured outcome on 2026-12-21 adopted `rustcrypto` as the default with the review caveat still open; that pure-Rust default was **superseded on 2026-12-22** in favor of `ring` (see the superseding decision above).

The Phase 1 report must include, per candidate:

- 100 consecutive mock TLS turns and one real-endpoint smoke test (including the certificate chain type actually presented by the real endpoint: RSA-signed chains are a known gap for `rustls-pure`);
- certificate rejection fixtures (expired, wrong hostname, untrusted/expired roots), wrong-clock tests and cancellation;
- peak cgroup memory, latency, binary/dependency size and linked-object inventory;
- evidence of whether any C compiler/assembler/`asm!` was used, and whether any native exception exists.

Selection gate: maintained provider, compatible license and attribution, required certificate-chain/suite coverage, no native C or assembly, acceptable memory/latency, and a credible path to the required independent security review. Until that review and the real-endpoint check pass, the strict claim remains unresolved.

## Measured outcome (2026-12-21) — rustcrypto opt-in experiment (historical)

> Policy-change note (2026-12-22): these results were measured when the rustcrypto provider was the default. That default is superseded by `ring`; the results are retained as the **rustcrypto opt-in experiment** (select with `--no-default-features --features rustcrypto`).

`crates/pico-wire/Cargo.toml` set `default = ["rustcrypto"]` at that time; `ring` was an optional non-default feature selected with `--no-default-features --features ring`. The `tls.rs` public API is unchanged.

Verification on branch `feat/tls-rust` with a shared `CARGO_TARGET_DIR` (`--locked`):

- `cargo test --workspace`: **573 passed, 0 failed, 1 ignored** across 51 test binaries. `pico-wire` unit tests: **142 passed** including `tls::tests::provider_is_compiled_in`, certificate/hostname rejection cases and `hundred_sequential_local_tls_round_trips`; `picohermes` `tests/e2e.rs`: **11 passed**.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean. `cargo fmt --all --check`: clean.
- `cargo build --release --locked --bin picohermes`: succeeded (52.0 s); release binary **3,228,072 bytes (~3.08 MiB)**, dynamically linked only to `libgcc_s` and `libc`.
- Dependency inventory (`cargo tree -p pico-wire -e features,normal,build --locked`): **no `ring`, `aws-lc`, `openssl`, `cc` or other C/assembly crate in the pure default tree.** A plain `cargo tree -p pico-wire -e features` also visits `ring v0.17.14`/`cc v1.15.0` solely through the **dev-dependency** `rcgen 0.14` (`features = ["crypto", "pem", "ring"]`) used to generate test certificates; it is not a normal or build dependency and is absent from the release binary (`grep -c ring` in release build log = 0).
- Latency note: debug `tls::tests` (including 100 sequential local TLS round trips and rejection fixtures) finished in **5.37 s**; no new latency regression observed in workspace/e2e runs. No live public-endpoint latency benchmark was run in this task.

Remaining caveats from the evidence table still apply: `rustls-rustcrypto 0.1.0-pre.0` is pre-release, unaudited, and not production-recommended by its authors; the strict claim remains subject to the independent security review required by Spec §1.

## Consequences

> Historical consequences from the 2026-12-20/21 pure-Rust policy. The 2026-12-22 superseding decision replaces the ring/aws-lc exclusion: `ring` is now the default; `aws-lc-rs` remains non-selected; pure-Rust candidates remain experimental/opt-in.

- Default `rustls` features are not acceptable for a controlled provider build; they select native `aws-lc-rs`.
- `ring` and `aws-lc-rs` are excluded from the strict build. They may be used only in a separately labeled development/native-backend build, never as a silent fallback and never with verification disabled.
- `rustls-graviola` is not strict-clean because it contains inline assembly despite needing no C toolchain.
- `rustls-rustcrypto` (pre-release, incomplete suites, production warning) and `rustls-pure` (TLS 1.3 only, no RSA certificate chains, unaudited) are research candidates only, not approved dependencies. If neither passes the Phase 1 gate or the independent review, publish the blocker and keep the strict build experimental.
- No code, dependency or Cargo.lock change was made by the original ADR; the setting was later changed to `default = ["rustcrypto"]` (2026-12-21) and then to `default = ["ring"]` (2026-12-22).

## Unverified / open items

- "Pure Rust" claims for `rustls-rustcrypto`, `rustls-pure`, `ic-rustls` and libcrux come from crate metadata/README and source scans, not an independent audit or binary-level inventory; transitive dependencies still need per-target verification.
- No real endpoint certificate chains were tested for this ADR; RSA-chain compatibility, private-CA chains, and post-quantum group negotiation are unknown until Phase 1.
- Crate versions and publication dates are as observed on crates.io on 2026-12-20; a later release could change features or licensing.
- The optional host-monitoring extension's supported API version and permissions are still to be pinned in P6.1; this ADR only requires verified TLS/private CA handling for probes.
- `docs/reports/p1-tls.md` is the designated measurement record and did not exist at the time of writing.