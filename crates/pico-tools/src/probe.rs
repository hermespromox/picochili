//! Pure Proxmox probe classification and observation sanitization.
//!
//! This module performs **no** network I/O. A [`ProbeTransport`] trait is
//! defined for the runtime to implement elsewhere, but nothing in this crate
//! calls it.
//!
//! Classification rules (spec P6.2/P6.4):
//!
//! * DNS, TCP, TLS, authentication, API health and workload health are tracked
//!   as separate dimensions.
//! * A failed authentication is a configuration incident.
//! * A missing (or stale) metric is [`CheckOutcome::Unknown`], never a failure.
//! * A failed API alone never proves host power loss.
//! * Observations passed to any diagnosis tool are sanitized and bounded.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Nominal probe interval in seconds.
pub const PROBE_INTERVAL_SECS: u64 = 30;
/// Overall timeout budget per probe in milliseconds.
pub const PROBE_TIMEOUT_MS: u32 = 5000;
/// Hard bound on serialized sanitized observations.
pub const MAX_OBSERVATION_BYTES: usize = 4096;
/// Bound on one sanitized detail string.
pub const MAX_DETAIL_BYTES: usize = 256;
/// Bound on a sanitized host alias.
pub const MAX_HOST_ALIAS_BYTES: usize = 128;
/// Maximum external metrics kept in one observation.
pub const MAX_OBSERVATION_METRICS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeDimension {
    Dns,
    Tcp,
    Tls,
    Auth,
    ApiHealth,
    WorkloadHealth,
}

impl ProbeDimension {
    pub const ALL: [ProbeDimension; 6] = [
        ProbeDimension::Dns,
        ProbeDimension::Tcp,
        ProbeDimension::Tls,
        ProbeDimension::Auth,
        ProbeDimension::ApiHealth,
        ProbeDimension::WorkloadHealth,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProbeDimension::Dns => "dns",
            ProbeDimension::Tcp => "tcp",
            ProbeDimension::Tls => "tls",
            ProbeDimension::Auth => "auth",
            ProbeDimension::ApiHealth => "api_health",
            ProbeDimension::WorkloadHealth => "workload_health",
        }
    }
}

/// Outcome of one probe dimension. `Unknown` covers "not observed" and missing
/// telemetry; it is never treated as failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Pass,
    Fail,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckResult {
    pub dimension: ProbeDimension,
    pub outcome: CheckOutcome,
    pub checked_at_unix: u64,
    #[serde(default)]
    pub latency_ms: Option<u32>,
    /// Raw detail for local logs. Sanitized and bounded before any diagnosis
    /// tool sees it.
    #[serde(default)]
    pub detail: Option<String>,
}

/// Optional external telemetry (for example GPU or training metrics) with a
/// freshness timestamp. Absence must be reported as unknown, not failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalMetric {
    pub name: String,
    pub value: f64,
    pub observed_at_unix: u64,
    pub source: String,
}

/// One probe run against a host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostProbeResult {
    pub host_alias: String,
    pub started_at_unix: u64,
    pub finished_at_unix: u64,
    pub checks: Vec<CheckResult>,
    #[serde(default)]
    pub external_telemetry: Vec<ExternalMetric>,
}

impl HostProbeResult {
    /// The first recorded check for a dimension, if any.
    pub fn check(&self, dimension: ProbeDimension) -> Option<&CheckResult> {
        self.checks.iter().find(|c| c.dimension == dimension)
    }

    /// Outcome for a dimension; an unrecorded dimension is `Unknown`.
    pub fn outcome(&self, dimension: ProbeDimension) -> CheckOutcome {
        self.check(dimension)
            .map(|c| c.outcome)
            .unwrap_or(CheckOutcome::Unknown)
    }

    /// Duration of the probe in milliseconds, if timestamps are ordered.
    pub fn duration_ms(&self) -> Option<u64> {
        self.finished_at_unix
            .checked_sub(self.started_at_unix)
            .map(|s| s.saturating_mul(1000))
    }
}

/// Freshness of optional external telemetry relative to an injected `now`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricFreshness {
    Fresh,
    Stale,
    Missing,
}

/// Classify a metric's freshness. A missing metric is `Missing`; a metric
/// observed in the future or older than `max_age_secs` is `Stale`.
pub fn metric_freshness(
    metric: Option<&ExternalMetric>,
    now_unix: u64,
    max_age_secs: u64,
) -> MetricFreshness {
    match metric {
        None => MetricFreshness::Missing,
        Some(m) => match now_unix.checked_sub(m.observed_at_unix) {
            Some(age) if age <= max_age_secs => MetricFreshness::Fresh,
            _ => MetricFreshness::Stale,
        },
    }
}

