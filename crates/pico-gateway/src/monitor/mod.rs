//! Monitor service: dimensions, probe timeout, incident transitions, alerts.

pub mod probe;
pub mod service;

pub use probe::{AlertSink, CheckStatus, Dimension, Probe, ProbeOutcome};
pub use service::{
    MonitorService, ProbeReport, DEFAULT_PROBE_INTERVAL_SECS, DEFAULT_PROBE_TIMEOUT_SECS,
};
