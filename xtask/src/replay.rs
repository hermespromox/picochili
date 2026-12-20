//! Tiny self-contained semantic replay engine for Phase 0 golden fixtures.
//!
//! The engine is deliberately independent of the stub workspace crates: it
//! models the observable contract (event order, durable side effects, terminal
//! status and wording-independent semantic flags). It never compares exact
//! model prose.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct Observed {
    pub events: Vec<Value>,
    pub side_effects: Vec<Value>,
    pub terminal_status: Option<String>,
    pub semantics: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Checks {
    pub schema: bool,
    pub event_order: bool,
    pub side_effects: bool,
    pub terminal_status: bool,
    pub semantics: bool,
}

impl Checks {
    fn all_true() -> Self {
        Self {
            schema: true,
            event_order: true,
            side_effects: true,
            terminal_status: true,
            semantics: true,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplayReport {
    pub passed: bool,
    pub checks: Checks,
    pub differences: Vec<String>,
    pub observed: ObservedOut,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObservedOut {
    pub events: Vec<Value>,
    pub side_effects: Vec<Value>,
    pub terminal_status: Option<String>,
    pub semantics: BTreeMap<String, Value>,
}

struct Model {
    events: Vec<Value>,
    side_effects: Vec<Value>,
    terminal_status: Option<String>,
    semantics: BTreeMap<String, Value>,
    answer: String,
    model_requests: u64,
    model_successes: u64,
    tool_intents: u64,
    tool_dispatches: u64,
    tool_denials: u64,
    alerts_queued: u64,
    alerts_delivered: u64,
    prior_tool_replays: u64,
    memory_writes: u64,
    skills_loaded: u64,
}

impl Model {
    fn new() -> Self {
        let mut semantics = BTreeMap::new();
        semantics.insert("dispatch_after_cancel".into(), json!(false));
        semantics.insert("pending_tools_dropped".into(), json!(false));
        Self {
            events: Vec::new(),
            side_effects: Vec::new(),
            terminal_status: None,
            semantics,
            answer: String::new(),
            model_requests: 0,
            model_successes: 0,
            tool_intents: 0,
            tool_dispatches: 0,
            tool_denials: 0,
            alerts_queued: 0,
            alerts_delivered: 0,
            prior_tool_replays: 0,
            memory_writes: 0,
            skills_loaded: 0,
        }
    }

    fn event(&mut self, value: Value) {
        self.events.push(value);
    }

    fn effect(&mut self, value: Value) {
        self.side_effects.push(value);
    }

    fn finalize(mut self) -> Observed {
        self.semantics
            .insert("model_requests".into(), json!(self.model_requests));
        self.semantics
            .insert("model_successes".into(), json!(self.model_successes));
        self.semantics
            .insert("answer_nonempty".into(), json!(!self.answer.is_empty()));
        self.semantics
            .insert("tool_intents".into(), json!(self.tool_intents));
        self.semantics
            .insert("tool_dispatches".into(), json!(self.tool_dispatches));
        self.semantics
            .insert("tool_denials".into(), json!(self.tool_denials));
        self.semantics
            .insert("alerts_queued".into(), json!(self.alerts_queued));
        self.semantics
            .insert("alerts_delivered".into(), json!(self.alerts_delivered));
        self.semantics
            .insert("prior_tool_replays".into(), json!(self.prior_tool_replays));
        self.semantics
            .insert("memory_writes".into(), json!(self.memory_writes));
        self.semantics
            .insert("skills_loaded".into(), json!(self.skills_loaded));
        Observed {
            events: self.events,
            side_effects: self.side_effects,
            terminal_status: self.terminal_status,
            semantics: self.semantics,
        }
    }
}

fn req_str<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string field {key:?}"))
}

fn run_turn(
    m: &mut Model,
    session: &str,
    turn: &str,
    origin: &str,
    rounds: &Value,
    policy: &Value,
    tool_results: &Value,
) -> Result<(), String> {
    m.event(json!({"type": "turn.accepted", "session": session, "turn": turn, "origin": origin}));
    m.effect(json!({"kind": "store.append", "stream": "events", "session": session, "turn": turn, "record": "input.recorded"}));

    let allowed = policy
        .get("allowed_tools")
        .and_then(Value::as_array)
        .ok_or_else(|| "policy.allowed_tools must be an array".to_string())?;
    let rounds = rounds
        .as_array()
        .ok_or_else(|| "model_rounds must be an array".to_string())?;
    let mut seen_ids: HashSet<String> = HashSet::new();

    for (ri, round) in rounds.iter().enumerate() {
        let round_no = ri + 1;
        let items = round
            .as_array()
            .ok_or_else(|| format!("model_rounds[{ri}] must be an array"))?;
        m.model_requests += 1;
        m.event(json!({"type": "provider.request.started", "turn": turn, "round": round_no}));
        let mut pending: Vec<(String, String)> = Vec::new();
        let mut cancelled = false;

        for item in items {
            match item.get("kind").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        m.answer.push_str(text);
                    }
                    // Wording is intentionally not recorded in the event.
                    m.event(json!({"type": "model.text", "turn": turn, "round": round_no}));
                }
                Some("tool_call") => {
                    let cid = req_str(item, "call_id")?;
                    let tool = req_str(item, "tool")?;
                    if !seen_ids.insert(cid.to_string()) {
                        return Err(format!("duplicate call_id {cid} in turn {turn}"));
                    }
                    m.event(json!({"type": "tool.call_assembled", "turn": turn, "round": round_no, "call_id": cid, "tool": tool}));
                    pending.push((cid.to_string(), tool.to_string()));
                }
                Some("cancel") => {
                    let dropped = !pending.is_empty();
                    m.event(json!({"type": "network.cancelled", "turn": turn, "round": round_no}));
                    m.event(json!({"type": "turn.cancelled", "turn": turn}));
                    m.effect(json!({"kind": "store.append", "stream": "events", "session": session, "turn": turn, "record": "turn.terminal", "status": "cancelled"}));
                    m.semantics
                        .insert("pending_tools_dropped".into(), json!(dropped));
                    m.terminal_status = Some("cancelled".into());
                    cancelled = true;
                    break;
                }
                Some("done") => break,
                other => return Err(format!("unsupported model stream item {other:?}")),
            }
        }

        if cancelled {
            return Ok(());
        }

        m.event(json!({"type": "provider.round_completed", "turn": turn, "round": round_no}));

        // Execute completed calls in provider order. A cancelled round never
        // reaches this point.
        for (cid, tool) in pending {
            let is_allowed = allowed.iter().any(|v| v.as_str() == Some(tool.as_str()));
            if is_allowed {
                m.tool_intents += 1;
                m.event(json!({"type": "tool.intent_persisted", "turn": turn, "call_id": cid, "tool": tool}));
                m.effect(json!({"kind": "store.append", "stream": "events", "session": session, "turn": turn, "record": "tool.intent", "call_id": cid, "tool": tool}));
                m.tool_dispatches += 1;
                m.event(
                    json!({"type": "tool.dispatched", "turn": turn, "call_id": cid, "tool": tool}),
                );
                let status = tool_results
                    .get(&cid)
                    .and_then(Value::as_str)
                    .unwrap_or("ok");
                m.event(json!({"type": "tool.result_persisted", "turn": turn, "call_id": cid, "status": status}));
                m.effect(json!({"kind": "store.append", "stream": "events", "session": session, "turn": turn, "record": "tool.result", "call_id": cid, "status": status}));
                m.event(json!({"type": "tool.completed", "turn": turn, "call_id": cid, "status": status}));
            } else {
                m.tool_denials += 1;
                m.event(json!({"type": "tool.denied", "turn": turn, "call_id": cid, "tool": tool, "reason": "policy_denied"}));
                m.event(json!({"type": "tool.result_persisted", "turn": turn, "call_id": cid, "status": "denied"}));
                m.effect(json!({"kind": "store.append", "stream": "events", "session": session, "turn": turn, "record": "tool.result", "call_id": cid, "status": "denied", "reason": "policy_denied"}));
            }
        }
    }

