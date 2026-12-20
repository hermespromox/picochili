//! Error type for the pico-store crate.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// All errors returned by the store.
#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    Json(serde_json::Error),
    /// Another live writer holds the exclusive lock.
    Locked {
        path: PathBuf,
    },
    /// Appending would exceed the configured storage quota.
    QuotaExceeded {
        used: u64,
        quota: u64,
        needed: u64,
    },
    /// The underlying filesystem reported out-of-space or a write failure.
    StorageFull {
        used: u64,
        quota: u64,
        detail: String,
    },
    /// A search or scan was cancelled by the caller.
    Cancelled,
    /// Invalid caller input (bad session id, snapshot name, ...).
    InvalidInput(String),
    /// A segment could not be parsed or has an unsupported format.
    Corruption(String),
}

impl StoreError {
    pub fn corruption(msg: impl Into<String>) -> Self {
        StoreError::Corruption(msg.into())
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        StoreError::InvalidInput(msg.into())
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "io error: {e}"),
            StoreError::Json(e) => write!(f, "json error: {e}"),
            StoreError::Locked { path } => {
                write!(f, "store is locked by another writer: {}", path.display())
            }
            StoreError::QuotaExceeded {
                used,
                quota,
                needed,
            } => write!(
                f,
                "storage quota exceeded: used={used} quota={quota} needed={needed}"
            ),
            StoreError::StorageFull {
                used,
                quota,
                detail,
            } => write!(f, "storage full: used={used} quota={quota}: {detail}"),
            StoreError::Cancelled => write!(f, "operation cancelled"),
            StoreError::InvalidInput(m) => write!(f, "invalid input: {m}"),
            StoreError::Corruption(m) => write!(f, "corruption: {m}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StoreError::Io(e) => Some(e),
            StoreError::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        StoreError::Json(e)
    }
}
