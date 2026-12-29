# PicoChili · AIDV implementation status (waves 1–3)

**Updated: 28 December 2026 — `aidv-v1` branch (workspace 0.3.6).**

This document describes what is actually implemented and tested of the AIDV pivot
(**Ask → Itemize → Do → Verify**) defined by the RFC
[`docs/picochili-aidv-v1.md`](picochili-aidv-v1.md). It does not replace the RFC:
if they diverge, the RFC is the target and this document is the state observed in the code.

> **Overall status** — Waves 1 through 3 are delivered: pure engine, persistence,
> git/worktrees, sandbox, orchestration facade and read-only inspection CLI. Wave 4
> (report, demo, documentation, CLI scenarios) is in progress on separate
> branches. No interactive Ask flow, no Coder/Verifier sub-agent and no channel
> (Telegram/Hermes) are wired up to date.

## 1. What is delivered

| Wave | Crate / module | Content | Tests |
|---|---|---|---|
| 1 | `crates/pico-aidv` | Deterministic engine: `model.rs`, `state.rs` (mission/ticket transitions), `contract.rs`, `graph.rs`, `verify.rs`, `journal.rs` | 88 (`tests/contract.rs` 16, `tests/graph.rs` 21, `tests/journal.rs` 25, `tests/verify.rs` 15, `tests/e2e_mission.rs` 2, 9 unit tests in `src/state.rs`) |
| 2 | `crates/pico-store` · `missions.rs` | Per-mission persistent JSONL journal (`<root>/missions/<id>.jsonl`), append + `sync_all`, torn-tail recovery, repair | 23 (`tests/missions.rs`) |
| 2 | `crates/pico-tools` · `git_ops.rs` | Typed git write operations (direct argv, no shell, timeout, bounded output): branch, commit, worktree, diff | 17 (`tests/git_ops.rs`) |
| 2 | `crates/pico-tools` · `sandbox.rs` | Fail-closed isolated `bwrap` executor + probe (`probe_sandbox`) | 12 (`tests/sandbox.rs`) |
| 3 | `crates/pico-aidv-run` | `MissionService` facade: `start_mission`, `run_ticket`, `verify_mission` | 10 (`tests/service.rs`) |
| 4 | `crates/pico-aidv-run` · `report.rs` | `MissionReport`, `render_text`, `MissionService::report` | 7 (`tests/report.rs`) |
| 4 | `crates/pico-aidv-run` · `examples/aidv_demo.rs` | Executable end-to-end demo (git repo + sandbox + evidence + decision) | `cargo run -p pico-aidv-run --example aidv_demo` (exit 0) |
| 5 | `crates/pico-aidv` · Ask | `AskQuestionAsked` / `AskAnswerRecorded` events: validated replay (unique id, linked answer, only one answer, Ask phase only); `MissionRecord.questions` / `.answers` | 11 (`tests/ask.rs`) |
| 5 | `crates/pico-gateway` + `crates/picochili` | Telegram command `/aidv list\|show ID\|tickets ID\|verify ID SHA` (read-only): gateway parsing + dispatch in both `on_command` + `BOT_COMMANDS` | 8 (`tests/aidv_telegram.rs`) + gateway parsing tests (167 total) |
| 5 | `crates/picochili` · CLI | `picochili aidv report ID [--sha SHA]` (text report via `pico_aidv_run::report`) | 5 added in `tests/aidv_cli.rs` (16 total) |
| 5 | `docs/aidv-a01-tool-inventory.md` | Factual tools/prompts/commands inventory + PC-A01 plan (doc) | — |
| 6 | `crates/pico-aidv-run` · `draft.rs` | Deterministic LLM protocol: Ask/contract/tickets prompts + tolerant JSON parsers (fences) → validated `AskQuestion`/`Contract`/`Ticket` | 29 (`tests/draft.rs`) |
| 6 | `crates/pico-aidv-run` · `ask_flow.rs` (+ gates) | Ask cycle (`open_ask`/`ask_question`/`record_answer`/`close_ask`) + gates (`record_contract`, `record_tickets`) | 8 (`ask_flow`) + 8 (`gates`) |
| 6 | `crates/pico-aidv-run` · `coder.rs` + `llmcoder.rs` | Coder loop (bounded attempts, feedback, commit, evidence) + LLM Coder "file protocol" | 6 + 13 |
| 6 | `crates/pico-aidv-run` · `auto.rs` + `parallel.rs` | Auto orchestration (`auto_ask`, `auto_itemize`, `auto_run_tickets`) + parallel Do by waves (threads, serialized journal, mission-level evidence on integrated SHA) | 9 + 7 |
| 6 | `crates/pico-aidv-run` · `advisor.rs` + `examples/aidv_auto_demo.rs` | LLM verification opinion (prompt + parse, advisory) + executable demo of the full auto pipeline without network (exit 0, Verified) | 10 + execution |
| 6 | `crates/picochili` · `aidv_flow.rs`, `aidv_mode.rs`, daemon + gateway `/feature`, `/mode` | Persistent AIDV mode per `(owner, chat, repo)` (`mode.json`), config `[aidv]`/`[aidv.models]` (ask/itemize/do/verify), Telegram `/mode [aidv\|code]`, `/feature <request>`, `/aidv answer\|go\|draft\|confirm\|reject\|run` (drafts outside the journal, gates, `LlmCoder` + parallel Do) | 401 (picochili) + 169 (gateway) |
| 6 | PC-A01 items 1 & 4 | Prompts refocused on software development; `standard` preset no longer exposes `document_read` (Workstation only) | included in picochili |
| 7 | `crates/picochili` · `aidv_chat.rs` | **Natural** AIDV conversation: free text, questions asked one at a time, intents (yes → confirm / anything else → revision), `require_gates`, advisory Verify opinion, `current.json` pointer per conversation | 8 (`tests/aidv_chat.rs`) |
| 7 | `crates/picochili` · `aidv_mode.rs` | **Per-conversation** per-phase model overrides (`models.json`, key `owner\|chat\|repo\|phase`) + precedence override → config → default | +6 (`tests/aidv_mode.rs`) |
| 7 | `crates/picochili` · `aidv_phase_model.rs` + `daemon.rs` + `aidv_telegram.rs` | `/aidv` (toggle AIDV ON), `/aidv off`, `/aidv model [phase spec\|reset]`; interception of `on_text` in AIDV mode → `handle_text` with one runner per phase | 3 (`tests/aidv_wire.rs`) + handler tests |
| 7 | `crates/picochili` · `aidv_chat_cli.rs` + `cli.rs` | `picochili aidv chat <text>` (natural conversation outside Telegram, same store/pointer) | 5 (`tests/aidv_chat_cli.rs`) |
| 7 | `docs/aidv-mode-design.md` | Updated design: `/AIDV` + natural conversation + model overrides | — |
| 4 | `crates/picochili` · `tests/aidv_e2e.rs` | E2E: mission created by `MissionService` then read by the CLI on the same store | 1 (`tests/aidv_e2e.rs`) |
| 3 | `crates/picochili` · `aidv_cli.rs` | Read-only CLI `picochili aidv list\|show\|tickets\|verify [--store DIR]` | 11 (`tests/aidv_cli.rs`) |

