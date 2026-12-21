//! Periodic monitor: probe with a hard timeout, feed the incident engine and
//! enqueue templated alerts without any model.

use super::probe::{AlertSink, CheckStatus, Dimension, Probe, ProbeOutcome};
use crate::clock::Clock;
use crate::incident::{AlertKind, AlertPayload, IncidentTracker, Severity};
use crate::runtime::StopToken;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::select;
use tokio::time::timeout;

pub const DEFAULT_PROBE_INTERVAL_SECS: u64 = 30;
pub const DEFAULT_PROBE_TIMEOUT_SECS: u64 = 5;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeReport {
    pub probe_unix: u64,
    pub timed_out: bool,
    pub failed_dimensions: Vec<Dimension>,
    pub alerts_enqueued: usize,
    pub alerts_failed: usize,
    pub degraded: bool,
}

pub struct MonitorService {
    host: String,
    host_alias: Option<String>,
    tracker: IncidentTracker,
    probe_interval_secs: u64,
    probe_timeout_secs: u64,
    clock: Arc<dyn Clock + Send + Sync>,
    state_path: Option<PathBuf>,
    thresholds: Option<(u32, u32)>,
    fault: Option<String>,
    last_probe_unix: Option<u64>,
    probe_count: u64,
    alerts_enqueued_total: u64,
}

impl MonitorService {
    pub fn new(host: impl Into<String>, clock: Arc<dyn Clock + Send + Sync>) -> Self {
        Self {
            host: host.into(),
            host_alias: None,
            tracker: IncidentTracker::new(),
            probe_interval_secs: DEFAULT_PROBE_INTERVAL_SECS,
            probe_timeout_secs: DEFAULT_PROBE_TIMEOUT_SECS,
            clock,
            state_path: None,
            thresholds: None,
            fault: None,
            last_probe_unix: None,
            probe_count: 0,
            alerts_enqueued_total: 0,
        }
    }

    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        let alias = alias.into();
        self.tracker.set_alias(&self.host, &alias);
        self.host_alias = Some(alias);
        self
    }

    pub fn with_probe_interval(mut self, secs: u64) -> Self {
        self.probe_interval_secs = secs.max(1);
        self
    }

    pub fn with_probe_timeout(mut self, secs: u64) -> Self {
        self.probe_timeout_secs = secs.max(1);
        self
    }

    /// Override incident thresholds: open after `failures_to_open`
    /// consecutive failures, close after `successes_to_close` consecutive
    /// successes. Defaults remain 3 / 2.
    pub fn with_thresholds(mut self, failures_to_open: u32, successes_to_close: u32) -> Self {
        let thresholds = (failures_to_open.max(1), successes_to_close.max(1));
        self.tracker.set_thresholds(thresholds.0, thresholds.1);
        self.thresholds = Some(thresholds);
        self
    }

    /// Load persisted tracker state if it exists, then persist to `path`.
    pub fn with_state_path(mut self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        if let Ok(bytes) = fs::read(&path) {
            if let Ok(tracker) = serde_json::from_slice::<IncidentTracker>(&bytes) {
                self.tracker = tracker;
                if let Some((failures, successes)) = self.thresholds {
                    self.tracker.set_thresholds(failures, successes);
                }
                if let Some(alias) = &self.host_alias {
                    self.tracker.set_alias(&self.host, alias);
                }
            }
        }
        self.state_path = Some(path);
        self
    }

    pub fn tracker(&self) -> &IncidentTracker {
        &self.tracker
    }

    /// Degraded-mode fault (persistence or alert-sink failure), if any.
    pub fn fault(&self) -> Option<&str> {
        self.fault.as_deref()
    }

    pub fn is_degraded(&self) -> bool {
        self.fault.is_some()
    }

    pub fn last_probe_unix(&self) -> Option<u64> {
        self.last_probe_unix
    }

    pub fn probe_count(&self) -> u64 {
        self.probe_count
    }

    pub fn alerts_enqueued_total(&self) -> u64 {
        self.alerts_enqueued_total
    }

    fn persist(&mut self, now: u64) {
        let Some(path) = &self.state_path else {
            return;
        };
        let result = serde_json::to_vec_pretty(&self.tracker)
            .map_err(|e| e.to_string())
            .and_then(|bytes| write_atomic(path, &bytes));
        match result {
            Ok(()) => {
                if self
                    .fault
                    .as_deref()
                    .is_some_and(|f| f.starts_with("persist:"))
                {
                    self.fault = None;
                }
            }
            Err(e) => {
                self.fault = Some(format!("persist: {e} at {now}"));
            }
        }
    }

    fn severity_for(dim: Dimension) -> Severity {
        // Failed authentication is a configuration incident: surface it as
        // critical; other dimensions start at warning.
        match dim {
            Dimension::Auth => Severity::Critical,
            _ => Severity::Warning,
        }
    }

    fn alert_wanted(kind: AlertKind) -> bool {
        matches!(
            kind,
            AlertKind::Opened | AlertKind::SeverityChanged | AlertKind::Resolved
        )
    }

    /// Run one probe under the overall timeout and feed all dimensions.
    pub async fn probe_once<P, S>(&mut self, probe: &P, sink: &mut S) -> Result<ProbeReport, String>
    where
        P: Probe,
        S: AlertSink,
    {
        let now = self.clock.now_secs();
        let (outcome, timed_out) =
            match timeout(Duration::from_secs(self.probe_timeout_secs), probe.probe()).await {
                Ok(Ok(outcome)) => (outcome, false),
                Ok(Err(_)) | Err(_) => (ProbeOutcome::timed_out(), true),
            };
        let mut report = ProbeReport {
            probe_unix: now,
            timed_out,
            failed_dimensions: outcome.failed_dimensions(),
            alerts_enqueued: 0,
            alerts_failed: 0,
            degraded: false,
        };
        let mut alerts: Vec<AlertPayload> = Vec::new();
        for dim in Dimension::ALL {
            let check = dim.check_name();
            let transition = match outcome.status(dim) {
                CheckStatus::Ok => self.tracker.success(&self.host, check, now),
                CheckStatus::Fail => {
                    self.tracker
                        .failure(&self.host, check, Self::severity_for(dim), now)
                }
                CheckStatus::Unknown => continue,
            };
            if let Some(alert) = transition.alert {
                if Self::alert_wanted(alert.kind) {
                    alerts.push(alert);
                }
            }
        }
        for alert in alerts {
            match sink.enqueue_alert(alert).await {
                Ok(()) => {
                    report.alerts_enqueued += 1;
                    self.alerts_enqueued_total += 1;
                }
                Err(e) => {
                    report.alerts_failed += 1;
                    self.fault = Some(format!("sink: {e} at {now}"));
                }
            }
        }
        self.last_probe_unix = Some(now);
        self.probe_count += 1;
        self.persist(now);
        report.degraded = self.is_degraded();
        Ok(report)
    }

    /// Probe every `probe_interval_secs` until stopped.
    pub async fn run<P, S>(
        &mut self,
        probe: &P,
        sink: &mut S,
        mut stop: StopToken,
    ) -> Result<(), String>
    where
        P: Probe + Sync,
        S: AlertSink + Send,
    {
        while !stop.is_stopped() {
            let _ = self.probe_once(probe, sink).await;
            select! {
                _ = tokio::time::sleep(Duration::from_secs(self.probe_interval_secs)) => {}
                _ = stop.stopped() => {}
            }
        }
        Ok(())
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}
