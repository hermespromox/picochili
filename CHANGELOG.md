# Changelog

## 0.4.2 — 2026-12-29

- `picochili setup` no longer silently disables the terminal tool: the wizard
  default now matches `Config::default()` (`tools.terminal.enabled = true`),
  interactively (`[Y/n]`) and non-interactively (unset
  `PICOCHILI_ENABLE_TERMINAL` -> enabled; explicit `0/false/no/off` ->
  disabled). Web and SSH defaults stay off.
- Tests cover both non-interactive paths.

## 0.4.1 — 2026-12-29

- **AIDV is now an LLM reasoning mode, not a message interceptor**: free text in
  AIDV mode always goes through the normal LLM turn (usual tools, memory,
  subagents, delivery path); the AIDV protocol (Ask → Itemize → Do → Verify,
  confirmation gates, free-text interpretation) is injected into the turn's
  system prompt (`TurnExtras.extra_system`, `aidv_prompt.rs`) with a short
  active-mission status block.
- **AIDV tools for the main agent**: `aidv_status`, `aidv_start`,
  `aidv_contract`, `aidv_tickets`, `aidv_run`, `aidv_verify`, `aidv_report`
  let the LLM drive the deterministic AIDV engine (journal, contract, gates,
  tickets, parallel Do, verify) from its normal turn; mutating tools are
  disabled in write-denied turns.
- Fixes the silent-reply failure when the intercepting flow hit the repository
  requirement (`AIDV: ...` errors never delivered).
- Docs: `docs/aidv-mode-design.md` rewritten for the reasoning-mode design.

## 0.4.0 — 2026-12-29

- **AIDV pivot — autonomous software-development mode** (Ask → Itemize → Do →
  Verify). Deterministic engine `pico-aidv` (versioned contract, ticket DAG,
  mission/ticket state machine, evidence verification bound to contract
  revision + candidate SHA, replayable JSONL journal), persistent mission store
  with torn-tail recovery, typed git ops with per-ticket worktrees, fail-closed
  `bwrap` sandbox check runner, and the `pico-aidv-run` orchestration facade
  (`MissionService`: `start_mission`, `run_ticket`, `run_ticket_with_coder`,
  `verify_mission`, `auto_ask`, `auto_itemize`, `auto_run_tickets`,
  `auto_run_tickets_parallel`, `report`, gates `record_contract`/`record_tickets`).
- **LLM protocol (deterministic prompts + tolerant JSON parsers)**: Ask
  questions, contract, ticket itemization, Coder "files" protocol (`LlmCoder`),
  and a consultative independent Verify advisory (`advisor`). The final
  decision always stays with the engine.
- **Telegram mode AIDV**: `/aidv` toggles the persistent mode, then a natural
  conversation drives the mission (questions asked one by one, "oui/yes" to
  confirm gates, any other text = revision request). `/aidv off`, `/aidv model`
  (per-phase model overrides per conversation stored in `models.json`,
  precedence conversation → `[aidv.models]` config → default), `/feature`,
  `/aidv answer|draft|confirm|reject|run`, and the read-only
  `/aidv list|show|tickets|verify|report`.
- **Per-phase models**: `[aidv.models]` (`ask`, `itemize`, `do`, `verify`) and
  per-conversation overrides; each phase runs through its own runner.
- **Parallel Do**: ready tickets run in parallel waves (one thread + worktree +
  branch per ticket), serialized journal writes, chained bases on accepted
  dependency SHAs, mission-level evidence on the integrated SHA, then verify.
- **CLI**: `picochili aidv chat <text>` (natural conversation without
  Telegram), `picochili aidv report <id> [--sha]`, plus the existing read-only
  inspection commands.
- **English AIDV layer**: prompts sent to LLMs, bot messages, CLI replies,
  docs and code comments are now in English (intent keywords accept FR + EN).
- **PC-A01 (partial)**: default agent identity/prompts recast as a software
  development agent, and `document_read` is no longer exposed outside the
  `workstation` preset.
- Docs: `docs/picochili-aidv-v1.md` (RFC), `docs/aidv-mode-design.md`,
  `docs/aidv-status.md`, `docs/aidv-a01-tool-inventory.md`.

## 0.3.6 — 2026-12-24

- **Updater health check robustness**: retries the staged binary `--version`
  spawn for a short window on Linux `ETXTBSY` (fresh rename race seen in CI)
  before rolling back, so a flaky exec no longer aborts an otherwise valid
  update.

- **fix(updater): large release assets (> 512 KiB) can be downloaded**: the
  HTTP response reader hard-capped bodies and `Content-Length` at 512 KiB even
  when the client configured a larger `HttpLimits::response_max`, so
  `/update` / `update --apply` failed with `network payload too large: HTTP
  response body exceeds 512 KiB` on the ~7 MiB asset. The reader now honours
  the client's configured cap (default remains 512 KiB for normal requests;
  the updater keeps its 16 MiB cap) and the head `Content-Length` check is
  applied against that configured cap. Verified with a live `update --apply`
  downloading the published x86-64 v0.3.5 asset (7,408,064 bytes, checksum OK,
  health check OK).

## 0.3.5 — 2026-12-24

- **Default tools enabled**: `[tools.terminal]` and `[tools.web]` are now
  enabled by default (`shell = true` for terminal; every terminal call still
  requires owner approval, workspace-confined cwd, cleared env, timeout and
  output cap; `web_fetch`/`web_search` keep the SSRF guard). Existing configs
  keep explicit `enabled = false`. `picochili setup` writes explicit
  `enabled = true/false` for both sections so setup answers are preserved.

