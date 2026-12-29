# AIDV mode — product design (waves 6c–8)

Complements the RFC (`docs/picochili-aidv-v1.md`).

**Architecture:** AIDV is a **reasoning mode of the normal LLM turn**, not a
message-intercepting state machine. Free text always goes to the normal LLM turn
(its usual tools, memory, subagents, provider). When AIDV mode is active, the turn's
system prompt receives an **AIDV protocol block** (Ask → Itemize → Do → Verify) and a
short mission status block. The **deterministic engine** (`pico-aidv` /
`pico-aidv-run`) remains the **source of truth**: journal, evidence bound to the
contract revision and candidate SHA, gates, worktrees, sandboxed checks, parallel Do
waves, and the final Verify decision. The LLM drives that engine through upcoming
`aidv_*` tools (🗓️ planned); explicit `/aidv …` commands and `picochili aidv chat`
remain available in the meantime.

Status per item: ✅ implemented · 🚧 in progress (stub or partial wiring) · 🗓️ planned (spec only).

## 1. Mode activation (/AIDV)

- `/aidv` **without arguments** (Telegram): directly activates AIDV mode for the
  triplet `(owner, chat, repo)` — **no work started**. ✅
- `/aidv off` returns to Code mode; `/mode aidv` and `/mode code` remain valid
  (equivalents). ✅
- `/mode` (without arguments) displays repo, base branch, `require_gates`,
  `worktree_root`, model per phase, guardrails, ticket destination. ✅
- Persistence: `<data_dir>/aidv/mode.json` (map key `owner|chat|repo` →
  `"aidv"`/`"code"`). ✅ Any missing, truncated or unreadable read falls back to
  `code` (fail-safe: no AIDV mission opened by accident).
- In AIDV mode, the user **writes naturally**: every free-text message is a normal
  LLM turn whose system prompt carries the AIDV protocol (§2). No technical command
  is required. In Code mode, nothing changes.
- A Telegram message and a CLI command apply the same rules (the mode lives in the
  shared state, not in a channel).

## 2. AIDV is a reasoning mode of the LLM turn

When AIDV mode is active for `(owner, chat, repo)`, the normal LLM turn is **not
intercepted or replaced**: text goes through the usual turn pipeline (usual tools,
memory, skills, subagents, provider, streaming). Two blocks are added to its system
prompt (computed in the daemon turn worker from `get_mode(owner, chat, repo)`):

- `aidv_turn_instruction()` — the **AIDV protocol block**: the reasoning rules the
  LLM must follow for the turn (Ask → Itemize → Do → Verify, rules below). 🚧 in
  progress: injected via `TurnExtras.extra_system: Option<String>`, appended to the
  turn's system prompt by the turn runner.
- `aidv_turn_context(config, owner, chat, repo) -> Option<String>` — a **short
  mission status block** so the LLM stays anchored: active mission id, engine state,
  questions/answers, contract revision, tickets. `None` when no mission is active
  (the LLM starts from Ask). 🚧 in progress.

The deterministic `aidv_chat` state machine is **no longer** the Telegram path: the
`on_text` interception (`aidv_should_intercept_text` / `aidv_chat_reply`) is being
removed. It remains the engine behind `picochili aidv chat` (§2.4).

### 2.1 Protocol: Ask → Itemize → Do → Verify

- **Ask** — ask the user **numbered questions in plain text**. The user is free to
  answer several questions in one message or to add context.
- **Itemize** — write the **contract**: goal, decisions, exclusions, assumptions,
  acceptance criteria (`AC-xx`), required checks. Show it, then ask:
  « Reply yes to confirm, or describe what to change ».
- **Do** — only after **explicit confirmation** of the contract: split the work into
  **tickets** (ids, titles, `depends_on`, `criteria_ids`), show the plan, then ask
  again for confirmation. After the second confirmation, implement (parallel tickets
  are possible via subagents).
- **Verify** — run the required checks, collect evidence, produce the final report.

### 2.2 Rules given to the LLM

- **Never modify the project** before the user's answers **and** both confirmations
  (contract and ticket plan) are obtained.
- **Every user message is free text** — interpret answers, revisions and
  confirmations; the user never has to type a command or a keyword.
- **Never skip a phase or merge confirmations**: contract confirmation (G1) and
  ticket-plan confirmation (G2) are two separate user turns.
- **End each message** with the current phase and the **expected user input**
  (e.g. `Phase: Itemize — reply yes to confirm, or describe what to change`).
- **Reply in the user's language.**

### 2.3 Typical scenario

