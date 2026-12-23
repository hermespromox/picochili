# Changelog

## 0.2.2 — 2026-12-23

- Default model for the `openrouter` setup preset is now
  `deepseek/deepseek-v4.1-flash-1214` (previously `openai/gpt-4o-mini`).
  Verified live: `PICOCHILI_PRESET=openrouter picochili setup --non-interactive`
  writes that model and a one-shot turn returns exit 0.
- Telegram command list registered with Bot API (`setMyCommands`): `/status`,
  `/cancel`, `/new`, `/resume`, `/help` now appear in the Telegram menu.

## 0.2.1 — 2026-12-23

- **Fix OpenRouter streaming**: OpenRouter repeats the terminal chunk
  (`finish_reason: "stop"` again, plus usage) after the first finish chunk; the
  stream assembler now records trailing usage and ignores the repeated
  completion instead of failing the turn with `stream event received after
  completion` (exit 4). Verified live against `api.openrouter.ai`
  (`openai/gpt-4o-mini`): plain prompt, arithmetic, tool-calling turn and
  persisted sessions all exit 0.
- Docs/site: benchmark numbers unified on the head-to-head harness, 64 MiB VM
  badge on the landing page hero, README reordered (install & quick start first),
  real terminal capture, stale statements removed.
- Repository hygiene: private host paths and internal host aliases removed from
  the working tree and from git history.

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