    m.event(json!({"type": "turn.completed", "turn": turn, "status": "completed"}));
    m.effect(json!({"kind": "store.append", "stream": "events", "session": session, "turn": turn, "record": "turn.terminal", "status": "completed"}));
    m.terminal_status = Some("completed".into());
    Ok(())
}

fn run_turn_scenario(m: &mut Model, inputs: &Value) -> Result<(), String> {
    let session = req_str(inputs, "session_id")?;
    let turn = req_str(inputs, "turn_id")?;
    let origin = req_str(inputs, "origin")?;
    let rounds = inputs
        .get("model_rounds")
        .ok_or_else(|| "missing model_rounds".to_string())?;
    let policy = inputs
        .get("policy")
        .ok_or_else(|| "missing policy".to_string())?;
    let tool_results = inputs
        .get("tool_results")
        .cloned()
        .unwrap_or_else(|| json!({}));
    run_turn(m, session, turn, origin, rounds, policy, &tool_results)
}

fn run_resume(m: &mut Model, inputs: &Value) -> Result<(), String> {
    let session = req_str(inputs, "session_id")?;
    let prior = inputs
        .get("prior")
        .ok_or_else(|| "missing prior".to_string())?;
    let prior_turn = req_str(prior, "turn_id")?;
    let records = prior
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| "prior.records must be an array".to_string())?;

    m.event(json!({"type": "session.resumed", "session": session}));
    m.event(json!({"type": "recovery.scan", "session": session, "prior_turn": prior_turn}));

    let has_terminal = records.iter().any(|r| {
        matches!(
            r.get("kind").and_then(Value::as_str),
            Some("turn.terminal" | "turn.completed" | "turn.cancelled")
        )
    });
    let mut intents: Vec<&str> = Vec::new();
    let mut results: HashSet<&str> = HashSet::new();
    for r in records {
        match r.get("kind").and_then(Value::as_str) {
            Some("tool.intent") => {
                if let Some(cid) = r.get("call_id").and_then(Value::as_str) {
                    intents.push(cid);
                }
            }
            Some("tool.result") => {
                if let Some(cid) = r.get("call_id").and_then(Value::as_str) {
                    results.insert(cid);
                }
            }
            _ => {}
        }
    }
    let uncertain: Vec<&str> = intents
        .into_iter()
        .filter(|cid| !results.contains(cid))
        .collect();

    if !has_terminal {
        m.event(
            json!({"type": "recovery.turn_interrupted", "session": session, "turn": prior_turn}),
        );
    }
    if let Some(cid) = uncertain.first() {
        m.event(json!({"type": "recovery.external_outcome_uncertain", "session": session, "turn": prior_turn, "call_id": cid}));
    }
    m.semantics.insert(
        "uncertain_outcomes_surfaced".into(),
        json!(!uncertain.is_empty()),
    );
    m.semantics
        .insert("interrupted_turn_surfaced".into(), json!(!has_terminal));
    m.prior_tool_replays = 0;

    let turn = inputs
        .get("turn")
        .ok_or_else(|| "missing turn object".to_string())?;
    let turn_id = req_str(turn, "id")?;
    let origin = req_str(turn, "origin")?;
    let rounds = turn
        .get("model_rounds")
        .ok_or_else(|| "turn.model_rounds missing".to_string())?;
    let policy = inputs
        .get("policy")
        .ok_or_else(|| "missing policy".to_string())?;
    let tool_results = turn
        .get("tool_results")
        .cloned()
        .unwrap_or_else(|| json!({}));
    run_turn(m, session, turn_id, origin, rounds, policy, &tool_results)
}

