# PicoChili v1 compatibility matrix

> **Status note (v0.2.2, 2026-12-23):** the tables below are the historical v1
> baseline contract and are retained for reference. The v0.2.x tree now ships
> features that v1 listed as follow-up/unsupported: Telegram `/update`,
> `picochili update --check|--apply|--rollback`, safe capability profiles
> (`minimal`/`standard`/`workstation`, see `docs/DISTRIBUTION.md`), TUI,
> optional Web UI, MCP, hooks/plugins, surgical sub-agents, native SSH,
> Anthropic/Gemini/Bedrock providers, persistent tasks, orchestration, browser
> automation/CDP, A2A, voice, document extraction and additional channels.
> Those are opt-in/config-gated; TLS verification and the no-mandatory
> Python/Node/browser runtime rule are unchanged. "Unsupported" below means
> "not part of the v1 baseline", not necessarily absent from v0.2.2.

**Rule for this project:** upstream Hermes is a **behavioral reference only**; the Lumio Rust port is a **comparison only**. PicoChili **never writes to a live Hermes home**. PicoChili makes **no upstream plugin or CLI compatibility promise**. V1 is a compatible subset defined by the PicoChili spec, not a drop-in Hermes replacement.

Pinned references (retrieved 2026-12-20, see `docs/pinned-references.md`):

- `NousResearch/hermes-agent` at `4d7a63f2cf6ccba9cb480e1274bfb8dc1fad29f8` (`main`)
- `Lumio-Research/hermes-agent-rs` at `9a145877cacfde43efa07115536b71c51344de75` (`main`; its README pins its own baseline to older Nous `v2026.4.13`, commit `1af2e18d408a9dcc2c61d6fc1eef5c6667f8e254`)

## CLI commands

| V1 supported subset | Follow-up | Unsupported / not promised |
|---|---|---|
| `picochili doctor`; `run --prompt "..."`; `daemon --config /etc/picochili/config.toml`; `status --json`; `sessions list`; `import-hermes --from <copy> --dry-run` (and explicit `--apply`); `skills diff <pending>`; `skills approve <pending>`; `probe --host <alias> --once`. Machine-readable errors; credentials never printed. Exit codes: 0 success, 2 usage/config, 3 policy denial, 4 upstream unavailable, 5 resource limit, 6 storage/recovery fault. Local Unix socket owned by daemon; offline commands take the same exclusive lock. | Implemented in v0.2.x beyond v1: `tui`, `tasks`, `memory`, `voice`, `auth`, `import-openclaw`, `update --check|--apply|--rollback`, `setup`, `/debug local` in TUI, named capability profiles. Controlled SSH diagnostics (Phase 8, opt-in) implemented as `ssh_exec`. | Upstream `hermes` CLI command set or aliases; upstream flags/output formats; plugin-provided CLI commands; arbitrary shell execution; operating on a live Hermes installation in place. |

## Configuration

| V1 supported subset | Follow-up | Unsupported / not promised |
|---|---|---|
| TOML with `schema_version = 1`; sections/keys from Spec §5: `data_dir`, `workspace`, `[provider]` (`kind = "openai-compatible"`, `base_url`, `model`, `key_file`, `context_tokens`, `reserve_output_tokens`), `[telegram]` (`token_file`, `owner_id`, `chat_id`), `[limits]`, and `[[hosts]]` (`alias`, `url`, `node`, `ca_file`, `token_file`, `interval_secs`, `failures_to_open`, `successes_to_close`). Unknown keys rejected. Secrets loaded from restrictive files; tokens kept out of argv, URLs, logs, traces, diagnostics. Placeholder endpoints rejected in production. Missing provider key disables model turns while monitoring stays active. Fail closed on missing identity configuration. Runs as unprivileged user. | New optional keys/schema migration only via a spec revision and tested migration. | Upstream `~/.hermes/config.yaml`, `cli-config.yaml`, YAML config, `.env` plugin configuration, or plugin YAML; reading/writing a live Hermes home as PicoChili state; environment-driven plugin config as a compatibility surface. |

## Memory and skills format

| V1 supported subset | Follow-up | Unsupported / not promised |
|---|---|---|
| **Memory:** `MEMORY.md` and `USER.md` with separate scopes; explicit add/replace/remove; revision checks; atomic writes; **8 KiB default cap each** (Spec P4.1 — note upstream Nous defaults are 2,200/1,375 chars); confirmation required for durable model-proposed edits; corrections never silently truncated. **Skills:** disk catalog of `SKILL.md` files with YAML frontmatter (`name`, `description`) and body; catalog excerpts paged (8 KiB catalog excerpt / 32 KiB active body limits); bodies read on demand; references resolved below the skill directory; malformed metadata rejected; unsupported dependencies reported; imported scripts never auto-run. **Skill evolution:** model may propose a procedure after a successful task; pending diff; owner approval creates a version; rollback restores previous version; skills cannot change tool policy. **Import:** `import-hermes` dry-run by default, explicit apply, manifest, conflict report, rollback; copies approved Markdown only; ignores credentials, plugin code, symlinks and executable assets; never silently drops unsupported content; imported identity/skills stay inactive until reviewed. | Vector search; full Hermes SQLite database migration; richer skill metadata if added by spec revision. | Upstream plugin memory providers (Honcho/etc.), upstream `state.db` import/migration, upstream plugin/hook skills, executable skill scripts, Python/Node-dependent skills, symlink or executable asset import, auto-running imported scripts, writing into a live Hermes home. |