```
/aidv                       → AIDV mode activated (no mission opened, no work started)
"Add a CSV export"          → normal LLM turn (AIDV protocol active):
                              Ask — numbered questions in plain text
"in the exports tab..."     → answers recorded; Itemize — contract shown (G1):
                              "Reply yes to confirm, or describe what to change"
"yes"                       → G1 confirmed; ticket plan shown (G2), explicit confirmation asked
"yes"                       → G2 confirmed; Do — tickets implemented (parallel via subagents)
                            → Verify — checks, evidence, report
```

After the report, the mission is finished: the status block no longer points to an
active mission, and the next message starts a new mission from Ask.

### 2.4 Deterministic engine remains the source of truth

The LLM **proposes and explains**; the engine **records and decides**:

- **Journal** (`pico-aidv`): append-only mission events; questions/answers, contract
  revisions, tickets, attempts, evidence, delivery.
- **Evidence** bound to the **contract revision** + **candidate SHA**; a model
  opinion is never accepted as evidence.
- **Gates**: `record_contract` (G1) and `record_tickets` (G2) write the confirmed
  contract/tickets into the journal; drafts stay outside the journal until confirmed.
- **Per-ticket worktrees** and `aidv-<mission>-<ticket>` branches; sandboxed checks;
  parallel Do by waves; integration in dependency order.
- **Verify decision by the engine** (`evaluate_mission` + `decide`); the `verify`
  model opinion is **advisory / consultative** only.
- **Repo requirement**: AIDV needs the workspace to be a **git repository**
  (worktrees and branches are created from it). If the workspace is not a git
  repository, the LLM/tools must tell the user to initialize one (e.g. `git init`
  and an initial commit) instead of starting a mission. 🗓️ enforced by the upcoming
  `aidv_*` tools; the engine itself already requires a git workspace and fails
  otherwise.

**How the engine is driven:**

- 🗓️ **Planned**: `aidv_*` tools for the main agent, so the LLM can drive the engine
  directly from the normal turn (mission / contract / tickets / run / verify).
- ✅ **In the meantime**, explicit commands `/aidv answer|draft|confirm|reject|run`
  and the CLI `picochili aidv chat <text>` remain available (and keep working
  alongside the mode).
- ✅ `picochili aidv chat <text>` is the explicit CLI path that still runs the
  deterministic `aidv_chat` state machine (one free-form message per turn, same
  store/pointer).

## 3. Models per phase, per conversation

