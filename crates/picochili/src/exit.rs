//! Process exit codes defined by the v1 CLI contract.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitCode {
    Ok = 0,
    UsageConfig = 2,
    Policy = 3,
    Upstream = 4,
    ResourceLimit = 5,
    StorageRecovery = 6,
}

impl ExitCode {
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::UsageConfig => "usage_or_configuration",
            Self::Policy => "policy_denial",
            Self::Upstream => "upstream_unavailable",
            Self::ResourceLimit => "resource_limit",
            Self::StorageRecovery => "storage_or_recovery_fault",
        }
    }
}
