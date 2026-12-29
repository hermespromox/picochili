# Tool, prompt and command inventory — PC-A01

**Reference**: `picohermes` repository, `aidv-a01doc` branch, base `07a3efb` (28 December 2026). Read-only inventory; no conclusion is drawn without a `file:line` reference.

**Cross-cutting finding**: the default profile preset is `standard` (`crates/picochili/src/config.rs:74-109`), but it **filters no tool** today: `build_agent_tools_inner` never reads `config.profile.preset` (`crates/picochili/src/agent_tools.rs:1041-1195`), and `profile`/`ops` only report it (`crates/picochili/src/profile.rs:23-45`, `crates/picochili/src/ops.rs:36-134`). The actual filtering comes from the default values of `[tools.*]` and from `tools.disabled` (`config.rs:1280-1311`, `agent_tools.rs:1053-1099`).

## 1. Sub-agent toolsets

`AgentToolset` is defined in `crates/pico-agent/src/subagent.rs:54-64`; `parse` accepts aliases (`:67-75`), `as_str` exposes the canonical names (`:77-84`) and `is_read_only` considers only `Engineering` as mutating (`:86-88`).

| Toolset | Exact tools of `tool_names()` | Reference |
|---|---|---|
| `ReadOnly` (default) | `read_file`, `list_dir`, `session_search`, `status` | `subagent.rs:57,93` |
| `Research` | the 4 above + `web_fetch`, `web_search` | `subagent.rs:59,94-101` |
| `Reviewer` | the 4 above + `document_read` | `subagent.rs:61,102-108` |
| `Engineering` | the 4 above + `write_file`, `patch_file`, `terminal`, `document_read` | `subagent.rs:63,109-118` |

- Delegation tools are always refused (`subagent.rs:122-128,545-549`) and the effective set is the intersection of requested tool / parent config / actually exposed tools (`subagent.rs:554-610`; `crates/picochili/src/subagent_tool.rs:300-321`).
- `ApprovalRoute` defaults to `Denied` and to `Owner` for a mutating tool (`subagent.rs:134-140,172,194`; `subagent_tool.rs:399-402,622`). A read-only sub-agent therefore cannot obtain an approval route.
- `builtin_profiles()` defines three profiles (`crates/picochili/src/agent_profiles.rs:279-321`): `researcher` → `toolset = "research"` (`:281-290`), `developer` → `"engineering"` (`:294-305`), `reviewer` → `"reviewer"` (`:307-318`). The profile is validated against the tool policy (`agent_profiles.rs:196-245`).
- **Only general-purpose tool present in the toolsets: `document_read`**, in `Reviewer` and `Engineering` (`subagent.rs:107,117`). Absent from `ReadOnly` and `Research`.

## 2. Main agent tools

The constructor `crates/picochili/src/agent_tools.rs::build_agent_tools_inner` (`:1041-1195`) exposes the specs returned by `AgentTools::specs()` (`:759-819`). Workspace tools come from `crates/pico-tools/src/workspace.rs:966-980`, with an `allow_tools(ToolName::ALL)` policy (`crates/picochili/src/run.rs:688-705`). In the table below, the short paths `registry.rs`, `devtools.rs`, `terminal.rs`, `ssh.rs`, `web.rs`, `memory.rs`, `skill.rs`, `documents.rs` are under `crates/pico-tools/src/`; `agent_tools.rs`, `browser_tool.rs`, `semantic_cli.rs`, `subagent_tool.rs`, `agent_runs.rs` and `orchestra_tool.rs` are under `crates/picochili/src/`.

