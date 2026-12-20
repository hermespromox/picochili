# Pinned upstream references (P0.1)

- Retrieval date: **2026-12-20 (UTC)**
- Method: `gh api repos/OWNER/REPO/commits/HEAD` and `git ls-remote https://github.com/OWNER/REPO.git HEAD refs/heads/main`, cross-checked to the same SHAs. Paths below were verified against each repository's recursive Git tree at the pinned SHA (not a moving branch).
- No upstream code was executed. Licenses and paths are as recorded in the repositories at the pinned commits.

## Pinned commits

| Repository | Default branch | Pinned commit SHA | Committer date (UTC) |
|---|---|---|---|
| `NousResearch/hermes-agent` | `main` | `4d7a63f2cf6ccba9cb480e1274bfb8dc1fad29f8` | 2026-12-20T19:44:32Z |
| `Lumio-Research/hermes-agent-rs` | `main` | `9a145877cacfde43efa07115536b71c51344de75` | 2026-07-08T05:12:08Z |

The Lumio repository's `README.md` states that its reference baseline is `NousResearch/hermes-agent` tag `v2026.4.13`, commit `1af2e18d408a9dcc2c61d6fc1eef5c6667f8e254` — **not** the current Nous `main` commit above. Treat Lumio as a comparison port pinned to an older upstream, not as a mirror of current upstream behavior.

## Licenses

| Repository | License evidence | Practical reading |
|---|---|---|
| `NousResearch/hermes-agent` | `LICENSE` begins `MIT License`, `Copyright (c) 2025 Nous Research`. The same file appends a `Third-Party Credentials and Fork Notice`: forks/redistributions need their own Google Cloud OAuth client and may not reuse Nous Research's registered client credentials; the MIT grant covers source code and does not grant those credentials. GitHub's license API reports `NOASSERTION` because of the appended notice. | MIT terms for the source code, plus a non-MIT notice on OAuth credentials. Preserve both the MIT notice and the credential notice if any code is adapted. |
| `Lumio-Research/hermes-agent-rs` | `LICENSE` is `MIT License`, `Copyright (c) 2026 Lumio Research`; GitHub license API reports `MIT`. README says `MIT — see LICENSE` and credits Hermes Agent by Nous Research. | MIT. |

Attribution note: PicoHermes must not import upstream code until license, attribution, dependency cost and fixture compatibility are checked (Spec §3). Lumio's `rusqlite`/bundled SQLite and `ring` dependencies are incompatible with the strict Rust build (see below), so Lumio is a behavioral comparison only unless individual pure-Rust portions are re-checked.

## Spec §7 reference-path check

All paths named in Spec §7 exist at the pinned SHAs:

| Repo | Spec §7 path | Status at pinned SHA |
|---|---|---|
| Nous | `apps/docs/content/en/developer-guide/architecture.md` | exists |
| Nous | `agent/conversation_loop.py` | exists |
| Nous | `tools/memory_tool.py` | exists |
| Nous | `tools/skill_manager_tool.py` | exists |
| Nous | `tools/session_search_tool.py` | exists |
| Lumio | `crates/hermes-cli/Cargo.toml` | exists |
| Lumio | `crates/hermes-agent/src/agent_loop.rs` | exists |

No Spec §7 path is missing as of the pinned SHAs.

## Verified paths by concern

### NousResearch/hermes-agent (`4d7a63f2cf6ccba9cb480e1274bfb8dc1fad29f8`)

