# Changelog

## 0.2.0 — PicoChili (2026-12-22)

**The project is now PicoChili** — *Small size. Serious heat.*

- Renamed from PicoHermes to PicoChili: crate, binary (`picochili`), environment
  variables (`PICOCHILI_*`), config/data paths (`/etc/picochili`, `/var/lib/picochili`,
  `~/.config/picochili`, `~/.local/share/picochili`), release assets
  (`picochili-<target>`), Docker image, installer and docs.
- Legacy `PICOHERMES_*` environment variables keep working with a deprecation
  warning (0.2.x line); legacy data/config directories are copied (never moved,
  never overwritten) by the migration helper — see `docs/MIGRATION.md`.
- New brand identity: chili pepper mascot, `assets/brand/` SVGs, web UI branding.
- AWS Bedrock is a first-class provider (SigV4-signed Converse API).
- `import-openclaw`, `picochili migrate`, benchmarks (`docs/BENCHMARK.md`) and the
  64 MB demo runbook (`docs/DEMO-64MB.md`).
- Unchanged: architecture, Rust crates, feature set, `import-hermes` for upstream
  Hermes data, MIT licence.

## 0.1.0 — PicoHermes (2026-12-22)

- First public release: single static binary, CLI/TUI/channels/tools/MCP/web UI,
  semantic memory, voice, A2A, SSH with approval, webhook HTTP server, release
  pipeline with cross-compiled artifacts.
