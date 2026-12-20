//! Deterministic clock injection. Gateway logic never reads the wall clock.

/// Time source injected into all gateway state machines.
///
/// Values are seconds since the Unix epoch. Production code may supply a
/// system-backed implementation; tests use [`ManualClock`].
pub trait Clock {
    fn now_secs(&self) -> u64;
}

/// Controllable clock for tests and deterministic replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManualClock {
    now: u64,
}

impl ManualClock {
    pub const fn new(now: u64) -> Self {
        Self { now }
    }

    pub fn set(&mut self, now: u64) {
        self.now = now;
    }

    pub fn advance(&mut self, secs: u64) {
        self.now = self.now.saturating_add(secs);
    }

    pub const fn now(&self) -> u64 {
        self.now
    }
}

impl Clock for ManualClock {
    fn now_secs(&self) -> u64 {
        self.now
    }
}

impl<T: Clock + ?Sized> Clock for std::sync::Arc<T> {
    fn now_secs(&self) -> u64 {
        (**self).now_secs()
    }
}
