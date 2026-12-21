//! Incident state machine per (host, check).
//!
//! Healthy -> Suspect -> Open on the third consecutive failure; Open ->
//! Recovering -> Healthy after two consecutive successes. A failure while
//! recovering resets the recovery counter and returns to Open. Duplicate
//! notifications are suppressed for 30 minutes per incident, except when the
//! severity changes.

pub mod alert;
pub mod machine;
mod transitions;

pub use alert::{AlertKind, AlertPayload, Severity};
pub use machine::{CheckKey, CheckMachine, IncidentState, Transition};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SUPPRESSION_SECS: u64 = 30 * 60;
pub const FAILURES_TO_OPEN: u32 = 3;
pub const SUCCESSES_TO_RESOLVE: u32 = 2;

/// Persistable tracker holding one machine per (host, check).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentTracker {
    #[serde(with = "machine::map_serde")]
    machines: BTreeMap<CheckKey, CheckMachine>,
    aliases: BTreeMap<String, String>,
    #[serde(default = "default_failures_to_open")]
    failures_to_open: u32,
    #[serde(default = "default_successes_to_resolve")]
    successes_to_resolve: u32,
}

fn default_failures_to_open() -> u32 {
    FAILURES_TO_OPEN
}

fn default_successes_to_resolve() -> u32 {
    SUCCESSES_TO_RESOLVE
}

impl Default for IncidentTracker {
    fn default() -> Self {
        Self {
            machines: BTreeMap::new(),
            aliases: BTreeMap::new(),
            failures_to_open: FAILURES_TO_OPEN,
            successes_to_resolve: SUCCESSES_TO_RESOLVE,
        }
    }
}

impl IncidentTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure incident open/close thresholds (each clamped to >= 1).
    pub fn with_thresholds(mut self, failures_to_open: u32, successes_to_close: u32) -> Self {
        self.set_thresholds(failures_to_open, successes_to_close);
        self
    }

    pub fn set_thresholds(&mut self, failures_to_open: u32, successes_to_close: u32) {
        self.failures_to_open = failures_to_open.max(1);
        self.successes_to_resolve = successes_to_close.max(1);
    }

    pub fn failures_to_open(&self) -> u32 {
        self.failures_to_open.max(1)
    }

    pub fn successes_to_resolve(&self) -> u32 {
        self.successes_to_resolve.max(1)
    }

    pub fn set_alias(&mut self, host: impl Into<String>, alias: impl Into<String>) {
        self.aliases.insert(host.into(), alias.into());
    }

    pub fn machine(&self, host: &str, check: &str) -> Option<&CheckMachine> {
        self.machines.get(&CheckKey::new(host, check))
    }

    pub fn state(&self, host: &str, check: &str) -> IncidentState {
        self.machine(host, check)
            .map(|m| m.state)
            .unwrap_or(IncidentState::Healthy)
    }

    pub fn open_incidents(&self) -> Vec<&CheckMachine> {
        self.machines
            .values()
            .filter(|m| matches!(m.state, IncidentState::Open | IncidentState::Recovering))
            .collect()
    }

    fn alias(&self, host: &str) -> String {
        self.aliases
            .get(host)
            .cloned()
            .unwrap_or_else(|| host.to_string())
    }

    fn failed_checks_for_host(&self, host: &str) -> Vec<String> {
        self.machines
            .values()
            .filter(|m| m.key.host == host && m.consecutive_failures > 0)
            .map(|m| m.key.check.clone())
            .collect()
    }

    fn build_alert(
        &self,
        m: &CheckMachine,
        incident_id: &str,
        kind: AlertKind,
        opened_at: u64,
        detected_at: u64,
        resolved_at: Option<u64>,
    ) -> AlertPayload {
        AlertPayload {
            incident_id: incident_id.to_string(),
            kind,
            host: m.key.host.clone(),
            host_alias: self.alias(&m.key.host),
            check: m.key.check.clone(),
            severity: m.severity,
            opened_at,
            detected_at,
            resolved_at,
            last_success_at: m.last_success_at,
            last_success_check: m.last_success_check.clone(),
            failed_checks: self.failed_checks_for_host(&m.key.host),
        }
    }

    fn suppression_due(m: &CheckMachine, now: u64) -> bool {
        match m.last_notified_at {
            None => true,
            Some(last) => now.saturating_sub(last) >= SUPPRESSION_SECS,
        }
    }

    fn open_failure_notice(
        m: &mut CheckMachine,
        old_severity: Severity,
        severity: Severity,
        now: u64,
    ) -> (Option<AlertKind>, bool) {
        if severity != old_severity {
            m.last_notified_at = Some(now);
            m.last_notified_severity = Some(severity);
            (Some(AlertKind::SeverityChanged), false)
        } else if Self::suppression_due(m, now) {
            m.last_notified_at = Some(now);
            m.last_notified_severity = Some(severity);
            (Some(AlertKind::Reminder), false)
        } else {
            (None, true)
        }
    }
}