| Concern | Paths / facts verified at pinned SHA |
|---|---|
| Architecture and loop | `apps/docs/content/en/developer-guide/architecture.md`; `apps/docs/content/en/developer-guide/agent-loop.md`; `agent/conversation_loop.py` |
| Memory tool and files | `tools/memory_tool.py`, `tools/memory_tool_store.py`. `get_memory_dir()` returns `get_hermes_home() / "memories"`; files are `MEMORY.md` (agent notes) and `USER.md` (user profile). `apps/docs/content/en/user-guide/features/memory.md` shows the default path as `~/.hermes/memories/MEMORY.md` and documents defaults of 2,200 chars (`MEMORY.md`) and 1,375 chars (`USER.md`), configurable via `memory_char_limit`/`user_char_limit`. |
| Skills | `tools/skill_manager_tool.py`, `tools/skills_tool.py`, `apps/docs/content/en/developer-guide/creating-skills.md`. Layout is `~/.hermes/skills/[category/]<skill>/SKILL.md` with YAML frontmatter (`name` + `description`) plus optional `references/`, `templates/`, `assets/`, `scripts/`; the catalog returns name/description only and `skill_view` reads the body. Bundled skills live in `skills/`, optional official skills in `optional-skills/`. |
| Session storage | `persistence/` (contracts) and `persistence/sqlite/` (backend); entry point `persistence_assembly.py`; `hermes_state.py`. `apps/docs/content/en/developer-guide/session-storage.md` states the database is `get_hermes_home() / "state.db"` (SQLite, WAL) with FTS5 tables, and `hermes_state.py` also references pending transcript files at `<HERMES_HOME>/sessions/<id>.jsonl`. Do not hard-code `~/.hermes/state.db` for arbitrary profiles; the profile/hermes-home root is resolved at runtime. |
| Session search | `tools/session_search_tool.py` (reads the persisted session store described above). |
| Tool schemas | `tools/schemas.py` (tool-definition assembly from the registry, with cache and deferral), `tools/schema_sanitizer.py`, `tools/registry.py`; individual tool modules such as `tools/memory_tool.py` expose their own schemas/handlers. |
| Provider adapters | OpenAI-compatible transport and chat helpers: `agent/transports/chat_completions.py`, `agent/chat_completion_helpers.py`, `agent/chat_completion_helpers_tool_calls.py`, `agent/chat_completion_local.py`. Non-OpenAI adapters: `agent/anthropic_adapter.py`, `agent/bedrock_adapter.py`, `agent/vertex_adapter.py`, `agent/codex_responses_adapter.py`. Registry/model metadata: `agent/provider_registry.py`, `agent/provider_base.py`, `providers/base.py`, `providers/model.py`. Adding a provider is documented in `apps/docs/content/en/developer-guide/adding-providers.md`. Example config: `cli-config.yaml.example` (`provider: "auto"`, `base_url: "https://openrouter.ai/api/v1"` default example). |
| Telegram | Platform adapter under `plugins/platforms/telegram/` (`adapter.py`, `plugin.yaml`, `standalone.py`, chunking/addressing helpers); docs `apps/docs/content/en/user-guide/messaging/telegram.md`. The adapter is a plugin in upstream, not the same shape as PicoHermes' built-in single-owner gateway. |
| Proxmox | No core Proxmox implementation path. `plugin-catalog/proxmox.yaml` is only a community plugin catalog entry pointing at a separate repository (`cgray2222/hermes-proxmox`, SHA `a760374f32b957449cf2abd7f484b90777ee4ff8`), with six `pve_*` tools including write actions (`pve_snapshot`, `pve_guest_exec`). It was not fetched or reviewed for PicoHermes; it is not a v1 behavioral dependency. |

### Lumio-Research/hermes-agent-rs (`9a145877cacfde43efa07115536b71c51344de75`)

| Concern | Paths / facts verified at pinned SHA |
|---|---|
| CLI and loop | `crates/hermes-cli/Cargo.toml`; `crates/hermes-agent/src/agent_loop.rs` |
| Tool schemas | `crates/hermes-core/src/tool_schema.rs` (`JsonSchema`, `ToolSchema`); handlers implement `schema()` in `crates/hermes-tools/src/tools/*.rs` (e.g. `memory.rs`, `session_search.rs`, `skills.rs`). |
| Memory tool and files | `crates/hermes-tools/src/tools/memory.rs` (add/replace/remove on `target = memory|user`), backend in `crates/hermes-tools/src/backends/memory.rs`: `~/.hermes/memories/MEMORY.md` and `~/.hermes/memories/USER.md`. |
| Skills | `crates/hermes-skills/src/skill.rs`, `store.rs`, `crates/hermes-tools/src/tools/skills.rs`. Store layout is `<skills_dir>/<category>/<name>/SKILL.md` with YAML frontmatter plus body. |
| Session storage | `crates/hermes-agent/src/session_persistence.rs`: `~/.hermes/sessions.db` via `rusqlite` with bundled SQLite/FTS5, plus `~/.hermes/sessions/` markdown logs and `~/.hermes/trajectories/`. `Cargo.lock` pins `rusqlite 0.32.1` and `libsqlite3-sys 0.30.1` (bundled C SQLite engine). |
| Provider adapters | `crates/hermes-agent/src/provider.rs` (OpenAI-compatible chat completions; Anthropic and OpenRouter variants), `providers_extra.rs` (OpenAI-compatible DashScope/Qwen, Moonshot/Kimi, MiniMax), `crates/hermes-cli/src/providers.rs` (`known_providers()`). HTTP client in the workspace uses `reqwest 0.12.28` with `rustls-tls`; `Cargo.lock` pins `rustls 0.23.37` and `ring 0.17.14` (native crypto backend). |
| Telegram | `crates/hermes-gateway/src/platforms/telegram.rs` (alongside 17 platform adapters in that directory). |
| Proxmox | No Proxmox path found in the pinned tree. |

## Verified vs assumed / limits of this pin

- **Verified:** the two HEAD SHAs (two independent methods), default branches, LICENSE file contents and GitHub license metadata, existence of every Spec §7 path, and the file/path facts in the tables above by reading files at the pinned SHAs.
- **Not verified:** runtime behavior, upstream wire protocol details, fixture compatibility (no fixtures exist yet), Proxmox plugin behavior, and whether upstream commands/config are stable across releases. PicoHermes makes no upstream CLI or plugin compatibility promise.
- **Never write to a live Hermes home.** The paths above are reference facts only; PicoHermes reads copies for `import-hermes` and stores its own state under its configured `data_dir`.