The counters above are the `#[test]` functions present in the branch.
The existing suites of `pico-tools`, `pico-store` and `picochili` are not
changed in behavior by these additions.

### 1.1 Engine `pico-aidv`

Pure crate: no network, no clock, no model. Tested invariants:

- `contract.rs` — versioned contract (objective, decisions, assumptions, exclusions,
  `AC-xx` criteria, mandatory checks) and validation; `new_contract`.
- `state.rs` — legal mission transitions (`Ask → Itemize → Do → Verify →
  Verified`, plus `Paused`/`Blocked`/`Cancelled` preserving the phase) and ticket
  (`Planned → Open → Ready → Running → Checking → Accepted`/`Ready`,
  `Blocked`); illegal transitions and exits from a terminal state are
  rejected.
- `graph.rs` — `validate_graph`, `topological_order`, `ready_tickets`:
  cycles, unknown dependencies and uncovered criteria are refused.
- `verify.rs` — validation of an evidence item against the contract and the current
  SHA (stale revision and SHA, unknown criterion or check), `evaluate_mission`,
  and deterministic decision `decide` → `NextStep` (`Verified`, `ReturnToDo`,
  `ReturnToItemize`, `ReturnToAsk`, `Blocked`).
- `journal.rs` — in-memory journal: idempotent append (`Appended` /
  `DuplicateIgnored`), monotonic sequence, deterministic `replay`. The journal is
  the source of truth; replaying the same journal produces the same state.

### 1.2 Persistence `pico-store::missions`

