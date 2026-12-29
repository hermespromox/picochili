# AIDV mode — product design (waves 6c–7)

Complements the RFC (`docs/picochili-aidv-v1.md`) with what was explicitly requested:
a **mode** that we activate, whose **main flow is a natural conversation**
after `/AIDV` (technical commands remain explicit shortcuts), **one model
per phase, per conversation**, and a **parallel Do by sub-agents**.

Status per item: ✅ implemented · 🚧 in progress (stub or partial wiring) · 🗓️ planned (spec only).

## 1. Mode activation (/AIDV)

- `/aidv` **without arguments** (Telegram): directly toggles AIDV mode for the triplet
  `(owner, chat, repo)` — **no work started**. 🚧
- `/aidv off` returns to Code mode; `/mode aidv` and `/mode code` remain valid
  (equivalents). ✅ `/mode` · 🚧 `/aidv` / `/aidv off`.
- `/mode` (without arguments) displays repo, base branch, `require_gates`, `worktree_root`,
  model per phase, guardrails, ticket destination. ✅
- Persistence: `<data_dir>/aidv/mode.json` (map key `owner|chat|repo` → `"aidv"`/`"code"`). ✅
  Any missing, truncated or unreadable read falls back to `code` (fail-safe: no
  AIDV mission opened by accident).
- In AIDV mode, the user **writes naturally**: no technical command
  is required anymore (§2). In Code mode, nothing changes.
- A Telegram message and a CLI command apply the same rules (the mode lives in
  the shared state, not in a channel).

## 2. Natural conversation (/AIDV)

Main flow: after `/aidv`, each free-text message advances the current mission
without technical commands. Implementation: `crates/picochili/src/aidv_chat.rs`
🚧 (stub laid down: documented state machine, `detect_intent`, mission pointer,
`PhaseModel`, `handle_text` to be implemented).

### 2.1 Typical scenario

```
/aidv                        → AIDV mode activated (no mission opened)
"Add a CSV export"           → opens M… (Ask, model `ask`); Q1 asked alone
"in the exports tab"         → Q1 recorded; Q2 asked alone
"all fields"                 → Q2 recorded; contract written (model `ask`) and presented (G1)
"yes"                        → G1 recorded; plan draft (model `itemize`) presented (G2)
"yes"                        → G2 recorded; auto execution (LlmCoder + parallel Do) → `verify` opinion (advisory) → report
```

After the report, the mission is `Verified`: the conversation pointer is cleared and
the next message opens a new mission.

### 2.2 State machine

- **No active mission** for `(owner, chat)` → the text opens a mission (Ask, model
  `ask`); questions are asked **one at a time**.
- **Pending question** → each message answers it (`record_answer`). When all are
  answered, the contract is written (`draft_start`, model `ask`) and presented.
- **Draft (contract or plan)** → intent detected on the normalized text (punctuation
  and accents ignored at the start of the message):
  - `Confirm` (`oui`, `ok`, `d'accord`, `confirme`, `vas-y`, `go`, `yes`, `parfait`…) →
    `confirm_start`: G1 if it was the contract (then plan draft), G2 if it was the plan.
  - `Reject` (`non`, `no`, `rejette`, `annule`, `stop`, `attends`…) → `reject_start`
    (reason = text) then a new draft.
  - `Other` (everything else) → treated as a revision: the text is injected as
    reason to the model (`reject_start`), the draft is sent back.
- **After G2 (`Do` phase)** → `run_start`: automatic execution (LlmCoder `do` phase +
  parallel Do by waves), then an independent `verify` opinion (advisory) and report;
  mission `Verified` → pointer cleared.
- Active mission pointer: `<store_root>/current.json`, key `owner|chat` → `mission_id`.
- `require_gates = false` → no confirmation requested: the flow chains everything up to
  execution and report.
- Explicit shortcuts (`/aidv answer|draft|confirm|reject|run`) remain valid and
  bypass intent detection.

### 2.3 Gates

| Gate | What is shown | Natural confirmation | Explicit shortcut | Effect |
|---|---|---|---|---|
| G1 Ask → Itemize | proposed contract (objective, decisions, exclusions, assumptions, AC-xx, checks) | "yes / ok / go ahead / confirm…" (`Confirm` intent) | `/aidv confirm <id>` | `ContractRecorded` + `Itemize` transition |
| G2 Itemize → Do | plan: tickets, links/dependencies, covered criteria, target branch/worktree | "yes / ok…" (`Confirm` intent) | `/aidv confirm <id>` | tickets recorded + `Do` transition (first code write) |
| End of Do | diff/branches, evidence per check, `verify` opinion | no user gate: Verify is **automatic** after G2 | `/aidv verify <id>` (inspection) | Verify execution + engine decision |