/// Outcome contributed by a telemetry metric: fresh present telemetry is a
/// pass; missing or stale telemetry is `Unknown`, never `Fail`.
pub fn metric_outcome(
    metric: Option<&ExternalMetric>,
    now_unix: u64,
    max_age_secs: u64,
) -> CheckOutcome {
    match metric_freshness(metric, now_unix, max_age_secs) {
        MetricFreshness::Fresh => CheckOutcome::Pass,
        MetricFreshness::Stale | MetricFreshness::Missing => CheckOutcome::Unknown,
    }
}

/// Aggregated diagnosis derived strictly from probe dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosisClass {
    Healthy,
    /// Failed authentication: the credentials or permissions are misconfigured.
    ConfigurationIncident,
    /// DNS or TCP failed; the host or network path is unreachable.
    NetworkUnreachable,
    /// TCP succeeded but TLS verification/handshake failed.
    TlsFailure,
    /// TCP and TLS succeeded but the API check failed. This alone never proves
    /// the host lost power.
    ApiUnavailable,
    /// API is healthy but workload health reports a failure.
    WorkloadDegraded,
    /// Not enough evidence, or a required dimension/metric is unknown.
    Unknown,
}

impl DiagnosisClass {
    pub fn is_configuration_incident(self) -> bool {
        matches!(self, DiagnosisClass::ConfigurationIncident)
    }

    /// Probe evidence alone never proves host power loss; that requires
    /// independent evidence (P6.2/P6.4). Always false.
    pub fn proves_host_power_loss(self) -> bool {
        false
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DiagnosisClass::Healthy => "healthy",
            DiagnosisClass::ConfigurationIncident => "configuration_incident",
            DiagnosisClass::NetworkUnreachable => "network_unreachable",
            DiagnosisClass::TlsFailure => "tls_failure",
            DiagnosisClass::ApiUnavailable => "api_unavailable",
            DiagnosisClass::WorkloadDegraded => "workload_degraded",
            DiagnosisClass::Unknown => "unknown",
        }
    }
}

impl fmt::Display for DiagnosisClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Classify a completed probe result.
///
/// Priority: failed auth is always a configuration incident; then DNS/TCP,
/// TLS, API health and workload health. Unknown dimensions (including missing
/// workload metrics) prevent a `Healthy` verdict.
pub fn classify_probe(result: &HostProbeResult) -> DiagnosisClass {
    if result.checks.is_empty() {
        return DiagnosisClass::Unknown;
    }
    if result.outcome(ProbeDimension::Auth) == CheckOutcome::Fail {
        return DiagnosisClass::ConfigurationIncident;
    }
    if result.outcome(ProbeDimension::Dns) == CheckOutcome::Fail
        || result.outcome(ProbeDimension::Tcp) == CheckOutcome::Fail
    {
        return DiagnosisClass::NetworkUnreachable;
    }
    if result.outcome(ProbeDimension::Tls) == CheckOutcome::Fail {
        return DiagnosisClass::TlsFailure;
    }
    if result.outcome(ProbeDimension::ApiHealth) == CheckOutcome::Fail {
        return DiagnosisClass::ApiUnavailable;
    }
    if result.outcome(ProbeDimension::WorkloadHealth) == CheckOutcome::Fail {
        return DiagnosisClass::WorkloadDegraded;
    }
    for dim in ProbeDimension::ALL {
        if result.outcome(dim) != CheckOutcome::Pass {
            return DiagnosisClass::Unknown;
        }
    }
    DiagnosisClass::Healthy
}

/// Whether a result represents an API-only failure with healthy transport,
/// TLS and auth. Such a result classifies as [`DiagnosisClass::ApiUnavailable`]
/// and never as power loss.
pub fn is_api_only_failure(result: &HostProbeResult) -> bool {
    result.outcome(ProbeDimension::ApiHealth) == CheckOutcome::Fail
        && result.outcome(ProbeDimension::Dns) == CheckOutcome::Pass
        && result.outcome(ProbeDimension::Tcp) == CheckOutcome::Pass
        && result.outcome(ProbeDimension::Tls) == CheckOutcome::Pass
        && result.outcome(ProbeDimension::Auth) == CheckOutcome::Pass
}