| Category | Exact tools (spec source) | `standard` default |
|---|---|---|
| Files / workspace | `read_file`, `list_dir`, `session_search`, `status`, `write_file`, `patch_file` (`crates/pico-tools/src/schema.rs:38-45`; metadata `registry.rs:140-193`) | exposed; writes behind `WriteGate` |
| Dev / code | `content_search` (`devtools.rs:387-401`), `git_status`, `git_diff` (`:402-426`), `run_preset` (`:427-441`), `terminal` (`terminal.rs:262-274`), `ssh_exec` (`ssh.rs:751-757`), `pipeline` (`agent_tools.rs:798-816`) | `content_search`, `terminal` active (`config.rs:1611-1621` for terminal); `git`, `presets`, `ssh` disabled (`config.rs:1337-1387,1632-1658`); `pipeline` empty by default (`config.rs:1308-1310`, `agent_tools.rs:1095-1096`) |
| Web / browser | `web_fetch`, `web_search` (`crates/pico-tools/src/web.rs:148-157`), `browser_navigate`, `browser_eval`, `browser_run` (`crates/picochili/src/browser_tool.rs:37-65`) | `web_fetch`/`web_search` enabled (`config.rs:1552-1586`), `browser_*` disabled (`:1469-1485`) |
| Memory / skills | `memory` (`memory.rs:197-203`), `memory_search` (`semantic_cli.rs:427-430`), `skill` (`skill.rs:143-150`) | `memory` and `skill` always added (`agent_tools.rs:761-763`); `memory_search` opt-in (`:1080-1082,1188-1193`) |
| Orchestration | `delegate` (`subagent_tool.rs:51-75`), `agents` (`agent_runs.rs:1515-1520`), `delegate_agents` (`orchestra_tool.rs:34-62`) | all opt-in (`config.rs:1503-1545,1431-1455`) |
| Scheduling | `schedule_manage` (`agent_tools.rs:547-550,795-797`) | **exposed** as soon as config and paths are present |
| Documents | `document_read` (`documents.rs:459-466`) | **disabled by default** (`config.rs:1396-1408`) but compiled and enableable |
| Dynamic MCP | `mcp__<server>__<tool>` (`agent_tools.rs:475-479,776-778`) | only if `[[mcp.server]]` configured |
| Diagnostics | `external_runner` (`registry.rs:356-365`) | metadata only, not a model spec (`agent_tools.rs:194-207`) |

Explicit points:

- **Office**: `document_read` extracts text from PDF, DOCX and XLSX (`documents.rs:40-50,89-104`; `office.rs:1-18`). No **creation** tool for DOCX/XLSX/PPTX: **absent from the code to date**; `office.rs` only does extraction, without OCR or writing (`office.rs:3-18`). `pptx` does not appear in `DocFormat` (`documents.rs:40-50`).
- **Home automation / IoT**: no MQTT, Home Assistant, Zigbee or equivalent tool: **absent from the code to date** (search `mqtt|iot|home.assistant` with no occurrence in `pico-tools`, `pico-agent`, `picochili`, `pico-gateway`).
- **Dedicated general monitoring**: no news, RSS or weather tool: **absent from the code to date** (only occurrences: transport fixtures/tests and test text in `run.rs:1317`). `web_fetch` and `web_search` are generic web tools, not dedicated monitoring tools; they remain useful for technical documentation.
- **E-mail**: no model-callable e-mail tool: **absent from the code to date**. There is only an optional channel `[channels.email]` (`config.rs:952,1167-1199`) and an `EmailChatApi` adapter (`adapters.rs:1274-1286`), with no dedicated Telegram command.
- **Cron / tasks / goals**: `schedule_manage` is the only model scheduling tool (`agent_tools.rs:548-550`). There is no `task_*` or `goal_*` model tool; these functions go through Telegram commands (`command.rs:140-153,468-499`) and CLI (`cli.rs:162-188,230-348`).

### Already compliant and gaps

- **Already compliant**: no office creation tool, no home automation/IoT tool, no news/RSS/weather tool, no model e-mail tool (findings above); `document_read` is disabled by default at runtime (`config.rs:1403-1409`); sub-agent toolsets expose neither e-mail, nor IoT, nor monitoring, nor office creation (`subagent.rs:91-120`); CLI and Telegram go through the same turn pipeline (`run.rs:930-933,990-992`).
- **Gap**: the `Config` comment announces "*Defaults keep both disabled*" for `[tools.web]` and `[tools.terminal]` (`config.rs:39`), whereas `WebToolsConfig::default().enabled = true` (`:1573-1586`) and `TerminalToolsConfig::default().enabled = true` (`:1611-1621`): the standard preset therefore exposes web and shell by default.
- **Gap**: `document_read` exists in the standard binary even though it is disabled by default; the `pico-tools::office` module is always compiled (`crates/pico-tools/src/lib.rs:23-25`). This is the main point to address for "remove from the standard distribution".

## 3. Prompts

