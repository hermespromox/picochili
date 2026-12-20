//! Alert evidence payloads and templating (no model required).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Severity {
    Warning,
    Critical,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Warning => "warning",
            Severity::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlertKind {
    Opened,
    SeverityChanged,
    Reminder,
    Resolved,
}

impl AlertKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AlertKind::Opened => "OPENED",
            AlertKind::SeverityChanged => "SEVERITY_CHANGED",
            AlertKind::Reminder => "STILL_OPEN",
            AlertKind::Resolved => "RESOLVED",
        }
    }
}

/// Templated alert with evidence; rendering needs no model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertPayload {
    pub incident_id: String,
    pub kind: AlertKind,
    pub host: String,
    pub host_alias: String,
    pub check: String,
    pub severity: Severity,
    pub opened_at: u64,
    pub detected_at: u64,
    pub resolved_at: Option<u64>,
    pub last_success_at: Option<u64>,
    pub last_success_check: Option<String>,
    pub failed_checks: Vec<String>,
}

impl AlertPayload {
    /// Plain-text template, deterministic from evidence only.
    pub fn render(&self) -> String {
        let last_success = self
            .last_success_at
            .map(|t| t.to_string())
            .unwrap_or_else(|| "none".to_string());
        let last_check = self.last_success_check.as_deref().unwrap_or("none");
        let failed = if self.failed_checks.is_empty() {
            "none".to_string()
        } else {
            self.failed_checks.join(",")
        };
        let mut out = format!(
            "PICOHERMES {kind} incident={id} host={host} alias={alias} check={check} severity={sev}\n\
             opened_at={opened} detected_at={detected} last_success_at={last_success} last_success_check={last_check}\n\
             failed_checks={failed}",
            kind = self.kind.as_str(),
            id = self.incident_id,
            host = self.host,
            alias = self.host_alias,
            check = self.check,
            sev = self.severity.as_str(),
            opened = self.opened_at,
            detected = self.detected_at,
            last_success = last_success,
            last_check = last_check,
            failed = failed,
        );
        if let Some(t) = self.resolved_at {
            out.push_str(&format!("\nresolved_at={t}"));
        }
        out
    }
}
