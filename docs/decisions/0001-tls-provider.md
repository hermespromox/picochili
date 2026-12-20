# ADR 0001 — TLS provider and strict Rust boundary

- Status: proposed (Phase 1 decision point)
- Date: 2026-12-20

## Context
Spec §1 requires peer + hostname verification, trusted roots, correct clock handling,
independent review, and a strict build where no native code is linked beyond the
kernel/ABI/libc/compiler runtime. Candidate provider: `rustls` 0.23 with either
`ring`, `aws-lc-rs` (native assembly/C) or a RustCrypto provider (pure Rust).

## Decision (proposed)
Measure both `aws-lc-rs`/`ring` and a RustCrypto-based provider against the same
100-turn TLS workload on the 95 MiB guest and the named board. Publish peak cgroup
memory, latency and linked-object inventory for each. Never disable verification.

## Consequences
Until a pure-Rust provider passes the round-trip gates, the strict claim is unresolved
and a native-backend build is experimental only.