- **Default main prompt**: `identity()` in `crates/picochili/src/run.rs:101-109`: "*a concise single-user infrastructure assistant*", with the instruction "*Report incidents honestly, distinguish a failed API from an unreachable host*" (`run.rs:104-106`). This is an infrastructure/operations framing, not software development; it also mentions "Use tools to check evidence instead of guessing" (`:105`).
- **Assembly**: `AssembledContext::to_messages` concatenates identity, memory, user, active skill, skills catalog, summary and history into one system message (`crates/pico-agent/src/context.rs:359-384`). No other default system prompt is added on the agent side.
- **Delegation**: `DELEGATE_SYSTEM_PROMPT` (`subagent_tool.rs:44-46`) asks to work with only the provided tools, without delegating again.
- **Built-in profiles** (`agent_profiles.rs:281-320`): `researcher` talks about "web and read-only tools" (`:283-285`), `developer` about editing framed within the workspace (`:296-298`), `reviewer` about "code and documents" (`:309-310`). The "documents" mention in reviewer is tied to `document_read` (`:309`, `subagent.rs:107`).
- **Optional daily prompt**: `daily_model_prompt` is an `Option<String>` field (`config.rs:32-35`); the daily job remains disabled if absent (`daemon.rs:2683-2691`). No general monitoring default value is provided.

## 4. CLI and Telegram

### CLI (`picochili`)

`Command` top-level is defined in `crates/picochili/src/cli.rs:23-227` (22 variants):

| Usage | Top-level commands | Reference |
|---|---|---|
| Agent / session core | `Doctor`, `Setup`, `Run`, `Tui`, `Auth`, `Daemon`, `Status`, `Sessions`, `Update` | `cli.rs:24-93,199-215` |
| Software work / agent | `Skills`, `Tools`, `Memory`, `Profiles`, `Tasks`, `Cron`, `Workflow`, `Aidv` | `cli.rs:123-197` |
| Support / migration | `ImportHermes`, `ImportOpenclaw`, `Migrate` | `cli.rs:94-133` |
| **Explicit non-dev** | `Voice` (audio transcription/synthesis, `cli.rs:155-161,650-662`); `Probe` (Proxmox host supervision probe, `:216-226`) | handlers `:1270-1279,1509` |

`Aidv` is read-only (`cli.rs:190-197,401-423`); no `mode` or `feature` command exists in `Command` (`:23-227`).

### Telegram (`pico-gateway`)

The static registry `COMMANDS` contains 33 commands (`crates/pico-gateway/src/telegram/command.rs:387-652`): `status`, `new`, `reset`, `resume`, `cancel`, `verbose`, `streaming`, `agents`, `background`, `btw`, `task`, `goal`, `cron`, `tasks`, `memory`, `skills`, `tools`, `update`, `voice`, `send`, `help`, `start`, `version`, `model`, `think`, `usage`, `queue`, `steer`, `sessions`, `rename`, `retry`, `undo`, `compact`.

- **Non-dev**: `/voice` only (`command.rs:188-191,533-539`), tied to voice synthesis/reply; `Send` is useful to the dev (sending a workspace file, `:541-547`).
- **Dev / orchestration**: session, queues, resume, child agents, tasks, goals, cron, memory, skills, tools, model, usage, `/send`.
- `CommandFeatures` today filters only `provider_controls`, `queue`, `history` and `compaction` (`command.rs:302-331`); no `voice` or `documents` capability is conditioned. The menu and help follow these capabilities (`:662-704`).
- No `/mode`, `/feature`, `/diff` or `/verify` command is registered in the registry (`:387-652`).

### Same rules for channels

The CLI (`cli.rs:892-914`) and the Telegram daemon (`daemon.rs:3127-3137`) converge on `execute_turn_core` (`crates/picochili/src/run.rs:930-933`), which builds the same tools (`run.rs:990-992`), the same identity (`run.rs:101-109,1024-1033`) and the same context. Filtering added in `build_agent_tools_inner` or in `identity()` therefore applies to both channels.

## 5. PC-A01 rollout plan

1. **Make the preset effective in the tools constructor**
   - **File/function**: `crates/picochili/src/agent_tools.rs::build_agent_tools_inner` (`:1041-1195`).
   - **Change**: read `config.profile.preset` and force `ensure_disabled(...)` for any out-of-scope tool in `Standard`/`Minimal`, `Workstation` remaining the only preset allowing optional surfaces.
   - **Risk/tests**: existing configurations with `[tools.documents] enabled = true`; add an explicit refusal in `ToolsConfig::validate` (`config.rs:2300-2303`) or a diagnostic warning. The test `agent_tools.rs:1414-1459` that enables `document_read` must be switched to `Workstation`; add a `Standard` case checking the absence of `document_read` in `specs()`.