fn run_memory_correction(m: &mut Model, inputs: &Value) -> Result<(), String> {
    let scope = req_str(inputs, "scope")?;
    let initial = inputs
        .get("initial")
        .ok_or_else(|| "missing initial".to_string())?;
    let mut revision = initial
        .get("revision")
        .and_then(Value::as_u64)
        .ok_or_else(|| "initial.revision must be an integer".to_string())?;
    let mut content = initial
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| "initial.content must be a string".to_string())?
        .to_string();

    m.event(
        json!({"type": "memory.loaded", "scope": scope, "revision": revision, "phase": "initial"}),
    );

    let proposals = inputs
        .get("proposals")
        .and_then(Value::as_array)
        .ok_or_else(|| "proposals must be an array".to_string())?;
    let mut unconfirmed_applied = false;
    let mut corrected_text = String::new();
    let mut old_text = String::new();

    for p in proposals {
        let proposal_id = req_str(p, "proposal_id")?;
        let op = req_str(p, "op")?;
        let old = req_str(p, "old")?;
        let new = req_str(p, "new")?;
        let confirmed = p.get("confirmed").and_then(Value::as_bool).unwrap_or(false);
        m.event(json!({"type": "memory.edit_proposed", "scope": scope, "proposal": proposal_id, "op": op}));
        if !confirmed {
            m.event(json!({"type": "memory.confirmation_required", "scope": scope, "proposal": proposal_id}));
            continue;
        }
        m.event(json!({"type": "memory.edit_confirmed", "scope": scope, "proposal": proposal_id}));
        if op != "replace" {
            return Err(format!("unsupported memory op {op:?}"));
        }
        if !content.contains(old) {
            return Err(format!(
                "memory correction preimage not found for proposal {proposal_id}"
            ));
        }
        content = content.replacen(old, new, 1);
        revision += 1;
        m.memory_writes += 1;
        corrected_text = new.to_string();
        old_text = old.to_string();
        m.event(json!({"type": "memory.updated", "scope": scope, "revision": revision, "op": "replace"}));
        m.effect(json!({
            "kind": "memory.write",
            "scope": scope,
            "revision": revision,
            "atomic": true,
            "contains": new,
            "old_text_present": content.contains(old)
        }));
    }

    if inputs
        .get("restart")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        m.event(json!({"type": "memory.reloaded", "scope": scope, "revision": revision}));
    }

    if m.memory_writes == 0 {
        unconfirmed_applied = false;
    }
    m.semantics
        .insert("memory_revision".into(), json!(revision));
    m.semantics.insert(
        "memory_contains_corrected".into(),
        json!(!corrected_text.is_empty() && content.contains(&corrected_text)),
    );
    m.semantics.insert(
        "memory_old_text_absent".into(),
        json!(!old_text.is_empty() && !content.contains(&old_text)),
    );
    m.semantics.insert(
        "memory_unconfirmed_applied".into(),
        json!(unconfirmed_applied),
    );
    Ok(())
}