Per-phase models belong to the **deterministic engine** (Ask, Itemize, Do, Verify):
they are used by explicit commands, `picochili aidv chat`, and the upcoming
`aidv_*` tools. The normal LLM turn in AIDV mode uses the conversation's usual model
(it is the LLM's reasoning mode).

Defaults in the picochili config (`[aidv.models]`), overrides per conversation in
`<data_dir>/aidv/models.json` (key `owner|chat|repo|phase` → `"provider/model"`).
Precedence: **conversation override → config → default** (`[provider]`).

```toml
[aidv]
worktree_root = "<data_dir>/aidv/worktrees"   # default
require_gates = true                          # confirmation before each phase

[aidv.models]
ask     = "provider/model"    # Ask questions + contract writing
itemize = "provider/model"    # ticket breakdown + dependencies
do      = "provider/model"    # Coder (writes code in the worktree)
verify  = "provider/model"    # independent arbiter (advisory opinion, diff + evidence review)
```

- ✅ Config `[aidv.models]` and resolution per phase (`resolve_phase_model`,
  `apply_phase_model`, `phase_model_label`): each phase builds its runner with
  the `(provider, model)` override from its line (`SubAgentSpec::with_model_override` for
  do/verify, cloned config for text turns); `/mode` (`mode_reply`) displays the
  resolution actually used per phase.
- ✅ Per-conversation overrides (`models.json`, key `owner|chat|repo|phase`) and
  command `/aidv model [phase] [provider/model]` / `/aidv model reset <phase>`
  (show / set / reset the conversation's models): precedence
  `resolve_phase_model_for` → `apply_phase_model_for`, wired in the explicit flow.
- The engine consumes models via `PhaseModel::complete(phase, prompt)` (production:
  turn runner per phase; tests: canned responses) — a distinct model remains
  possible for Ask, Itemize, Do, Verify.

## 4. Parallel Do by sub-agents

- One ticket = one branch (`aidv-<mission>-<ticket>`) + a dedicated worktree.
- A **wave** = the set of tickets ready (dependencies `Accepted`) at the same moment.
  Each ticket in the wave is assigned to a Coder sub-agent (model `do`) **in parallel**
  (`std::thread` or pool): each sub-agent works exclusively in its own worktree.
- The mission journal remains **single-writer**: after the parallel code-writing
  phase, the facade serializes commit → sandbox checks → evidence → transitions
  (`Running → Checking → Accepted/Ready`) and any feedback triggers the next attempt
  (bounded retry wave).
- Integration: a ticket's `base` = SHA of its accepted dependency/dependencies, otherwise
  the mission's `base_sha`; waves are chained in topological order. Final evidence
  is produced on the **integrated SHA** (last accepted ticket) before `verify`.
- Triggering: ✅ available via `/aidv run <id>` and `picochili aidv chat` (after G2
  with `require_gates`); 🚧 chained from the normal LLM turn once the `aidv_*` tools
  land (Do phase after G2 confirmation).
- Assumed v1 limit: multiple dependencies = base on the last accepted dependency
  (documented); true multi-branch merge will come in a later version.

## 5. Verify

- Model `verify`: independent arbiter — re-reads the diff (`diff_stat`), evidence and
  criteria, then produces a structured opinion (covered/uncovered criteria, risks).
  ✅ `advisor.rs` (wave 6) produces this opinion; 🚧 wiring into the normal LLM turn
  (via `aidv_*` tools / explicit commands) after automatic execution.
- **Advisory** opinion: the final decision remains the **engine**'s (`evaluate_mission`
  + `decide`): an "OK" opinion from the model is never enough without valid evidence on the
  integrated SHA. No Do → Verify user gate: Verify is chained after G2 confirmation.
- Final report: `pico_aidv_run::report::render_text` (state, tickets, decision, delivery);
  `/aidv report <id>` and `/aidv verify <id>` remain the inspection commands.

## 6. Commands (Telegram + CLI, same rules)

```
/aidv                                    # activate the AIDV reasoning mode (no argument) ✅
/aidv off                                # return to Code mode ✅
/mode [aidv|code]                        # equivalent / full display ✅
/aidv answer <id> <Qn> <text>            # explicit shortcut: answer an Ask question ✅
/aidv draft <id> [request]               # explicit shortcut: write a draft (contract/plan) ✅
/aidv confirm <id>                       # explicit shortcut: confirm the current gate ✅
/aidv reject <id> [reason]               # explicit shortcut: send the draft back to the model ✅
/aidv run <id>                           # explicit shortcut: run ready tickets (parallel Do) ✅
/aidv list|show <id>|tickets <id>|verify <id> [sha]|report <id>    # inspection (read-only) ✅
/aidv model [phase] [provider/model]     # show / set the conversation's per-phase models ✅
```

- **Telegram**: `/aidv` only toggles the reasoning mode. **Free text always goes to
  the normal LLM turn** (with the AIDV protocol block in its system prompt when the
  mode is active); it is never parsed as an AIDV command.
- `/aidv answer|draft|confirm|reject|run` remain explicit shortcuts to the engine
  (valid in any mode, bypass the LLM); `/aidv list|show|tickets|verify|report` are
  inspection commands.
- `/feature <request>` is no longer the main flow; `picochili aidv chat <text>` is the
  explicit CLI entry point to the deterministic conversation engine.

## 7. Implementation breakdown

1. **Mode** (`aidv_mode.rs`): ✅ persistent state per `owner|chat|repo` in `mode.json`,
   `/mode [aidv|code]`, `/aidv` toggle, `/aidv off`, `mode_reply`, per-phase config
   resolution and per-conversation overrides (`models.json`, `/aidv model`).
2. **Prompt injection in the turn**: 🚧 in progress — remove the `on_text` AIDV
   interception (`aidv_should_intercept_text` / `aidv_chat_reply`); add
   `TurnExtras.extra_system: Option<String>` appended to the turn's system prompt;
   add `aidv_turn_instruction()` (protocol block) and
   `aidv_turn_context(config, owner, chat, repo) -> Option<String>` (short mission
   status) computed in the daemon turn worker from `get_mode(owner, chat, repo)`.
   Until this lands, free text in AIDV mode still goes through the old
   `aidv_chat` path on Telegram.
3. **AIDV tools for the main agent**: 🗓️ planned — `aidv_*` tool family driving the
   deterministic engine from the normal turn (mission status, record answers,
   `record_contract` gate, `record_tickets` gate, run tickets in parallel waves,
   verify/report), including the non-git-repo message telling the user to init one.
4. **Deterministic engine behind the tools**: ✅ `pico-aidv` (journal, contract,
   graph, verify) + `pico-aidv-run` (drafts, ask flow, gates, LlmCoder, auto,
   parallel Do, advisor) exposed by `aidv_flow.rs` commands and
   `picochili aidv chat`; `aidv_chat.rs` remains the CLI conversation engine.
5. **Parallel Do / Verify**: ✅ waves of ready tickets, one thread per ticket, journal
   serialization, integration by dependency SHA (`auto.rs`, `parallel.rs`,
   `llmcoders.rs`), advisory `verify` opinion (`advisor.rs`), engine decision
   unchanged; 🚧 triggering from the normal LLM turn via `aidv_*` tools and
   automatic report after execution.
