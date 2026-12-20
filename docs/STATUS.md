# Status

_Last update: 2026-12-20 (spec rev 0.1). Nothing below is a benchmark claim; no resource gate has been run._

| Gate | State |
|---|---|
| P0.1 pinned reference commits | **DONE (2026-12-20)** — Nous `4d7a63f2cf6ccba9cb480e1274bfb8dc1fad29f8`, Lumio `9a145877cacfde43efa07115536b71c51344de75`; licenses, paths and Spec §7 checks in `docs/pinned-references.md`; v1 subset in `docs/compatibility-matrix.md` |
| P0.2 golden fixtures | TODO — no fixtures yet |
| P0.3 95 MiB VM image | blocked: needs target infrastructure |
| P0.4 baselines + negative control | TODO — `xtask` subcommands are stubs; no baseline measured |
| P1.1 CLI + doctor | in progress — skeleton only: `doctor` prints crate markers; `run`, `daemon`, `status` exit 2 as unimplemented; no gate claimed |
| P1.2 bounded HTTPS + SSE | in progress — crate marker only; `pico-wire` has no TLS/HTTP dependency and no tests yet |
| P1.3 DNS/TLS/cancel loops | TODO |
| P1.4 size vs speed profiles | TODO |

Strict Rust decision (rustls provider): **OPEN — no provider selected.** Evidence on `aws-lc-rs`, `ring`, `rustls-rustcrypto`, `rustls-pure`, `rustls-graviola` and other crates is in `docs/decisions/0001-tls-provider.md`; `aws-lc-rs`/`ring` (native C/assembly) and `rustls-graviola` (inline assembly) are excluded from the strict build, and the pure-Rust candidates are unapproved research candidates pending Phase 1 tests and independent security review. Verification must never be disabled. `docs/reports/p1-tls.md` is the required measurement record and does not exist yet.