`MissionStore`: one JSONL file per mission, validated identifiers
`[A-Za-z0-9_-]{1,64}` (no path traversal), a single writer per
mission (no lock in v1). A final torn tail (line without `\n` or truncated
JSON) is ignored on load and truncated on disk by `repair`; any
complete invalid line is corruption; an empty journal is not
replayable (`StoreError::Corruption`). `replay` delegates order validation and
idempotency to the `pico-aidv::journal` engine.

### 1.3 Git and sandbox `pico-tools`

- `git_ops.rs` — `GitWorkspace`, `GitWriteConfig`, `GitOpError`. Direct argv to
  `git`, cleared environment, hard timeout, bounded output; no destructive
  operation (`reset --hard`, `clean -fd`, force-push) exposed. Operations:
  `is_repo`, `head_sha`, `current_branch`, `is_clean`, `create_branch`,
  `commit_all`, `add_worktree`, `remove_worktree`, `diff_stat` and branch-name
  validation (`validate_branch_name`).
- `sandbox.rs` — `probe_sandbox` and `run_isolated` via bubblewrap: root path
  read-only, worktree read-write, `--unshare-net`,
  `--unshare-pid`, `--clearenv`, `--die-with-parent`, timeout and bounded output.
  **Fail-closed**: if the probe fails, `SandboxError::Unavailable` is returned
  and no command is executed.

### 1.4 Facade `pico-aidv-run::MissionService`

Deterministic orchestration (no model, no network):

- `start_mission` — validates the contract (revision 1) and all tickets
  (`Planned`), validates the full graph **before any write**, requires a blank
  journal, then journals `MissionCreated` → `Itemize` →
  `ContractRecorded` → `TicketUpserted` (each ticket) → `Do`.
- `run_ticket` — requires the `Do` phase and a `Planned`/`Open`/`Ready` ticket
  (promoted `Planned → Open → Ready`), creates the worktree from `base` via
  `git_ops`, journals `Running` with the candidate SHA, then executes each
  `CheckRun` under `run_isolated` and journals one `Evidence` per check
  (`Passed`, `Failed`, or `NotRun` + `Blocked` ticket if isolation is
  unavailable, without executing the suite). Final transition: `Checking` →
  `Accepted` if all checks pass, otherwise `Ready`.
- Ask journal (wave 5): `EventKind::AskQuestionAsked { question }` and
  `EventKind::AskAnswerRecorded { answer }`, accepted only in the `Ask` phase
  (unique question id, answer to an existing question, one single
  answer per question, non-empty texts). Replayed into
  `MissionRecord.questions` / `.answers`.
- `verify_mission` — moves `Do → Verify` if needed, evaluates the evidence against
  `candidate_sha`, applies `decide` and transitions: `Verified` → `Verified`,
  `ReturnToDo` → `Do`, `Blocked` → `Blocked` in Verify phase.
  `ReturnToItemize` and `ReturnToAsk` are not supported by the facade
  and raise a protocol error.
- `report` — `MissionService::report(mission_id, candidate_sha)` builds a
  `MissionReport` (read-only): state, phase, contract revision, ticket
  summary, `evaluation`/`decision` if contract and SHA are present (SHA by
  default: `record.candidate_sha` then last evidence), `delivery`
  (`LocalBranchVerified` if `Verified`, otherwise `None`). `render_text` produces
  a deterministic text rendering.

### 1.5 CLI `picochili aidv`

**Strictly read-only** commands (none writes to the journal nor
applies a transition; `verify` observes a decision, it does not apply
it). Default store: `<data_dir>/aidv`; `--store DIR` is a global option
of the `aidv` subcommand.

```sh
picochili aidv list --store /path/to/aidv
picochili aidv show M17 --store /path/to/aidv
picochili aidv tickets M17 --store /path/to/aidv
picochili aidv verify M17 <candidate-sha> --store /path/to/aidv
picochili aidv report M17 [--sha <candidate-sha>] --store /path/to/aidv
```

The same subset is available on Telegram: `/aidv list | show ID |
tickets ID | verify ID SHA` (read-only, same `data_dir/aidv` store).
`report` displays `pico_aidv_run::report::render_text` (state, tickets,
evaluation/decision, delivery).

Exit codes (`crates/picochili/src/aidv_cli.rs`):

| Code | Meaning |
|---|---|
| `0` | success; for `verify`, `Verified` decision |
| `2` | usage: invalid mission identifier |
| `3` | (`Policy`) for `verify`: decision other than `Verified`, or mission without contract |
| `6` | (`StorageRecovery`) unreadable store/journal or mission not found |

