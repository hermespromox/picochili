//! Probe result classification and injected monitor traits.

use crate::incident::AlertPayload;
use crate::runtime::BoxFuture;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dimension {
    Dns,
    Tcp,
    Tls,
    Auth,
    Api,
    Workload,
}

impl Dimension {
    pub const ALL: [Dimension; 6] = [
        Dimension::Dns,
        Dimension::Tcp,
        Dimension::Tls,
        Dimension::Auth,
        Dimension::Api,
        Dimension::Workload,
    ];

    pub fn check_name(self) -> &'static str {
        match self {
            Dimension::Dns => "dns",
            Dimension::Tcp => "tcp",
            Dimension::Tls => "tls",
            Dimension::Auth => "auth",
            Dimension::Api => "api",
            Dimension::Workload => "workload",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Fail,
    /// Missing telemetry: neither success nor failure.
    Unknown,
}

/// Per-dimension probe outcome. A failed API alone never proves host loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub dns: CheckStatus,
    pub tcp: CheckStatus,
    pub tls: CheckStatus,
    pub auth: CheckStatus,
    pub api: CheckStatus,
    pub workload: CheckStatus,
}

impl ProbeOutcome {
    pub fn all_ok() -> Self {
        Self {
            dns: CheckStatus::Ok,
            tcp: CheckStatus::Ok,
            tls: CheckStatus::Ok,
            auth: CheckStatus::Ok,
            api: CheckStatus::Ok,
            workload: CheckStatus::Ok,
        }
    }

    /// Overall 5 s timeout: transport is treated as failed; deeper checks are
    /// unknown because they were never reached.
    pub fn timed_out() -> Self {
        Self {
            dns: CheckStatus::Unknown,
            tcp: CheckStatus::Fail,
            tls: CheckStatus::Unknown,
            auth: CheckStatus::Unknown,
            api: CheckStatus::Unknown,
            workload: CheckStatus::Unknown,
        }
    }

    pub fn status(&self, dim: Dimension) -> CheckStatus {
        match dim {
            Dimension::Dns => self.dns,
            Dimension::Tcp => self.tcp,
            Dimension::Tls => self.tls,
            Dimension::Auth => self.auth,
            Dimension::Api => self.api,
            Dimension::Workload => self.workload,
        }
    }

    pub fn failed_dimensions(&self) -> Vec<Dimension> {
        Dimension::ALL
            .into_iter()
            .filter(|d| self.status(*d) == CheckStatus::Fail)
            .collect()
    }

    pub fn all_ok_now(&self) -> bool {
        Dimension::ALL
            .into_iter()
            .all(|d| self.status(d) != CheckStatus::Fail)
    }
}

pub trait Probe {
    fn probe(&self) -> BoxFuture<'_, Result<ProbeOutcome, String>>;
}

pub trait AlertSink {
    fn enqueue_alert(&mut self, alert: AlertPayload) -> BoxFuture<'_, Result<(), String>>;
}