- Drafts (proposed contract, proposed plan) are **not** in the journal: they live
  in `<store>/missions/<id>.draft.json`. Only confirmation writes the events.
- A revision (`Reject` or `Other`) sends the draft back to the model of the relevant phase
  (Ask or Itemize) with the reason injected — counted against a revision budget.

## 3. Models per phase, per conversation

Models per phase: defaults in the picochili config (`[aidv.models]`), overrides per
conversation in `<data_dir>/aidv/models.json` (key `owner|chat|repo|phase` →
`"provider/model"`). Precedence: **conversation override → config → default** (`[provider]`).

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
- 🗓️ Per-conversation overrides (`models.json`) and command `/aidv model [phase]
  [provider/model]` (show / set the conversation's models).
- In the natural conversation, models are consumed via `PhaseModel::complete(phase,
  prompt)` (production: turn runner per phase; tests: canned responses) — a distinct
  model remains possible for Ask, Itemize, Do, Verify.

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
- Triggering: ✅ available via `/aidv run <id>`; 🚧 chained automatically after
  natural confirmation of G2 (`run_start`).
- Assumed v1 limit: multiple dependencies = base on the last accepted dependency
  (documented); true multi-branch merge will come in a later version.

## 5. Verify

- Model `verify`: independent arbiter — re-reads the diff (`diff_stat`), evidence and
  criteria, then produces a structured opinion (covered/uncovered criteria, risks).
  ✅ `advisor.rs` (wave 6) produces this opinion; 🚧 wiring into the natural conversation
  after automatic execution.
- **Advisory** opinion: the final decision remains the **engine**'s (`evaluate_mission`
  + `decide`): an "OK" opinion from the model is never enough without valid evidence on the
  integrated SHA. No more Do → Verify user gate in the natural flow: Verify is
  chained after G2.
- Final report: `pico_aidv_run::report::render_text` (state, tickets, decision, delivery);
  `/aidv report <id>` and `/aidv verify <id>` remain the inspection commands.

## 6. Commands (Telegram + CLI, same rules)

```
/aidv                                    # directly toggle AIDV mode (no argument) 🚧
/aidv off                                # return to Code mode 🚧
/mode [aidv|code]                        # equivalent / full display ✅
/aidv answer <id> <Qn> <text>            # explicit shortcut: answer an Ask question ✅
/aidv draft <id> [request]               # explicit shortcut: write a draft (contract/plan) ✅
/aidv confirm <id>                       # explicit shortcut: confirm the current gate ✅
/aidv reject <id> [reason]               # explicit shortcut: send the draft back to the model ✅
/aidv run <id>                           # explicit shortcut: run ready tickets (parallel Do) ✅
/aidv list|show <id>|tickets <id>|verify <id> [sha]|report <id>    # inspection (read-only) ✅
/aidv model [phase] [provider/model]     # show / set the conversation's per-phase models 🗓️
```

- The manual flow is no longer mandatory: Ask → Itemize → Do → Verify is performed via
  free messages in AIDV mode. `/aidv answer|draft|confirm|reject|run` remain
  explicit shortcuts always valid; `/aidv list|show|tickets|verify|report` are
  inspection commands.
- `/feature <request>` is no longer the main flow (replaced by the free message);
  `/aidv model` is planned (spec), not yet implemented.

## 7. Implementation breakdown

1. **mode**: `aidv_mode.rs` — ✅ persistent state per `owner|chat|repo`, `/mode [aidv|code]`,
   `mode_reply`, per-phase config resolution; 🚧 `/aidv` (direct toggle), `/aidv off` and
   routing of free text to `aidv_chat` in AIDV mode (Telegram + CLI).
2. **natural conversation** (`aidv_chat.rs`): 🚧 stub laid down (`detect_intent`,
   `current_mission`, `PhaseModel`, `handle_text`); to implement: questions one at a time,
   `Confirm`/`Reject`/`Other` intents, `confirm_start`/`reject_start` (reason injected),
   chaining G2 → `run_start` → `verify` opinion → report, `require_gates = false`,
   clearing the pointer after `Verified`.
3. **per-conversation model overrides**: 🗓️ `<data_dir>/aidv/models.json` (key
   `owner|chat|repo|phase` → `provider/model`), precedence override → config → default,
   `PhaseModel` wired to that precedence, `/aidv model [phase] [provider/model]`.
4. **parallel Do**: ✅ waves of ready tickets, one thread per ticket, journal
   serialization, integration by dependency SHA (`auto.rs`, `parallel.rs`, `llmcoders.rs`);
   🚧 automatic triggering after G2 in the natural conversation.
5. **Verify**: ✅ advisory opinion by model (`advisor.rs`), engine decision unchanged;
   🚧 wiring into the natural conversation after automatic execution and report.