## 0.3.4 — 2026-12-24

- **`/update` now updates**: Telegram/generic channels and TUI `/update`
  apply the latest release when a newer one exists (same verified apply as
  `/update apply`: checksum, `.previous` backup, atomic replace, health check,
  rollback); already up-to-date replies `up-to-date, nothing to do`.
  `/update check` remains read-only. After a successful chat apply, the
  daemon cleanly shuts down and re-execs the freshly installed binary in place
  (same PID and argv), so `/version` immediately reports the new release like
  Hermes; CLI/TUI applies still require a manual restart.

## 0.3.3 — 2026-12-23

- **Chat `/update apply`**: Telegram/generic channels and the TUI accept
  `/update apply` (alias `--apply`) to explicitly run the verified upgrade
  (SHA256SUMS check, atomic replace, `.previous` backup, `--version` health
  check, rollback on failure); `/update` stays a read-only check. The reply
  reminds that the daemon must be restarted to hand off to the new binary.

## 0.3.2 — 2026-12-23

- **Opt-in terminal shell mode**: `[tools.terminal] shell = true` runs the
  `terminal` tool command through `/bin/sh -c` (pipes, redirections, expansion,
  `&&`) for Hermes-like workflows while keeping owner approval, workspace-
  confined cwd, cleared environment, timeout and bounded output; timeouts now
  kill the whole child process group. Disabled by default; the argv allowlist
  mode is unchanged. Minimal static binary grew 5,989,616 -> 6,001,904 bytes
  (+12,288 B, under the 7 MiB budget).

## 0.3.1 — 2026-12-23

Pre-release audit hardening plus native on-demand observability, still within
the 64 MiB minimal-profile contract (static x86-64 musl minimal binary
5,989,616 B, under the 7 MiB budget; QEMU 64 MiB no-swap idle RSS median
5,232 KiB over 3 runs against the 6 MiB budget; workspace tests 1292 passed /
0 failed / 1 ignored).

- **Observability**: `status` tool and Telegram `/status` report on-demand
  `/proc` RSS, peak RSS, system `MemAvailable`, CPU time, uptime, active
  subagents and retained provider usage; unknown values stay `null`. Status
  and usage are scoped to the requesting owner+session, snapshots carry PID
  start ticks to reject PID reuse, and the operator CLI aggregates.
- **Updater**: follows bounded HTTPS redirects (GitHub release downloads no
  longer fail with HTTP 302), refuses non-HTTPS/dot-dot targets, and bounds
  the `--version` health check with kill + rollback.
- **Telegram**: handler dispatch happens before dedupe/offset persistence (an
  update is no longer lost when a handler fails), approval state is bounded to
  the 64-entry queue, callback labels (`ap:`/`dn:`) must match the stored
  action, and the turn slot is reserved before attachments are persisted.
- **Tools and memory**: symlink aliases to secret names are denied after
  canonicalization; `git_diff`/`git_status` ignore repository `diff.external`,
  textconv and fsmonitor; `memory forget` rebuilds the semantic index empty,
  filters tombstoned hits and scrubs forgotten turns from replayed context.
- **CI and distribution**: QEMU gate builds a static musl minimal binary and
  fails on gate errors; minimal (7/6 MiB) and distributed default-profile
  asset (8/7 MiB) size budgets are separate and enforced in the release
  workflow; QEMU idle-RSS baseline recorded.

## 0.3.0 — 2026-12-23

Parity backlog (issues #1–#28) merged: the agent is now operable from Telegram,
the TUI and the Web UI with durable agents, scheduled/background work, memory
controls, tool/skill registries and safe upgrades — still within the 64 MiB
minimal-profile contract (host release binary 7,259,856 B, under the 7 MiB
x86-64 budget; workspace tests 1274 passed / 0 failed / 1 ignored).

- **Telegram interaction (PC-01..08)**: typing/activity heartbeat, streamed
  replies with bounded tool progress (`/verbose`, `/streaming`), typed command
  registry (`/start`, `/help [topic]`, `/version`, `/new`, `/reset`, `/resume`,
  `/model`, `/think`, `/usage`, `/stop`, `/cancel`, `/queue`, `/steer`,
  `/sessions`, `/rename`, `/retry`, `/undo`, `/compact`, `/voice`, `/send`),
  inline-keyboard approvals and clarifications, inbound/outbound media.
- **Agents (PC-09..14)**: durable non-blocking agent-run registry, stop /
  steer / continue by run ID, scoped child toolsets, provider/workspace
  isolation and approval routing, atomic shared resource accounting,
  `/agents` supervision in Telegram/TUI/Web UI, named versioned agent profiles.
- **Autonomy (PC-15..19)**: `/goal` with criteria and budgets, `/background`
  and `/btw` tasks with notifications, versioned task step checkpoints with
  reconciliation, `/cron` schedules, compact workflow DAGs and the paged
  `/tasks` board.
- **Memory, tools and skills (PC-20..26)**: automatic bounded compaction with
  pinned facts and `/compact`, `/memory` show/search/add/edit/forget,
  `/skills` list/show/diff/approve/rollback/run, opt-in bounded reflection,
  tool registry with `/tools` and bounded declarative pipelines,
  `content_search` / git helpers / approved presets, versioned skill manifest
  registry with checksums.
- **UX and distribution (PC-27..28)**: dashboard views and redacted
  `/debug local`, `minimal`/`standard`/`workstation` profiles, safe
  `picochili update --check|--apply|--rollback`, regression-gate workflow.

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
