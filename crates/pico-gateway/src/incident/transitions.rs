//! Failure and success transition methods for [`IncidentTracker`].

use super::*;

impl IncidentTracker {
    /// Record a failed check. Returns the resulting transition and, when not
    /// suppressed, a templated alert.
    pub fn failure(&mut self, host: &str, check: &str, severity: Severity, now: u64) -> Transition {
        let key = CheckKey::new(host, check);
        let (state, incident_id, opened, detected, kind, suppressed) = {
            let m = self
                .machines
                .entry(key.clone())
                .or_insert_with(|| CheckMachine::new(key.clone()));
            let old_severity = m.severity;
            m.severity = severity;
            m.last_check_at = Some(now);
            m.last_failure_at = Some(now);
            m.consecutive_successes = 0;

            let mut kind: Option<AlertKind> = None;
            let mut suppressed = false;
            match m.state {
                IncidentState::Healthy => {
                    m.state = IncidentState::Suspect;
                    m.consecutive_failures = 1;
                    m.resolved_at = None;
                }
                IncidentState::Suspect => {
                    m.consecutive_failures += 1;
                    if m.consecutive_failures >= FAILURES_TO_OPEN {
                        m.state = IncidentState::Open;
                        m.incident_id = Some(format!("inc:{host}:{check}:{now}"));
                        m.opened_at = Some(now);
                        m.resolved_at = None;
                        m.last_notified_at = Some(now);
                        m.last_notified_severity = Some(severity);
                        kind = Some(AlertKind::Opened);
                    }
                }
                IncidentState::Open => {
                    m.consecutive_failures += 1;
                    let (k, s) = Self::open_failure_notice(m, old_severity, severity, now);
                    kind = k;
                    suppressed = s;
                }
                IncidentState::Recovering => {
                    // Failure during recovery resets the recovery counter.
                    m.state = IncidentState::Open;
                    m.consecutive_failures = 1;
                    let (k, s) = Self::open_failure_notice(m, old_severity, severity, now);
                    kind = k;
                    suppressed = s;
                }
            }
            (
                m.state,
                m.incident_id.clone(),
                m.opened_at,
                m.last_failure_at.unwrap_or(now),
                kind,
                suppressed,
            )
        };

        let alert = match (kind, incident_id.as_deref(), opened) {
            (Some(k), Some(id), Some(opened)) => {
                let m = self.machines.get(&key).expect("machine just inserted");
                Some(self.build_alert(m, id, k, opened, detected, None))
            }
            _ => None,
        };
        Transition {
            state,
            incident_id,
            alert,
            suppressed,
        }
    }

    /// Record a successful check.
    pub fn success(&mut self, host: &str, check: &str, now: u64) -> Transition {
        let key = CheckKey::new(host, check);
        let (state, incident_id, resolved) = {
            let m = self
                .machines
                .entry(key.clone())
                .or_insert_with(|| CheckMachine::new(key.clone()));
            m.last_check_at = Some(now);
            if m.first_success_at.is_none() {
                m.first_success_at = Some(now);
            }
            m.last_success_at = Some(now);
            m.last_success_check = Some(check.to_string());
            m.consecutive_failures = 0;

            let mut resolved = None;
            match m.state {
                IncidentState::Healthy => {
                    m.consecutive_successes = 0;
                }
                IncidentState::Suspect => {
                    m.state = IncidentState::Healthy;
                    m.consecutive_successes = 0;
                }
                IncidentState::Open => {
                    m.state = IncidentState::Recovering;
                    m.consecutive_successes = 1;
                }
                IncidentState::Recovering => {
                    m.consecutive_successes += 1;
                    if m.consecutive_successes >= SUCCESSES_TO_RESOLVE {
                        let id = m.incident_id.take();
                        let opened = m.opened_at.unwrap_or(now);
                        let detected = m.last_failure_at.unwrap_or(now);
                        m.state = IncidentState::Healthy;
                        m.consecutive_successes = 0;
                        m.resolved_at = Some(now);
                        m.last_notified_at = None;
                        m.last_notified_severity = None;
                        if let Some(id) = id {
                            resolved = Some((id, opened, detected));
                        }
                    }
                }
            }
            (m.state, m.incident_id.clone(), resolved)
        };

        let alert = match resolved {
            Some((id, opened, detected)) => {
                let m = self.machines.get(&key).expect("machine just inserted");
                Some(self.build_alert(
                    m,
                    &id,
                    AlertKind::Resolved,
                    opened,
                    detected,
                    Some(now),
                ))
            }
            None => None,
        };
        Transition {
            state,
            incident_id,
            alert,
            suppressed: false,
        }
    }
}