## Provider endpoints

| V1 supported subset | Follow-up | Unsupported / not promised |
|---|---|---|
| OpenAI-compatible **Chat Completions** over bounded HTTPS with SSE streaming; one remote endpoint, plus one second tested endpoint; provider-neutral text/tool-delta/completion/usage events; text streaming and tool calls; bounded retries (≤2 before visible output/tool dispatch for eligible transient failures, jitter and `Retry-After` bounded by turn deadline; no retry on auth or malformed data); prompt/tool budgets as Spec §2. TLS verification with trusted roots and hostname/clock checks always enabled. Example config uses `base_url = "https://llm.example.invalid/v1"` as a placeholder. | Native protocols for other providers; multimodal inputs/outputs; additional endpoints after a recorded spec/test cycle. | Native Anthropic Messages, Bedrock, Vertex/Gemini, Codex Responses or other non-OpenAI adapters; model weights on-device; browser/Python/Node helpers; disabled certificate or hostname verification; unbounded response buffering; automatic compression initially (disabled by default). |

## Telegram

| V1 supported subset | Follow-up | Unsupported / not promised |
|---|---|---|
| Long polling for **one private chat**; match both numeric sender ID and chat ID before reading state or invoking a model; commands `/status`, `/cancel`, `/new`, `/resume`, `/help`; edited messages and groups ignored by default; persist accepted update and dedup key before advancing `getUpdates` offset; bounded batches; plain-text Unicode-safe chunks below Telegram limits; durable outbox with incident ID, attempts, next retry; 429 backoff; visible incident IDs and no exactly-once delivery claim; coalesce stale transitions into a timeline when connectivity returns. | Discord, multi-tenant routing, dashboard; broader chat types if approved later. | Multi-owner or multi-tenant routing; group processing by default; consuming edited messages as new turns; exactly-once delivery claim; upstream Telegram plugin behavior/formats; rich media/inline-keyboard parity promise; webhook mode as v1 requirement. |

## Host monitoring (optional extension)

| V1 supported subset | Follow-up | Unsupported / not promised |
|---|---|---|
| Read-only API token; verified TLS with configured private CA where needed; begin with node status and workload state; check every 30 s with 5 s overall timeout; track DNS, TCP, TLS, authentication, API health and workload health separately; missing metric = unknown; failed API never proves host power loss; state machine opens on third consecutive failure and resolves after two consecutive successes; 30-minute duplicate suppression preserving severity changes; templated alert with evidence regardless of model availability; sanitized bounded observations only; no paid model calls from deterministic checks. **Pinned API version and required permissions per endpoint are to be recorded in P6.1 and are not yet selected.** | Optional GPU/training metrics as external telemetry with freshness timestamps; controlled SSH diagnostics with pinned host keys/fixed templates (Phase 8, opt-in); remote MCP/delegated agents (Phase 8). | Restart, stop, snapshot, power-cycle, guest exec or any write operation; broader API usage; SSH shell; treating authentication failure as a host outage; bypassing TLS verification for self-signed endpoints. |

## Explicitly excluded from v1 (regardless of upstream features)

- Model weights, browser automation, Python, Node.js, arbitrary shell, embedded compiler on-device.
- Discord, multi-tenant routing, dashboard; vector search; full Hermes database migration.
- Remote MCP, delegated agents, controlled SSH actions, any power operation.
- Platform support claims beyond the named x86_64 reference VM and one named physical target; ARM64/RISC-V require separate validation.
- Shipped code from third-party crates: PicoChili code stays 100% Rust and ships as a single standalone binary; `#![forbid(unsafe_code)]` applies to PicoChili crates. Under the 2026-12-22 dependency policy (Addendum v13), well-maintained security-critical third-party crates may use C/assembly (notably `rustls` + `ring` for TLS and `russh` + `ring` for SSH). Unaudited/exotic native deps remain refused, as do embedded Python/Node, the SQLite C engine (e.g. Lumio's bundled `rusqlite`), OpenSSL, and native helper executables (see `docs/decisions/0001-tls-provider.md`).

## Upstream reference material — comparison, not compatibility contract

Nous upstream contains a much larger surface (plugins, hooks, 17+ platform adapters, many provider adapters, memory provider plugins, MCP, browser/Python tooling, an ambitious CLI, YAML config and SQLite `state.db`). None of that creates a v1 compatibility obligation. In particular, Lumio's Rust implementation uses `rusqlite`/bundled SQLite and `ring` (rustls 0.23 built-in provider); under the 2026-12-22 dependency policy `ring` is allowed for security-critical deps, but the bundled SQLite C engine keeps Lumio a behavioral comparison only rather than a wholesale import.