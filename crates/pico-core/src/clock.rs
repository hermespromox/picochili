//! Clock abstraction. UTC is for persisted schedules; deadlines use monotonic time only.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

/// Milliseconds since the Unix epoch (UTC). May be negative before 1970.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UtcTime(pub i64);

impl UtcTime {
    pub fn from_unix_millis(ms: i64) -> Self {
        Self(ms)
    }
    pub fn unix_millis(&self) -> i64 {
        self.0
    }
    pub fn saturating_add(&self, by: Duration) -> Self {
        Self(
            self.0
                .saturating_add(by.as_millis().min(i64::MAX as u128) as i64),
        )
    }
}

/// Monotonic milliseconds since an unspecified process origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MonoTime(pub u64);

impl MonoTime {
    pub const ZERO: MonoTime = MonoTime(0);

    pub fn from_millis(ms: u64) -> Self {
        Self(ms)
    }
    pub fn as_millis(&self) -> u64 {
        self.0
    }
    pub fn saturating_add(&self, by: Duration) -> Self {
        let ms = by.as_millis().min(u64::MAX as u128) as u64;
        Self(self.0.saturating_add(ms))
    }
    pub fn saturating_sub(&self, by: Duration) -> Self {
        let ms = by.as_millis().min(u64::MAX as u128) as u64;
        Self(self.0.saturating_sub(ms))
    }
}

/// Source of UTC and monotonic time. Object-safe for shared use.
pub trait Clock {
    fn utc_now(&self) -> UtcTime;
    fn monotonic_now(&self) -> MonoTime;

    /// Build a deadline `after` from now using monotonic time.
    fn deadline_after(&self, after: Duration) -> Deadline {
        Deadline(self.monotonic_now().saturating_add(after))
    }
}

/// A monotonic deadline. UTC is deliberately not accepted by any check helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Deadline(pub MonoTime);

impl Deadline {
    pub fn at(instant: MonoTime) -> Self {
        Self(instant)
    }
    pub fn from_now(clock: &dyn Clock, after: Duration) -> Self {
        Self(clock.monotonic_now().saturating_add(after))
    }
    pub fn instant(&self) -> MonoTime {
        self.0
    }
    /// True once `now` has reached or passed the deadline.
    pub fn is_expired(&self, now: MonoTime) -> bool {
        now >= self.0
    }
    /// Time left before the deadline; zero when expired.
    pub fn remaining(&self, now: MonoTime) -> Duration {
        Duration::from_millis(self.0 .0.saturating_sub(now.0))
    }
}

/// True when monotonic `now` is at or past `deadline`.
pub fn deadline_reached(now: MonoTime, deadline: Deadline) -> bool {
    deadline.is_expired(now)
}

/// Remaining time until `deadline`, saturating at zero.
pub fn time_remaining(now: MonoTime, deadline: Deadline) -> Duration {
    deadline.remaining(now)
}

/// Test clock with explicit UTC and monotonic values. Interior mutability lets
/// it be shared through `&dyn Clock`.
#[derive(Debug, Default)]
pub struct DeterministicClock {
    utc_ms: AtomicI64,
    mono_ms: AtomicU64,
}

impl DeterministicClock {
    pub fn new(utc: UtcTime, mono: MonoTime) -> Self {
        Self {
            utc_ms: AtomicI64::new(utc.0),
            mono_ms: AtomicU64::new(mono.0),
        }
    }

    pub fn from_millis(utc_ms: i64, mono_ms: u64) -> Self {
        Self::new(UtcTime(utc_ms), MonoTime(mono_ms))
    }

    /// Advance both clocks by the same duration.
    pub fn advance(&self, by: Duration) {
        self.advance_monotonic(by);
        self.advance_utc(by);
    }

    pub fn advance_monotonic(&self, by: Duration) {
        let ms = by.as_millis().min(u64::MAX as u128) as u64;
        self.mono_ms.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn advance_utc(&self, by: Duration) {
        let ms = by.as_millis().min(i64::MAX as u128) as i64;
        self.utc_ms.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn set(&self, utc: UtcTime, mono: MonoTime) {
        self.utc_ms.store(utc.0, Ordering::SeqCst);
        self.mono_ms.store(mono.0, Ordering::SeqCst);
    }
}

impl Clock for DeterministicClock {
    fn utc_now(&self) -> UtcTime {
        UtcTime(self.utc_ms.load(Ordering::SeqCst))
    }
    fn monotonic_now(&self) -> MonoTime {
        MonoTime(self.mono_ms.load(Ordering::SeqCst))
    }
}

/// Alias used by tests.
pub type FakeClock = DeterministicClock;

/// Production clock backed by the standard library.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    origin: std::time::Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn utc_now(&self) -> UtcTime {
        let d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        UtcTime(d.as_millis().min(i64::MAX as u128) as i64)
    }
    fn monotonic_now(&self) -> MonoTime {
        let ms = self.origin.elapsed().as_millis().min(u64::MAX as u128) as u64;
        MonoTime(ms)
    }
}