2. **Remove `document_read`/office from the standard build**
   - **Features**: `crates/pico-tools/Cargo.toml:13,19-21` → make `flate2` optional and add `documents = ["dep:flate2"]`; `crates/pico-tools/src/lib.rs:23-25` → `#[cfg(feature = "documents")]` on `documents` and `office`; `crates/picochili/Cargo.toml:31-40` → `documents = ["pico-tools/documents"]`, included only in `workstation` (`:38`), not in `standard` (`:36`).
   - **Code**: adapt `crates/picochili/src/agent_tools.rs:17,58,526-529,1071-1073,1170-1178` and `crates/pico-tools/src/registry.rs:293-301` behind the same feature.
   - **Risk/tests**: remove `document_read` from `crates/picochili/src/tasks_cli.rs:277-288`; adapt `crates/picochili/tests/daemon_e2e.rs:1352-1360`, `config.rs:4150-4190` and `cli.rs:1623-1626,1734-1735,2934-2947`.
   - **Documentation**: update `README.md:148`, `docs/DISTRIBUTION.md:18-25` and `docs/STATUS.md:250-259`.
3. **Clean up toolsets and profiles**
   - **Change**: `crates/pico-agent/src/subagent.rs:102-118` → remove `document_read` from `Reviewer` and `Engineering` (or condition it behind the `documents` feature if `Workstation` must keep it); `crates/picochili/src/agent_profiles.rs:309-310` → replace "code and documents" with "code"; `agent_profiles.rs:281-298` → keep `researcher` for technical documentation and `developer` for code edits.
   - **Risk/tests**: toolset and profile tests (`subagent.rs:2083-2105`, `agent_profiles.rs:923-1044`) to adjust.
4. **Refocus the prompts**
   - **Main prompt**: `crates/picochili/src/run.rs:101-109` → replace "infrastructure assistant" and the incidents/API instruction with a software development agent role, with explicit refusal of office, home automation, general monitoring and IoT requests; add a sentence about the two modes (`Code`/`AIDV`) when they exist.
   - **Secondary prompts**: `crates/picochili/src/subagent_tool.rs:44-46` → add "stay within the requested software scope"; `agent_profiles.rs:283-310` → align the three prompts.
   - **Risk/tests**: low; no test freezes the current text (search for "infrastructure assistant" limited to `run.rs:104-106`). Add an assertion on the new role.
5. **Remove non-dev surfaces from the standard build**
   - **CLI**: `crates/picochili/src/cli.rs:155-161,217-226,650-662` → remove or gate behind a `workstation` feature `Voice` and `Probe`, as well as their handlers `:1270-1279,1509`.
   - **Telegram**: `crates/pico-gateway/src/telegram/command.rs:188-191,533-539` → remove `/voice` from the standard registry or add it to `CommandFeatures` (`:302-331`) with `false` by default.
   - **Voice**: Telegram voice notes (`telegram_voice.rs`, `channels.telegram.voice_replies`, `config.rs:960-983`) and `voice_cli.rs` follow the same gate.
   - **Risk/tests**: `cli.rs:2649-2665`, `command.rs:1288-1336`, voice e2e tests. The `Import*`/`Migrate` commands remain migration utilities, not general-purpose tools.
6. **Explicitly keep the rest**
   - `web_fetch`/`web_search`, `terminal`, `content_search`, `git_*`, memory/skills, `schedule_manage` and `ssh_exec` are useful for development or for orchestrating software work; no removal is justified by the inventory.
   - If acceptance requires zero web access in standard: switch `WebToolsConfig::default().enabled` to `false` (`config.rs:1573-1586`) and condition `schedule_manage` (`agent_tools.rs:795-797`) in addition to the prompt — a decision to make, not imposed by the current code.
7. **"Two modes available" criterion**
   - No `mode` command exists in `cli.rs:23-227` nor in `command.rs:387-652`; `picochili aidv` only inspects/verifies (`cli.rs:190-197,401-423`). PC-A01 will have to either add the mode entry point (probably with PC-A02/A03) or note that this criterion is not yet satisfied.
   - **Acceptance tests to add**: standard `specs()` without `document_read`, standard CLI help without `voice`/`probe`, standard Telegram menu without `/voice`, and a check that the same gate applies to the CLI and the daemon.