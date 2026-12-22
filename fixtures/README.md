# Phase 0 golden fixtures (P0.2)

Sanitized, deterministic fixtures for the PicoHermes reference behavior. They are
plain JSON data, not a Cargo workspace member (`Cargo.toml` excludes `fixtures`).
No credentials, tokens, real chat IDs, hostnames, IP addresses or user content
appear here: identifiers are synthetic (`lab`, `session-*`, `turn-*`,
`probe-*`, `*.invalid` is not even needed), and "model" text is synthetic.

The replay engine (`xtask replay <fixture.json>`) is a small self-contained
state model in `xtask/src/replay.rs`; it does not import the stub workspace
crates.

## Schema (version `"1"`)

Every fixture is a single JSON object:

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | string | Must be `"1"`. |
| `id` | string | Stable fixture ID, unique across `fixtures/golden/`. |
| `scenario` | string | One of `text_turn`, `two_tool_calls`, `denied_tool`, `cancellation`, `resume`, `memory_correction`, `skill_lookup`, `scheduled_check`, `outage`. |
| `title` | string | Short human summary. |
| `description` | string | What contract and failure mode the fixture pins down. |
| `inputs` | object | Scenario-specific scripted inputs (below). |
| `expected.terminal_status` | string or null | `completed`, `cancelled`, or `null` for non-turn scenarios. |
| `expected.event_order` | array of objects | Ordered contract events. Each object has a `type` plus semantic fields (IDs, tool names, statuses). Wording is never included. |
| `expected.side_effects` | array of objects | Ordered durable or external effects with a `kind` plus semantic fields. |
| `expected.semantics` | object | Wording-independent scalar flags/counters (`answer_nonempty`, `tool_dispatches`, `model_requests`, `duplicate_alerts`, ...). Exact value match per key. |

### Comparison semantics

`xtask replay` derives events, side effects, terminal status and semantic flags
from `inputs`, then compares them with `expected`:

- **Event order** must match exactly in length and order. For each event,
  every field present in the expected object must exist in the observed event
  with a matching value. Extra diagnostic fields produced by the model are
  ignored.
- **Side effects** are compared the same way, in order. This checks durable
  record kind/stream/IDs/statuses, tool intent and result pairing, outbox
  updates, memory writes and skill reads without depending on model prose.
- **Terminal status** is compared exactly (`null` included).
- **Semantics** keys listed in `expected.semantics` must match exactly in the
  observed semantic map; counters and flags are derived from the simulated
  behavior (for example `memory_revision`, `tool_dispatches`,
  `incident_opened_after_failures`, `duplicate_alerts`).
- **Model wording is ignored.** `model_rounds[].text` is accumulated to
  compute `answer_nonempty`, but text is never emitted into events or
  compared literally. A unit test rewrites the text in the text-turn fixture
  and asserts replay still passes with identical events/side effects.

Arrays inside a value are compared with equal length and element-wise subset
matching, so lists such as `skill.catalog_page.entries` must have the same
number of entries in the same order but ignore extra fields.

## Scenario inputs

All turn-like scenarios (`text_turn`, `two_tool_calls`, `denied_tool`,
`cancellation`) use:

- `session_id`, `turn_id`, `origin` (`cli` or `telegram`)
- `model_rounds`: array of provider rounds; each round is an ordered array of
  stream items:
  - `{"kind":"text","text":"..."}`
  - `{"kind":"tool_call","call_id":"...","tool":"..."}`
  - `{"kind":"cancel"}`
  - `{"kind":"done","finish_reason":"..."}`
- `policy.allowed_tools`: tools that may execute; anything else is denied
- `tool_results`: map of `call_id` to result status (`"ok"`)

`resume` adds `prior.turn_id` and `prior.records` (durable records already on
disk), plus a `turn` object with `id`, `origin`, `model_rounds` and optional
`tool_results`.

`memory_correction` uses `scope`, `initial.revision`, `initial.content`,
`proposals` (`proposal_id`, `op`, `old`, `new`, `confirmed`) and `restart`.
An unconfirmed proposal must not produce a `memory.write`; a confirmed one is
an atomic write that bumps the revision and is reloaded after restart.

`skill_lookup` uses `catalog` entries (`name`, `description`, `path`, `body`),
a `request` (`name`, `turn_id`, `origin`) and `catalog_page_size`. Only the
requested body is loaded; catalog pages contain name/description only; bodies
over 32 KiB are rejected.

`scheduled_check` uses a model-free `job` (`job_id`, `host`, `interval_secs`,
`kind`, `model_enabled`, `scheduled_for`), a `run_id`, a `probe` result and
the prior `host_state`. It asserts zero model requests and no alert below the
three-failure threshold.

`outage` combines the first acceptance story: three failed probes open one
incident and queue one alert independently of the model, WAN-down delivery
fails and retries, a restart reloads the pending outbox, WAN-up delivers
exactly one alert, and two successful probes move `recovering` then close the
incident. It also asserts `duplicate_alerts == 0`.

## Fixture list

| File | Scenario | Pins down |
|---|---|---|
| `golden/p0.2-01-text-turn.json` | `text_turn` | Input recorded before accept, streamed text, single terminal state. |
| `golden/p0.2-02-two-tool-calls.json` | `two_tool_calls` | Two calls with stable IDs executed in provider order, intent/result pairing before the next model round. |
| `golden/p0.2-03-denied-tool.json` | `denied_tool` | Policy denial persisted as the call's result; no intent/dispatch/external effect. |
| `golden/p0.2-04-cancellation.json` | `cancellation` | Assembled call is dropped on cancel; no dispatch; terminal status `cancelled` once. |
| `golden/p0.2-05-resume.json` | `resume` | Recovery surfaces interrupted turn and uncertain tool outcome; no prior tool replay; new turn proceeds. |
| `golden/p0.2-06-memory-correction.json` | `memory_correction` | Confirmation required; atomic replacement; revision bump; survives restart; old text absent. |
| `golden/p0.2-07-skill-lookup.json` | `skill_lookup` | Paged catalog metadata only; on-demand body read; size bound. |
| `golden/p0.2-08-scheduled-check.json` | `scheduled_check` | Deterministic 30 s probe, no model call, observation + suspect state persisted, no alert at 1 failure. |
| `golden/p0.2-09-outage.json` | `outage` | Incident open at 3 failures, queued alert independent of model, outbox survives restart, one delivery, close at 2 successes. |

## Run

From the repository root:

```sh
export CARGO_TARGET_DIR=<shared-target-dir>
cargo build --locked -p xtask
"$CARGO_TARGET_DIR/debug/xtask" replay fixtures/golden/p0.2-01-text-turn.json
```

`replay` prints a JSON report to stdout and exits `0` on pass, `1` on failure
(or malformed fixture), `2` on usage error. `scripts/q02-smoke.sh` replays all
nine fixtures and runs the cgroup smoke, negative control and inventory.

## Adding a fixture

1. Use schema version `"1"` and synthetic values only; never copy real tokens,
   chat IDs, private hostnames or user content.
2. Keep expected fields semantic: IDs, tools, record kinds, statuses, counts
   and flags. Never assert model wording.
3. Add the JSON file under `fixtures/golden/`, run `xtask replay` and
   `cargo test -p xtask --locked`. Update this table.
4. If a new scenario is needed, extend `xtask/src/replay.rs` and the required
   scenario list in its unit test.