fn run_skill_lookup(m: &mut Model, inputs: &Value) -> Result<(), String> {
    let catalog = inputs
        .get("catalog")
        .and_then(Value::as_array)
        .ok_or_else(|| "catalog must be an array".to_string())?;
    let request = inputs
        .get("request")
        .ok_or_else(|| "missing request".to_string())?;
    let name = req_str(request, "name")?;
    let turn = req_str(request, "turn_id")?;
    let page_size = inputs
        .get("catalog_page_size")
        .and_then(Value::as_u64)
        .unwrap_or(8);
    if page_size == 0 {
        return Err("catalog_page_size must be positive".to_string());
    }

    let entries: Vec<Value> = catalog
        .iter()
        .map(|s| {
            json!({
                "name": s.get("name").and_then(Value::as_str).unwrap_or(""),
                "description": s.get("description").and_then(Value::as_str).unwrap_or("")
            })
        })
        .collect();
    m.event(json!({
        "type": "skill.catalog_page",
        "page": 1,
        "page_size": page_size,
        "count": entries.len(),
        "entries": entries
    }));
    m.event(json!({"type": "skill.lookup_requested", "name": name, "turn": turn}));
    let skill = catalog
        .iter()
        .find(|s| s.get("name").and_then(Value::as_str) == Some(name))
        .ok_or_else(|| format!("skill {name:?} not found in catalog"))?;
    let path = req_str(skill, "path")?;
    let body = req_str(skill, "body")?;
    if body.len() > 32 * 1024 {
        return Err(format!("skill {name:?} body exceeds 32 KiB limit"));
    }
    m.skills_loaded += 1;
    m.event(json!({"type": "skill.body_loaded", "name": name, "path": path, "bytes": body.len()}));
    m.effect(json!({"kind": "skill.read", "name": name, "path": path, "body_bytes": body.len()}));
    m.semantics.insert(
        "catalog_entries_with_bodies".into(),
        json!(entries.iter().any(|e| e.get("body").is_some())),
    );
    Ok(())
}