The store is never created by these commands; a missing store yields
"no mission" for `list` and "mission not found" (code 6) for a requested
mission.

## 2. Architecture (dataflow)

```
            MissionService (pico-aidv-run)
              │  start_mission / run_ticket / verify_mission
              ▼
   ┌─────────────────────┐        git_ops (pico-tools)
   │   MissionStore      │◄──── worktree per ticket (branch from base)
   │ pico-store::missions│        │
   └─────────┬───────────┘        ▼
             │ JSONL append + sync_all    sandbox (bwrap, fail-closed)
             │                           │  execute CheckRun (argv, env)
             ▼                           ▼
   missions/<id>.jsonl ── replay ─► MissionRecord (pico-aidv::journal/model)
                                      │  Evidence → evaluate_mission
                                      ▼
                                 decide → NextStep → transitions
```

- **Write**: the facade is the only writer; every intent and every
  result is journaled (`Event` append-only, strictly
  increasing sequence, duplicates ignored).
- **Read-back**: `MissionRecord` is always rebuilt by `replay` of the
  journal; the CLI and the engine share this read-back.
- **Execution**: one git worktree per ticket; checks are executed by
  `sandbox::run_isolated` (bubblewrap), evidence bound to
  `(contract revision, candidate SHA, check)`; any modification of the candidate
  invalidates the final evidence.

## 3. Known limits / not delivered

- **No interactive Ask flow**: the journal can now record
  questions and answers (`AskQuestionAsked` / `AskAnswerRecorded`), but nothing
  emits them yet (no contract written by a model, no interactive user
  input); `start_mission` records an already-written contract
  and goes straight to `Itemize`/`Do`.
- **No wired-up Coder/Verifier sub-agents**: `run_ticket` runs
  `CheckRun`s provided by the caller in an already-created worktree, it does not write
  code and does not delegate to a model. `verify_mission` applies the decision
  table on existing evidence, without a separate LLM verifier.
- **No budgets, PRs or GitHub Issues**: local tickets only
  (journal), no remote publication, no `external_ref` link used.
- **No Telegram/Hermes channel**: only the library and the read CLI
  exist; no conversation adapter uses AIDV.
- **No benchmarks or cost measurement**.
- **Recovery**: torn-tail journal and idempotency are handled; reconciliation
  of external actions (GitHub, processes) has no object
  since no external action is emitted. No inter-process lock
  (single writer assumed).
- **RFC §7 acceptance**: engine, facade, CLI scenarios and
  a real toolchain run (real git repo + sandbox + evidence + decision,
  see `tests/aidv_e2e.rs` and the `aidv_demo` example) are covered; a
  full run with a model and user question remains to be done.

## 4. Next steps (wave 8)

- Wave 7 delivered: direct `/aidv` toggle + **natural conversation** (the
  Telegram path is now `/aidv` → free message → questions one by
  one → contract → "yes" → plan → "yes" → parallel execution → Verify opinion
  → report), per-phase model overrides per conversation, `picochili
  aidv chat <text>` in the CLI.
- Remaining: **real-size test with a real LLM on a GitHub repository**
  (no real model call until the configured daemon has done it),
  multi-LLM arbiter (multiple opinions), explicit Do→Verify gate,
  GitHub Issues publication with reconciliation, token budgets and optional PRs,
  benchmarks and false-success measurement, PC-A01 items 2/5
  (Cargo features, non-dev CLI/Telegram), Do by full-toolset agent
  (the file-protocol `LlmCoder` is a v1).

## 5. Verification commands

```sh
cargo test -p pico-aidv          # pure engine
cargo test -p pico-aidv-run      # facade (requires git and bwrap for execution tests)
cargo test -p pico-tools --test git_ops
cargo test -p pico-tools --test sandbox
cargo test -p pico-store --test missions
cargo test -p picochili --test aidv_cli
cargo test -p picochili --test aidv_e2e
cargo test -p picochili --test aidv_telegram
cargo test -p pico-gateway
cargo test -p picochili --test aidv_chat
cargo test -p picochili --test aidv_wire
cargo test -p picochili --test aidv_chat_cli
cargo run -p pico-aidv-run --example aidv_demo        # manual demo (MissionService + run_ticket)
cargo run -p pico-aidv-run --example aidv_auto_demo   # full auto demo (auto_* + LlmCoder + parallel Do), exit 0 if Verified
```

Reference: RFC [`docs/picochili-aidv-v1.md`](picochili-aidv-v1.md).