//! Per-check incident machine records.

use crate::incident::alert::{AlertPayload, Severity};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IncidentState {
    Healthy,
    Suspect,
    Open,
    Recovering,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CheckKey {
    pub host: String,
    pub check: String,
}

impl CheckKey {
    pub fn new(host: impl Into<String>, check: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            check: check.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckMachine {
    pub key: CheckKey,
    pub state: IncidentState,
    pub consecutive_failures: u32,
    pub consecutive_successes: u32,
    pub incident_id: Option<String>,
    pub severity: Severity,
    pub opened_at: Option<u64>,
    pub resolved_at: Option<u64>,
    pub first_success_at: Option<u64>,
    pub last_success_at: Option<u64>,
    pub last_success_check: Option<String>,
    pub last_check_at: Option<u64>,
    pub last_failure_at: Option<u64>,
    pub last_notified_at: Option<u64>,
    pub last_notified_severity: Option<Severity>,
}

impl CheckMachine {
    pub(crate) fn new(key: CheckKey) -> Self {
        Self {
            key,
            state: IncidentState::Healthy,
            consecutive_failures: 0,
            consecutive_successes: 0,
            incident_id: None,
            severity: Severity::Warning,
            opened_at: None,
            resolved_at: None,
            first_success_at: None,
            last_success_at: None,
            last_success_check: None,
            last_check_at: None,
            last_failure_at: None,
            last_notified_at: None,
            last_notified_severity: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub state: IncidentState,
    pub incident_id: Option<String>,
    pub alert: Option<AlertPayload>,
    /// True when a duplicate notification was suppressed by the 30 min window.
    pub suppressed: bool,
}

/// JSON cannot use structured map keys, so serialize the machine map as a
/// list of `(CheckKey, CheckMachine)` pairs.
pub mod map_serde {
    use super::{CheckKey, CheckMachine};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<CheckKey, CheckMachine>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let entries: Vec<(&CheckKey, &CheckMachine)> = map.iter().collect();
        entries.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<CheckKey, CheckMachine>, D::Error> {
        let entries = Vec::<(CheckKey, CheckMachine)>::deserialize(deserializer)?;
        Ok(entries.into_iter().collect())
    }
}
