//! Read-only Proxmox probe runner shared by `probe --once` and the daemon.

use std::time::{SystemTime, UNIX_EPOCH};

use pico_tools::probe::{
    classify_probe, sanitize_text, CheckOutcome, CheckResult, DiagnosisClass, HostProbeResult,
    ProbeDimension, MAX_DETAIL_BYTES,
};
use pico_wire::proxmox::Client as ProxmoxClient;
use pico_wire::HttpError;
use serde_json::json;

use crate::adapters::http_client_with_ca;
use crate::config::{Config, HostConfig};
use crate::paths::{now_unix, parse_proxmox_token, read_secret_file};

#[derive(Debug, Clone)]
pub struct ProbeRun {
    pub result: HostProbeResult,
    pub diagnosis: DiagnosisClass,
}

fn check(
    dimension: ProbeDimension,
    outcome: CheckOutcome,
    at: u64,
    detail: Option<String>,
) -> CheckResult {
    CheckResult {
        dimension,
        outcome,
        checked_at_unix: at,
        latency_ms: None,
        detail: detail.map(|d| sanitize_text(&d, MAX_DETAIL_BYTES)),
    }
}

fn proxmox_base_url(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with("/api2/json") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/api2/json")
    }
}

/// Execute one bounded read-only node status/resources probe.
pub async fn run_host_probe(_config: &Config, host: &HostConfig) -> Result<ProbeRun, String> {
    let token_text = read_secret_file(&host.token_file)?.ok_or_else(|| {
        format!(
            "proxmox token file missing or empty: {}",
            host.token_file.display()
        )
    })?;
    let (token_id, token_secret) = parse_proxmox_token(&token_text)
        .ok_or_else(|| "proxmox token file must contain id=secret or two lines".to_string())?;
    let http = http_client_with_ca(Some(&host.ca_file))?;
    let client = ProxmoxClient::new(http, proxmox_base_url(&host.url), token_id, token_secret);
    let started = now_unix();
    let mut checks = Vec::new();
    let status = client.node_status(&host.node).await;
    match status {
        Ok(_) => {
            let at = now_unix();
            for dim in [
                ProbeDimension::Dns,
                ProbeDimension::Tcp,
                ProbeDimension::Tls,
                ProbeDimension::Auth,
                ProbeDimension::ApiHealth,
            ] {
                checks.push(check(dim, CheckOutcome::Pass, at, None));
            }
            match client.node_resources(&host.node).await {
                Ok(_) => {
                    checks.push(check(
                        ProbeDimension::WorkloadHealth,
                        CheckOutcome::Pass,
                        now_unix(),
                        Some("node resources endpoint reachable".to_string()),
                    ));
                }
                Err(err) => {
                    let (dim, outcome) = match err {
                        HttpError::Auth(_) => (ProbeDimension::Auth, CheckOutcome::Fail),
                        _ => (ProbeDimension::WorkloadHealth, CheckOutcome::Fail),
                    };
                    checks.push(check(dim, outcome, now_unix(), Some(err.to_string())));
                }
            }
        }
        Err(err) => {
            let at = now_unix();
            let detail = Some(err.to_string());
            match err {
                HttpError::Dns(_) => {
                    checks.push(check(ProbeDimension::Dns, CheckOutcome::Fail, at, detail));
                }
                HttpError::Connect(_) | HttpError::Timeout => {
                    checks.push(check(ProbeDimension::Tcp, CheckOutcome::Fail, at, detail));
                }
                HttpError::Tls(_) => {
                    for dim in [ProbeDimension::Dns, ProbeDimension::Tcp] {
                        checks.push(check(dim, CheckOutcome::Pass, at, None));
                    }
                    checks.push(check(ProbeDimension::Tls, CheckOutcome::Fail, at, detail));
                }
                HttpError::Auth(_) => {
                    for dim in [
                        ProbeDimension::Dns,
                        ProbeDimension::Tcp,
                        ProbeDimension::Tls,
                    ] {
                        checks.push(check(dim, CheckOutcome::Pass, at, None));
                    }
                    checks.push(check(ProbeDimension::Auth, CheckOutcome::Fail, at, detail));
                }
                HttpError::Transient(_) | HttpError::Protocol(_) | HttpError::TooLarge(_) => {
                    for dim in [
                        ProbeDimension::Dns,
                        ProbeDimension::Tcp,
                        ProbeDimension::Tls,
                        ProbeDimension::Auth,
                    ] {
                        checks.push(check(dim, CheckOutcome::Pass, at, None));
                    }
                    checks.push(check(
                        ProbeDimension::ApiHealth,
                        CheckOutcome::Fail,
                        at,
                        detail,
                    ));
                }
            }
        }
    }
    let result = HostProbeResult {
        host_alias: host.alias.clone(),
        started_at_unix: started,
        finished_at_unix: now_unix(),
        checks,
        external_telemetry: Vec::new(),
    };
    let diagnosis = classify_probe(&result);
    Ok(ProbeRun { result, diagnosis })
}

pub fn json_output(run: &ProbeRun) -> String {
    let mut value = serde_json::to_value(&run.result).unwrap_or_else(|_| json!({}));
    if let Some(object) = value.as_object_mut() {
        object.insert("diagnosis".to_string(), json!(run.diagnosis.as_str()));
        object.insert(
            "ok".to_string(),
            json!(run.diagnosis == DiagnosisClass::Healthy),
        );
    }
    value.to_string()
}

/// Convert a tool probe result into the gateway monitor dimensions.
pub fn gateway_outcome(result: &HostProbeResult) -> pico_gateway::ProbeOutcome {
    let map = |outcome: CheckOutcome| match outcome {
        CheckOutcome::Pass => pico_gateway::CheckStatus::Ok,
        CheckOutcome::Fail => pico_gateway::CheckStatus::Fail,
        CheckOutcome::Unknown => pico_gateway::CheckStatus::Unknown,
    };
    pico_gateway::ProbeOutcome {
        dns: map(result.outcome(ProbeDimension::Dns)),
        tcp: map(result.outcome(ProbeDimension::Tcp)),
        tls: map(result.outcome(ProbeDimension::Tls)),
        auth: map(result.outcome(ProbeDimension::Auth)),
        api: map(result.outcome(ProbeDimension::ApiHealth)),
        workload: map(result.outcome(ProbeDimension::WorkloadHealth)),
    }
}

/// CLI one-shot helper returning human-readable lines.
pub async fn run_probe_command(
    config: &Config,
    alias: &str,
    json: bool,
) -> Result<Vec<String>, String> {
    let host = config
        .host_alias(alias)
        .ok_or_else(|| format!("host alias not found in config: {alias}"))?;
    let run = run_host_probe(config, host).await?;
    if json {
        return Ok(vec![json_output(&run)]);
    }
    let mut lines = vec![
        format!("host: {}", run.result.host_alias),
        format!("diagnosis: {}", run.diagnosis.as_str()),
        format!(
            "window: started_at_unix={} finished_at_unix={}",
            run.result.started_at_unix, run.result.finished_at_unix
        ),
    ];
    for c in &run.result.checks {
        let outcome = match c.outcome {
            CheckOutcome::Pass => "pass",
            CheckOutcome::Fail => "fail",
            CheckOutcome::Unknown => "unknown",
        };
        lines.push(format!("check: {}={}", c.dimension.as_str(), outcome));
    }
    Ok(lines)
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