/// Transport hook for the runtime. Defined here as a seam only; nothing in
/// `pico-tools` implements or calls it and no network I/O occurs in this crate.
pub trait ProbeTransport {
    type Error;
    fn probe(&self, request: &ProbeRequest<'_>) -> Result<ProbeResponse, Self::Error>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeRequest<'a> {
    pub host_alias: &'a str,
    pub url: &'a str,
    pub timeout_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Sanitized, bounded view of a probe result suitable for a diagnosis tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedCheck {
    pub dimension: ProbeDimension,
    pub outcome: CheckOutcome,
    pub checked_at_unix: u64,
    pub latency_ms: Option<u32>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedMetric {
    pub name: String,
    pub freshness: MetricFreshness,
    pub observed_at_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedObservation {
    pub host_alias: String,
    pub started_at_unix: u64,
    pub finished_at_unix: u64,
    pub diagnosis: DiagnosisClass,
    pub checks: Vec<SanitizedCheck>,
    pub metrics: Vec<SanitizedMetric>,
}

impl SanitizedObservation {
    /// Serialized size in bytes; guaranteed to be at most
    /// [`MAX_OBSERVATION_BYTES`] for observations produced by
    /// [`sanitize_observations`].
    pub fn serialized_len(&self) -> usize {
        serde_json::to_vec(self)
            .map(|v| v.len())
            .unwrap_or(usize::MAX)
    }
}

/// Redact likely secrets from free-form diagnostic text, strip control
/// characters except tab/newline, and bound the result to `max_bytes` UTF-8
/// bytes.
pub fn sanitize_text(input: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line_is_sensitive(line) {
            out.push_str("[redacted]");
        } else {
            for ch in line.chars() {
                if ch == '\t' || !ch.is_control() {
                    out.push(ch);
                } else {
                    out.push(' ');
                }
            }
        }
    }
    truncate_utf8(&out, max_bytes)
}

fn line_is_sensitive(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "authorization",
        "proxy-authorization",
        "bearer ",
        "password",
        "passwd",
        "secret",
        "api_key",
        "api-key",
        "apikey",
        "token",
        "pveapitoken",
        "private_key",
        "private key",
        "cookie",
        "credential",
    ];
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const MARKER: &str = " [truncated]";
    if max_bytes <= MARKER.len() {
        let mut cut = max_bytes;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        return text[..cut].to_string();
    }
    let budget = max_bytes - MARKER.len();
    let mut cut = budget;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = String::with_capacity(cut + MARKER.len());
    out.push_str(&text[..cut]);
    out.push_str(MARKER);
    out
}

/// Produce a sanitized, bounded observation for diagnosis tools. Raw bodies and
/// private logs are not copied; details are redacted, control characters are
/// stripped and the serialized result fits in [`MAX_OBSERVATION_BYTES`].
pub fn sanitize_observations(
    result: &HostProbeResult,
    now_unix: u64,
    max_metric_age_secs: u64,
) -> SanitizedObservation {
    let mut checks = Vec::new();
    for dim in ProbeDimension::ALL {
        if let Some(check) = result.check(dim) {
            let detail = check
                .detail
                .as_deref()
                .map(|d| sanitize_text(d, MAX_DETAIL_BYTES));
            checks.push(SanitizedCheck {
                dimension: check.dimension,
                outcome: check.outcome,
                checked_at_unix: check.checked_at_unix,
                latency_ms: check.latency_ms,
                detail,
            });
        }
    }
    let mut metrics = Vec::new();
    for metric in result
        .external_telemetry
        .iter()
        .take(MAX_OBSERVATION_METRICS)
    {
        metrics.push(SanitizedMetric {
            name: sanitize_text(&metric.name, 64),
            freshness: metric_freshness(Some(metric), now_unix, max_metric_age_secs),
            observed_at_unix: metric.observed_at_unix,
        });
    }
    let mut observation = SanitizedObservation {
        host_alias: sanitize_text(&result.host_alias, MAX_HOST_ALIAS_BYTES),
        started_at_unix: result.started_at_unix,
        finished_at_unix: result.finished_at_unix,
        diagnosis: classify_probe(result),
        checks,
        metrics,
    };
    // Bound the serialized size: drop details first, then metrics, then trim
    // checks from the end if an adversarial host alias still pushed it over.
    if observation.serialized_len() > MAX_OBSERVATION_BYTES {
        for check in &mut observation.checks {
            check.detail = None;
        }
    }
    if observation.serialized_len() > MAX_OBSERVATION_BYTES {
        observation.metrics.clear();
    }
    while observation.serialized_len() > MAX_OBSERVATION_BYTES && !observation.checks.is_empty() {
        observation.checks.pop();
    }
    observation
}