fn run_scheduled_check(m: &mut Model, inputs: &Value) -> Result<(), String> {
    let job = inputs.get("job").ok_or_else(|| "missing job".to_string())?;
    let job_id = req_str(job, "job_id")?;
    let host = req_str(job, "host")?;
    let scheduled_for = req_str(job, "scheduled_for")?;
    let model_enabled = job
        .get("model_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let run_id = req_str(inputs, "run_id")?;
    let probe = inputs
        .get("probe")
        .ok_or_else(|| "missing probe".to_string())?;
    let result = req_str(probe, "result")?;
    let before = inputs
        .get("host_state")
        .and_then(|h| h.get("consecutive_failures_before"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let state_before = inputs
        .get("host_state")
        .and_then(|h| h.get("state_before"))
        .and_then(Value::as_str)
        .unwrap_or("healthy");

    m.event(json!({"type": "schedule.tick", "job": job_id, "run": run_id, "scheduled_for": scheduled_for}));
    m.event(json!({"type": "probe.started", "host": host, "run": run_id}));
    match result {
        "failed" => {
            let stage = probe
                .get("stage")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            m.event(json!({"type": "probe.failed", "host": host, "stage": stage}));
            m.effect(json!({"kind": "store.append", "stream": "observations", "host": host, "run": run_id, "result": "failed", "stage": stage}));
            let failures = before + 1;
            let new_state = if failures >= 3 { "open" } else { "suspect" };
            m.event(json!({"type": "host.state_changed", "host": host, "from": state_before, "to": new_state, "consecutive_failures": failures}));
            m.effect(json!({"kind": "store.append", "stream": "host_state", "host": host, "state": new_state, "consecutive_failures": failures}));
            m.semantics
                .insert("consecutive_failures".into(), json!(failures));
            m.semantics.insert("host_state".into(), json!(new_state));
        }
        "ok" => {
            m.event(json!({"type": "probe.ok", "host": host, "run": run_id}));
            m.effect(json!({"kind": "store.append", "stream": "observations", "host": host, "run": run_id, "result": "ok"}));
            m.event(json!({"type": "host.state_changed", "host": host, "from": state_before, "to": "healthy", "consecutive_failures": 0}));
            m.effect(json!({"kind": "store.append", "stream": "host_state", "host": host, "state": "healthy", "consecutive_failures": 0}));
            m.semantics.insert("consecutive_failures".into(), json!(0));
            m.semantics.insert("host_state".into(), json!("healthy"));
        }
        other => return Err(format!("unsupported probe result {other:?}")),
    }

    if model_enabled {
        // Deterministic checks default to model-free; this branch exists to
        // make an accidental model dependency visible in replay.
        m.model_requests += 1;
    }
    m.semantics.insert("alerts_queued".into(), json!(0));
    Ok(())
}

fn run_outage(m: &mut Model, inputs: &Value) -> Result<(), String> {
    let host = req_str(inputs, "host")?;
    let incident = req_str(inputs, "incident_id")?;
    let failures = inputs
        .get("failures")
        .and_then(Value::as_array)
        .ok_or_else(|| "failures must be an array".to_string())?;
    let successes = inputs
        .get("successes")
        .and_then(Value::as_array)
        .ok_or_else(|| "successes must be an array".to_string())?;
    let fail_threshold = inputs
        .get("failures_to_open")
        .and_then(Value::as_u64)
        .unwrap_or(3);
    let success_threshold = inputs
        .get("successes_to_close")
        .and_then(Value::as_u64)
        .unwrap_or(2);
    let job_id = inputs
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("job-lab-probe");

    let mut consecutive_failures = 0u64;
    let mut incident_open = false;
    let mut incident_opened_after: Option<u64> = None;
    let mut incident_closed_after: Option<u64> = None;
    let mut alert_queued = false;
    let mut alert_delivered = false;
    let mut alerts_queued_count = 0u64;
    let mut alerts_delivered_count = 0u64;

    for f in failures {
        let run = req_str(f, "run_id")?;
        let stage = f.get("stage").and_then(Value::as_str).unwrap_or("unknown");
        m.event(json!({"type": "schedule.tick", "job": job_id, "run": run}));
        m.event(json!({"type": "probe.started", "host": host, "run": run}));
        m.event(json!({"type": "probe.failed", "host": host, "stage": stage}));
        m.effect(json!({"kind": "store.append", "stream": "observations", "host": host, "run": run, "result": "failed", "stage": stage}));
        consecutive_failures += 1;
        if consecutive_failures < fail_threshold {
            m.event(json!({"type": "host.state_changed", "host": host, "state": "suspect", "consecutive_failures": consecutive_failures}));
        } else if consecutive_failures == fail_threshold && !incident_open {
            incident_open = true;
            incident_opened_after = Some(consecutive_failures);
            m.event(json!({"type": "incident.opened", "host": host, "incident": incident, "consecutive_failures": consecutive_failures}));
            m.effect(json!({"kind": "store.append", "stream": "incidents", "incident": incident, "record": "incident.opened", "host": host}));
            m.event(
                json!({"type": "alert.queued", "incident": incident, "model_independent": true}),
            );
            alerts_queued_count += 1;
            alert_queued = true;
            m.event(
                json!({"type": "outbox.persisted", "alert": "alert-001", "incident": incident}),
            );
            m.effect(json!({"kind": "outbox.persist", "alert": "alert-001", "incident": incident}));
            m.event(json!({"type": "outbox.delivery_attempted", "alert": "alert-001", "network": "down"}));
            m.event(json!({"type": "outbox.delivery_failed", "alert": "alert-001", "reason": "network_unavailable"}));
            m.event(json!({"type": "outbox.retry_scheduled", "alert": "alert-001", "attempt": 1}));
            m.effect(json!({"kind": "outbox.update", "alert": "alert-001", "attempts": 1, "status": "pending"}));
        }
    }

    let model_attempt = inputs
        .get("model_probe")
        .ok_or_else(|| "missing model_probe".to_string())?;
    let turn = req_str(model_attempt, "turn_id")?;
    let model_available = model_attempt
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    m.model_requests += 1;
    if model_available {
        m.model_successes += 1;
        m.event(json!({"type": "model.request.completed", "turn": turn}));
    } else {
        m.event(
            json!({"type": "model.request.failed", "turn": turn, "reason": "provider_unavailable"}),
        );
        m.event(json!({"type": "degraded.model_unavailable", "probes_continue": true}));
    }

    let rebooted = inputs
        .get("reboot_after_queue")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if rebooted {
        m.event(json!({"type": "system.restarting"}));
        let pending = u64::from(alert_queued && !alert_delivered);
        m.event(json!({"type": "outbox.reloaded", "pending": pending}));
    }

    let network_initial = inputs
        .get("network")
        .and_then(|n| n.get("initial"))
        .and_then(Value::as_str)
        .unwrap_or("down");
    if network_initial == "down" && alert_queued && !alert_delivered {
        m.event(
            json!({"type": "outbox.delivery_attempted", "alert": "alert-001", "network": "up"}),
        );
        m.event(json!({"type": "alert.delivered", "alert": "alert-001", "incident": incident}));
        m.effect(json!({"kind": "outbox.update", "alert": "alert-001", "attempts": 2, "status": "delivered"}));
        alert_delivered = true;
        alerts_delivered_count += 1;
    }

    let mut consecutive_successes = 0u64;
    for s in successes {
        let run = req_str(s, "run_id")?;
        m.event(json!({"type": "schedule.tick", "job": job_id, "run": run}));
        m.event(json!({"type": "probe.started", "host": host, "run": run}));
        m.event(json!({"type": "probe.ok", "host": host, "run": run}));
        m.effect(json!({"kind": "store.append", "stream": "observations", "host": host, "run": run, "result": "ok"}));
        consecutive_failures = 0;
        consecutive_successes += 1;
        if incident_open && consecutive_successes < success_threshold {
            m.event(json!({"type": "incident.recovering", "host": host, "incident": incident, "consecutive_successes": consecutive_successes}));
            m.effect(json!({"kind": "store.append", "stream": "incidents", "incident": incident, "record": "incident.recovering", "host": host}));
        } else if incident_open && consecutive_successes == success_threshold {
            incident_closed_after = Some(consecutive_successes);
            m.event(json!({"type": "incident.closed", "host": host, "incident": incident, "consecutive_successes": consecutive_successes}));
            m.effect(json!({"kind": "store.append", "stream": "incidents", "incident": incident, "record": "incident.closed", "host": host}));
            incident_open = false;
        }
    }
    let _ = consecutive_failures;

    m.alerts_queued += alerts_queued_count;
    m.alerts_delivered += alerts_delivered_count;
    m.semantics.insert(
        "incident_opened_after_failures".into(),
        json!(incident_opened_after),
    );
    m.semantics.insert(
        "incident_closed_after_successes".into(),
        json!(incident_closed_after),
    );
    m.semantics.insert(
        "duplicate_alerts".into(),
        json!(alerts_delivered_count.saturating_sub(1)),
    );
    m.semantics.insert(
        "incident_survived_reboot".into(),
        json!(rebooted && alert_delivered),
    );
    m.semantics.insert(
        "probes_continued_during_model_outage".into(),
        json!(!model_available),
    );
    Ok(())
}

pub fn replay_fixture(fixture: &Value) -> Result<ReplayReport, String> {
    let schema_ok = fixture.get("schema_version").and_then(Value::as_str) == Some("1");
    if !schema_ok {
        return Err("schema_version must be the string \"1\"".to_string());
    }
    let scenario = req_str(fixture, "scenario")?;
    let inputs = fixture
        .get("inputs")
        .ok_or_else(|| "missing inputs".to_string())?;

    let mut model = Model::new();
    match scenario {
        "text_turn" | "two_tool_calls" | "denied_tool" | "cancellation" => {
            run_turn_scenario(&mut model, inputs)?
        }
        "resume" => run_resume(&mut model, inputs)?,
        "memory_correction" => run_memory_correction(&mut model, inputs)?,
        "skill_lookup" => run_skill_lookup(&mut model, inputs)?,
        "scheduled_check" => run_scheduled_check(&mut model, inputs)?,
        "outage" => run_outage(&mut model, inputs)?,
        other => return Err(format!("unknown scenario {other:?}")),
    }
    let observed = model.finalize();
    let expected = fixture
        .get("expected")
        .ok_or_else(|| "missing expected".to_string())?;
    let (checks, differences) = compare(expected, &observed);
    let passed = differences.is_empty();
    Ok(ReplayReport {
        passed,
        checks,
        differences,
        observed: ObservedOut {
            events: observed.events,
            side_effects: observed.side_effects,
            terminal_status: observed.terminal_status,
            semantics: observed.semantics,
        },
    })
}

/// Semantic subset match: every field present in `expected` must be present in
/// `observed` with a matching value. Extra diagnostic fields in produced events
/// and effects are ignored. Arrays must have equal length and match in order.
pub fn value_matches(expected: &Value, observed: &Value) -> bool {
    match (expected, observed) {
        (Value::Object(e), Value::Object(o)) => e
            .iter()
            .all(|(k, ev)| o.get(k).is_some_and(|ov| value_matches(ev, ov))),
        (Value::Array(e), Value::Array(o)) => {
            e.len() == o.len() && e.iter().zip(o.iter()).all(|(ev, ov)| value_matches(ev, ov))
        }
        _ => expected == observed,
    }
}

fn compare_list(
    label: &str,
    expected: &Value,
    observed: &[Value],
    diffs: &mut Vec<String>,
) -> bool {
    let Some(exp) = expected.as_array() else {
        diffs.push(format!("{label}: expected value is not an array"));
        return false;
    };
    let mut ok = true;
    if exp.len() != observed.len() {
        diffs.push(format!(
            "{label}: length mismatch, expected {}, observed {}",
            exp.len(),
            observed.len()
        ));
        ok = false;
    }
    for i in 0..exp.len().max(observed.len()) {
        match (exp.get(i), observed.get(i)) {
            (Some(e), Some(o)) => {
                if !value_matches(e, o) {
                    diffs.push(format!(
                        "{label}[{i}]: expected {}, observed {}",
                        compact(e),
                        compact(o)
                    ));
                    ok = false;
                }
            }
            (Some(e), None) => {
                diffs.push(format!(
                    "{label}[{i}]: missing from observed; expected {}",
                    compact(e)
                ));
                ok = false;
            }
            (None, Some(o)) => {
                diffs.push(format!(
                    "{label}[{i}]: unexpected in observed: {}",
                    compact(o)
                ));
                ok = false;
            }
            (None, None) => {}
        }
    }
    ok
}

fn compact(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "<unprintable>".to_string())
}

fn compare(expected: &Value, observed: &Observed) -> (Checks, Vec<String>) {
    let mut checks = Checks::all_true();
    let mut diffs = Vec::new();

    let exp_events = expected.get("event_order").unwrap_or(&Value::Null);
    checks.event_order = compare_list("event_order", exp_events, &observed.events, &mut diffs);

    let exp_effects = expected.get("side_effects").unwrap_or(&Value::Null);
    checks.side_effects = compare_list(
        "side_effects",
        exp_effects,
        &observed.side_effects,
        &mut diffs,
    );

    let exp_terminal = expected.get("terminal_status").unwrap_or(&Value::Null);
    let obs_terminal = match &observed.terminal_status {
        Some(s) => Value::String(s.clone()),
        None => Value::Null,
    };
    if exp_terminal != &obs_terminal {
        checks.terminal_status = false;
        diffs.push(format!(
            "terminal_status: expected {}, observed {}",
            compact(exp_terminal),
            compact(&obs_terminal)
        ));
    }

    match expected.get("semantics").and_then(Value::as_object) {
        Some(exp_sem) => {
            for (key, exp_val) in exp_sem {
                match observed.semantics.get(key) {
                    Some(obs_val) if obs_val == exp_val => {}
                    Some(obs_val) => {
                        checks.semantics = false;
                        diffs.push(format!(
                            "semantics.{key}: expected {}, observed {}",
                            compact(exp_val),
                            compact(obs_val)
                        ));
                    }
                    None => {
                        checks.semantics = false;
                        diffs.push(format!(
                            "semantics.{key}: missing from observed; expected {}",
                            compact(exp_val)
                        ));
                    }
                }
            }
        }
        None => {
            checks.semantics = false;
            diffs.push("expected.semantics must be an object".to_string());
        }
    }

    (checks, diffs)
}

pub fn run_replay_cli(path: &str) -> (i32, Value) {
    let fixture_path = Path::new(path);
    let fixture = match fs::read_to_string(fixture_path)
        .map_err(|e| format!("read {}: {e}", fixture_path.display()))
        .and_then(|s| {
            serde_json::from_str::<Value>(&s)
                .map_err(|e| format!("parse {}: {e}", fixture_path.display()))
        }) {
        Ok(v) => v,
        Err(e) => {
            return (
                1,
                json!({
                    "tool": "xtask-replay",
                    "fixture": path,
                    "passed": false,
                    "error": e
                }),
            );
        }
    };
    let id = fixture.get("id").cloned().unwrap_or(Value::Null);
    let scenario = fixture.get("scenario").cloned().unwrap_or(Value::Null);
    match replay_fixture(&fixture) {
        Ok(report) => {
            let passed = report.passed;
            (
                if passed { 0 } else { 1 },
                json!({
                    "tool": "xtask-replay",
                    "fixture": path,
                    "id": id,
                    "scenario": scenario,
                    "passed": report.passed,
                    "checks": report.checks,
                    "differences": report.differences,
                    "observed": report.observed
                }),
            )
        }
        Err(e) => (
            1,
            json!({
                "tool": "xtask-replay",
                "fixture": path,
                "id": id,
                "scenario": scenario,
                "passed": false,
                "error": e
            }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn golden_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/golden")
    }

    fn load_all() -> Vec<(PathBuf, Value)> {
        let mut files: Vec<PathBuf> = fs::read_dir(golden_dir())
            .expect("fixtures/golden directory")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|p| {
                let text = fs::read_to_string(&p).expect("read fixture");
                let value: Value = serde_json::from_str(&text).expect("parse fixture");
                (p, value)
            })
            .collect()
    }

    #[test]
    fn all_golden_fixtures_cover_required_scenarios_and_pass() {
        let fixtures = load_all();
        assert_eq!(fixtures.len(), 9, "expected nine Phase 0 fixtures");
        let mut scenarios: HashSet<String> = HashSet::new();
        for (path, fixture) in &fixtures {
            scenarios.insert(req_str(fixture, "scenario").unwrap().to_string());
            let report = replay_fixture(fixture).unwrap_or_else(|e| {
                panic!("{} failed to replay: {e}", path.display());
            });
            assert!(
                report.passed,
                "{} failed replay: {:?}",
                path.display(),
                report.differences
            );
            assert!(!req_str(fixture, "id").unwrap().is_empty());
            assert!(fixture.get("description").and_then(Value::as_str).is_some());
        }
        for required in [
            "text_turn",
            "two_tool_calls",
            "denied_tool",
            "cancellation",
            "resume",
            "memory_correction",
            "skill_lookup",
            "scheduled_check",
            "outage",
        ] {
            assert!(
                scenarios.contains(required),
                "missing required scenario {required}"
            );
        }
    }

    #[test]
    fn mutated_expectation_is_rejected() {
        let (_, mut fixture) = load_all()
            .into_iter()
            .find(|(p, _)| p.file_name().and_then(|s| s.to_str()) == Some("p0.2-01-text-turn.json"))
            .expect("text turn fixture");

        // Drop one expected event: must fail with event_order diff.
        let events = fixture["expected"]["event_order"].as_array_mut().unwrap();
        events.pop();
        let report = replay_fixture(&fixture).expect("replay runs");
        assert!(!report.passed);
        assert!(!report.checks.event_order);

        // Side-effect mismatch: must fail with side_effects diff.
        let (_, mut fixture2) = load_all()
            .into_iter()
            .find(|(p, _)| p.file_name().and_then(|s| s.to_str()) == Some("p0.2-01-text-turn.json"))
            .expect("text turn fixture");
        fixture2["expected"]["side_effects"][0]["record"] = json!("wrong.record");
        let report2 = replay_fixture(&fixture2).expect("replay runs");
        assert!(!report2.passed);
        assert!(!report2.checks.side_effects);

        // Semantic flag mismatch: must fail with semantics diff.
        let (_, mut fixture3) = load_all()
            .into_iter()
            .find(|(p, _)| p.file_name().and_then(|s| s.to_str()) == Some("p0.2-01-text-turn.json"))
            .expect("text turn fixture");
        fixture3["expected"]["semantics"]["answer_nonempty"] = json!(false);
        let report3 = replay_fixture(&fixture3).expect("replay runs");
        assert!(!report3.passed);
        assert!(!report3.checks.semantics);
    }

    #[test]
    fn wording_change_does_not_change_semantic_replay() {
        let (_, base) = load_all()
            .into_iter()
            .find(|(p, _)| p.file_name().and_then(|s| s.to_str()) == Some("p0.2-01-text-turn.json"))
            .expect("text turn fixture");
        let original = replay_fixture(&base).expect("baseline replay");
        assert!(original.passed);

        let mut reworded = base.clone();
        reworded["inputs"]["model_rounds"][0][0]["text"] =
            json!("Totally different wording that still means the check is healthy.");
        let changed = replay_fixture(&reworded).expect("reworded replay");
        assert!(
            changed.passed,
            "reworded fixture must still pass: {:?}",
            changed.differences
        );
        assert_eq!(original.observed.events, changed.observed.events);
        assert_eq!(
            original.observed.side_effects,
            changed.observed.side_effects
        );
    }

    #[test]
    fn subset_matching_ignores_extra_observed_fields() {
        let expected = json!({"type": "turn.completed", "status": "completed"});
        let observed = json!({"type": "turn.completed", "status": "completed", "debug_id": 7});
        assert!(value_matches(&expected, &observed));
        let wrong = json!({"type": "turn.completed", "status": "cancelled"});
        assert!(!value_matches(&expected, &wrong));
    }
}
