//! Shared async building blocks for gateway services.
//!
//! Services are generic over injected transports returning [`BoxFuture`], so
//! this crate does not depend on `pico-wire` or any async-trait macro.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::watch;

/// Boxed, `Send` future used by all injected async traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Cooperative stop token backed by a `tokio::sync::watch` channel.
#[derive(Debug, Clone)]
pub struct StopHandle {
    tx: Arc<watch::Sender<bool>>,
}

impl StopHandle {
    pub fn stop(&self) {
        let _ = self.tx.send(true);
    }
}

/// Consumer side of a stop token; awaits cancellation without polling.
#[derive(Debug, Clone)]
pub struct StopToken {
    rx: watch::Receiver<bool>,
}

impl StopToken {
    pub fn new() -> (StopHandle, StopToken) {
        let (tx, rx) = watch::channel(false);
        (StopHandle { tx: Arc::new(tx) }, StopToken { rx })
    }

    pub fn is_stopped(&self) -> bool {
        *self.rx.borrow()
    }

    /// Resolve when a stop has been requested (immediately if already set).
    pub async fn stopped(&mut self) {
        if self.is_stopped() {
            return;
        }
        loop {
            if self.rx.changed().await.is_err() || self.is_stopped() {
                return;
            }
        }
    }
}

/// Extract a `Retry-After` delay (seconds) from an API error string.
///
/// Accepts `Retry-After: N`, `retry_after=N` and JSON fragments like
/// `"retry_after": N`.
pub fn parse_retry_after(err: &str) -> Option<u64> {
    let lower = err.to_ascii_lowercase();
    for key in [
        "retry-after:",
        "retry_after=",
        "\"retry_after\":",
        "retry_after:",
    ] {
        if let Some(i) = lower.find(key) {
            let rest = err[i + key.len()..].trim_start();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = digits.parse::<u64>() {
                return Some(v);
            }
        }
    }
    None
}
