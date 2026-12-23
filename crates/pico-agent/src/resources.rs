//! Central lightweight resource accounting for delegated child runs.
//!
//! [`ResourcePool`] tracks one parent-wide set of bounded counters and issues
//! atomic [`Reservation`]s for turns, tool calls, output bytes, estimated and
//! actual tokens, optional spend, wall time and concurrency. All reservation
//! arithmetic happens under a short-lived mutex that is never held across I/O
//! or while a child is running; unused reservations are returned on
//! [`Reservation::settle`] or [`Drop`]. There is no orchestration framework and
//! no background runtime.

use std::fmt;
use std::sync::{Arc, Mutex};

/// Sentinel meaning "no limit" for an optional dimension (for example spend).
pub const UNLIMITED: u64 = u64::MAX;

/// Parent-wide limits for one orchestration tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLimits {
    pub max_turns: u64,
    pub max_tool_calls: u64,
    pub max_output_bytes: u64,
    pub max_estimated_tokens: u64,
    pub max_actual_tokens: u64,
    /// Optional spend cap in micro-units; [`UNLIMITED`] disables the check.
    pub max_spend_micros: u64,
    pub max_wall_time_ms: u64,
    pub max_concurrency: usize,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_turns: 64,
            max_tool_calls: 128,
            max_output_bytes: 256 * 1024,
            max_estimated_tokens: 64 * 1024,
            max_actual_tokens: 64 * 1024,
            max_spend_micros: UNLIMITED,
            max_wall_time_ms: 10 * 60 * 1000,
            max_concurrency: 1,
        }
    }
}

impl ResourceLimits {
    /// Convenience constructor from the legacy turn/call budget.
    pub fn from_budget(max_turns: u32, max_tool_calls: u32, max_concurrency: usize) -> Self {
        Self {
            max_turns: u64::from(max_turns),
            max_tool_calls: u64::from(max_tool_calls),
            max_concurrency: max_concurrency.max(1),
            ..Self::default()
        }
    }
}

/// Reservation request for one child.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResourceRequest {
    pub turns: u64,
    pub tool_calls: u64,
    pub output_bytes: u64,
    pub estimated_tokens: u64,
    pub actual_tokens: u64,
    pub spend_micros: u64,
    pub wall_time_ms: u64,
    pub concurrency: usize,
}

/// Snapshot of current pool usage (reserved + consumed).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResourceUsage {
    pub turns: u64,
    pub tool_calls: u64,
    pub output_bytes: u64,
    pub estimated_tokens: u64,
    pub actual_tokens: u64,
    pub spend_micros: u64,
    pub wall_time_ms: u64,
    pub concurrency: usize,
}

/// Why a reservation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveError {
    Exhausted {
        resource: &'static str,
        requested: u64,
        available: u64,
    },
    Unavailable,
}

impl fmt::Display for ReserveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exhausted {
                resource,
                requested,
                available,
            } => write!(
                f,
                "resource budget exhausted for {resource}: requested {requested}, available {available}"
            ),
            Self::Unavailable => f.write_str("resource pool is unavailable"),
        }
    }
}

impl std::error::Error for ReserveError {}

struct PoolUsage {
    usage: ResourceUsage,
}

/// Shared parent-wide resource pool.
pub struct ResourcePool {
    limits: ResourceLimits,
    state: Mutex<PoolUsage>,
}

impl fmt::Debug for ResourcePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResourcePool")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl ResourcePool {
    pub fn new(limits: ResourceLimits) -> Self {
        Self {
            limits,
            state: Mutex::new(PoolUsage {
                usage: ResourceUsage::default(),
            }),
        }
    }

    pub fn limits(&self) -> &ResourceLimits {
        &self.limits
    }

    pub fn usage(&self) -> ResourceUsage {
        self.state
            .lock()
            .map(|state| state.usage.clone())
            .unwrap_or_default()
    }

    fn check_dimension(
        resource: &'static str,
        limit: u64,
        used: u64,
        add: u64,
    ) -> Result<(), ReserveError> {
        if limit == UNLIMITED {
            return Ok(());
        }
        let available = limit.saturating_sub(used);
        match used.checked_add(add) {
            Some(total) if total <= limit => Ok(()),
            _ => Err(ReserveError::Exhausted {
                resource,
                requested: add,
                available,
            }),
        }
    }

    /// Atomically reserve all requested dimensions for one child.
    pub fn reserve(
        self: &Arc<Self>,
        request: &ResourceRequest,
    ) -> Result<Reservation, ReserveError> {
        let mut state = self.state.lock().map_err(|_| ReserveError::Unavailable)?;
        let usage = &state.usage;
        if request.concurrency > 0 {
            let available = self
                .limits
                .max_concurrency
                .saturating_sub(usage.concurrency);
            if usage.concurrency.saturating_add(request.concurrency) > self.limits.max_concurrency {
                return Err(ReserveError::Exhausted {
                    resource: "concurrency",
                    requested: request.concurrency as u64,
                    available: available as u64,
                });
            }
        }
        Self::check_dimension("turns", self.limits.max_turns, usage.turns, request.turns)?;
        Self::check_dimension(
            "tool_calls",
            self.limits.max_tool_calls,
            usage.tool_calls,
            request.tool_calls,
        )?;
        Self::check_dimension(
            "output_bytes",
            self.limits.max_output_bytes,
            usage.output_bytes,
            request.output_bytes,
        )?;
        Self::check_dimension(
            "estimated_tokens",
            self.limits.max_estimated_tokens,
            usage.estimated_tokens,
            request.estimated_tokens,
        )?;
        Self::check_dimension(
            "actual_tokens",
            self.limits.max_actual_tokens,
            usage.actual_tokens,
            request.actual_tokens,
        )?;
        Self::check_dimension(
            "spend_micros",
            self.limits.max_spend_micros,
            usage.spend_micros,
            request.spend_micros,
        )?;
        Self::check_dimension(
            "wall_time_ms",
            self.limits.max_wall_time_ms,
            usage.wall_time_ms,
            request.wall_time_ms,
        )?;
        let usage = &mut state.usage;
        usage.turns += request.turns;
        usage.tool_calls += request.tool_calls;
        usage.output_bytes += request.output_bytes;
        usage.estimated_tokens += request.estimated_tokens;
        usage.actual_tokens += request.actual_tokens;
        usage.spend_micros += request.spend_micros;
        usage.wall_time_ms += request.wall_time_ms;
        usage.concurrency += request.concurrency;
        drop(state);
        Ok(Reservation {
            pool: Arc::clone(self),
            reserved: request.clone(),
            used: ResourceUsage::default(),
            settled: false,
        })
    }

    /// Reserve a single launch/concurrency permit and one turn.
    pub fn reserve_launch(self: &Arc<Self>) -> Result<Reservation, ReserveError> {
        self.reserve(&ResourceRequest {
            turns: 1,
            concurrency: 1,
            ..ResourceRequest::default()
        })
    }

    fn release(&self, reserved: &ResourceRequest, used: &ResourceUsage) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let usage = &mut state.usage;
        usage.turns = usage
            .turns
            .saturating_sub(reserved.turns.saturating_sub(used.turns));
        usage.tool_calls = usage
            .tool_calls
            .saturating_sub(reserved.tool_calls.saturating_sub(used.tool_calls));
        usage.output_bytes = usage
            .output_bytes
            .saturating_sub(reserved.output_bytes.saturating_sub(used.output_bytes));
        usage.estimated_tokens = usage.estimated_tokens.saturating_sub(
            reserved
                .estimated_tokens
                .saturating_sub(used.estimated_tokens),
        );
        usage.actual_tokens = usage
            .actual_tokens
            .saturating_sub(reserved.actual_tokens.saturating_sub(used.actual_tokens));
        usage.spend_micros = usage
            .spend_micros
            .saturating_sub(reserved.spend_micros.saturating_sub(used.spend_micros));
        usage.wall_time_ms = usage
            .wall_time_ms
            .saturating_sub(reserved.wall_time_ms.saturating_sub(used.wall_time_ms));
        usage.concurrency = usage.concurrency.saturating_sub(reserved.concurrency);
    }
}

/// One child's atomic reservation. Dropping or settling returns unused
/// dimensions and releases the concurrency permit exactly once.
pub struct Reservation {
    pool: Arc<ResourcePool>,
    reserved: ResourceRequest,
    used: ResourceUsage,
    settled: bool,
}

impl fmt::Debug for Reservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reservation")
            .field("reserved", &self.reserved)
            .field("used", &self.used)
            .field("settled", &self.settled)
            .finish_non_exhaustive()
    }
}

impl Reservation {
    pub fn reserved(&self) -> &ResourceRequest {
        &self.reserved
    }

    pub fn used(&self) -> &ResourceUsage {
        &self.used
    }

    pub fn remaining_turns(&self) -> u64 {
        self.reserved.turns.saturating_sub(self.used.turns)
    }

    pub fn remaining_tool_calls(&self) -> u64 {
        self.reserved
            .tool_calls
            .saturating_sub(self.used.tool_calls)
    }

    /// Consume one model turn from this reservation.
    pub fn try_consume_turn(&mut self) -> bool {
        if self.used.turns < self.reserved.turns {
            self.used.turns += 1;
            true
        } else {
            false
        }
    }

    /// Consume one tool call from this reservation.
    pub fn try_consume_tool_call(&mut self) -> bool {
        if self.used.tool_calls < self.reserved.tool_calls {
            self.used.tool_calls += 1;
            true
        } else {
            false
        }
    }

    /// Record output bytes; returns `false` when the reservation is exceeded
    /// (the counter is capped at the reserved amount).
    pub fn try_record_output(&mut self, bytes: u64) -> bool {
        let cap = self.reserved.output_bytes;
        let next = self.used.output_bytes.saturating_add(bytes);
        if next > cap {
            self.used.output_bytes = cap;
            false
        } else {
            self.used.output_bytes = next;
            true
        }
    }

    pub fn try_record_estimated_tokens(&mut self, tokens: u64) -> bool {
        let cap = self.reserved.estimated_tokens;
        let next = self.used.estimated_tokens.saturating_add(tokens);
        if next > cap {
            self.used.estimated_tokens = cap;
            false
        } else {
            self.used.estimated_tokens = next;
            true
        }
    }

    pub fn try_record_actual_tokens(&mut self, tokens: u64) -> bool {
        let cap = self.reserved.actual_tokens;
        let next = self.used.actual_tokens.saturating_add(tokens);
        if next > cap {
            self.used.actual_tokens = cap;
            false
        } else {
            self.used.actual_tokens = next;
            true
        }
    }

    pub fn try_record_spend_micros(&mut self, micros: u64) -> bool {
        let cap = self.reserved.spend_micros;
        let next = self.used.spend_micros.saturating_add(micros);
        if next > cap {
            self.used.spend_micros = cap;
            false
        } else {
            self.used.spend_micros = next;
            true
        }
    }

    pub fn try_record_wall_time_ms(&mut self, ms: u64) -> bool {
        let cap = self.reserved.wall_time_ms;
        let next = self.used.wall_time_ms.saturating_add(ms);
        if next > cap {
            self.used.wall_time_ms = cap;
            false
        } else {
            self.used.wall_time_ms = next;
            true
        }
    }

    /// Return unused dimensions to the pool and release the concurrency permit.
    pub fn settle(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        self.pool.release(&self.reserved, &self.used);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.settle();
    }
}

/// Build a per-child reservation request from bounded child limits.
pub fn request_for_child(
    max_turns: u32,
    max_tool_calls: u32,
    max_output_bytes: usize,
    wall_time_ms: u64,
) -> ResourceRequest {
    let turns = u64::from(max_turns.max(1));
    ResourceRequest {
        turns,
        tool_calls: u64::from(max_tool_calls.max(1)),
        output_bytes: max_output_bytes as u64,
        estimated_tokens: turns.saturating_mul(512),
        actual_tokens: turns.saturating_mul(512),
        spend_micros: 0,
        wall_time_ms,
        concurrency: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn pool(limits: ResourceLimits) -> Arc<ResourcePool> {
        Arc::new(ResourcePool::new(limits))
    }

    #[test]
    fn unused_reservations_are_returned_on_drop_and_settle() {
        let pool = pool(ResourceLimits {
            max_turns: 4,
            max_tool_calls: 8,
            max_concurrency: 2,
            ..ResourceLimits::default()
        });
        let mut reservation = pool
            .reserve(&ResourceRequest {
                turns: 3,
                tool_calls: 4,
                output_bytes: 100,
                estimated_tokens: 50,
                actual_tokens: 40,
                spend_micros: 10,
                wall_time_ms: 1000,
                concurrency: 1,
            })
            .unwrap();
        assert_eq!(pool.usage().turns, 3);
        assert_eq!(pool.usage().concurrency, 1);
        assert!(reservation.try_consume_turn());
        assert!(reservation.try_consume_tool_call());
        assert!(reservation.try_record_output(25));
        reservation.settle();
        // Only one turn / one call / 25 bytes remain accounted.
        let usage = pool.usage();
        assert_eq!(usage.turns, 1);
        assert_eq!(usage.tool_calls, 1);
        assert_eq!(usage.output_bytes, 25);
        assert_eq!(usage.estimated_tokens, 0);
        assert_eq!(usage.actual_tokens, 0);
        assert_eq!(usage.spend_micros, 0);
        assert_eq!(usage.wall_time_ms, 0);
        assert_eq!(usage.concurrency, 0);
        // Settle is idempotent.
        reservation.settle();
        assert_eq!(pool.usage().turns, 1);

        // Drop without settle also returns unused capacity.
        {
            let _guard = pool
                .reserve(&ResourceRequest {
                    turns: 2,
                    concurrency: 1,
                    ..ResourceRequest::default()
                })
                .unwrap();
        }
        assert_eq!(pool.usage().turns, 1);
        assert_eq!(pool.usage().concurrency, 0);
    }

    #[test]
    fn reservation_dimensions_cannot_be_exceeded() {
        let pool = pool(ResourceLimits {
            max_turns: 4,
            max_tool_calls: 4,
            max_output_bytes: 16,
            max_estimated_tokens: 16,
            max_actual_tokens: 16,
            max_spend_micros: 10,
            max_wall_time_ms: 10,
            max_concurrency: 1,
        });
        let mut reservation = pool
            .reserve(&ResourceRequest {
                turns: 1,
                tool_calls: 1,
                output_bytes: 8,
                estimated_tokens: 8,
                actual_tokens: 8,
                spend_micros: 4,
                wall_time_ms: 4,
                concurrency: 1,
            })
            .unwrap();
        assert!(reservation.try_consume_turn());
        assert!(!reservation.try_consume_turn());
        assert!(reservation.try_consume_tool_call());
        assert!(!reservation.try_consume_tool_call());
        assert!(reservation.try_record_output(8));
        assert!(!reservation.try_record_output(1));
        assert!(reservation.try_record_estimated_tokens(8));
        assert!(!reservation.try_record_estimated_tokens(1));
        assert!(reservation.try_record_actual_tokens(8));
        assert!(!reservation.try_record_actual_tokens(1));
        assert!(reservation.try_record_spend_micros(4));
        assert!(!reservation.try_record_spend_micros(1));
        assert!(reservation.try_record_wall_time_ms(4));
        assert!(!reservation.try_record_wall_time_ms(1));
    }

    #[test]
    fn exhausted_dimension_returns_useful_reason() {
        let pool = pool(ResourceLimits {
            max_turns: 2,
            max_tool_calls: 2,
            max_concurrency: 1,
            ..ResourceLimits::default()
        });
        let _first = pool.reserve_launch().unwrap();
        let err = pool.reserve_launch().unwrap_err().to_string();
        assert!(err.contains("concurrency"), "{err}");
        let _ = pool.usage();
        drop(_first);
        let second = pool.reserve_launch().unwrap();
        drop(second);
        let third = pool
            .reserve(&ResourceRequest {
                turns: 5,
                concurrency: 0,
                ..ResourceRequest::default()
            })
            .unwrap_err()
            .to_string();
        assert!(third.contains("turns"), "{third}");
    }

    #[test]
    fn concurrent_reservations_never_exceed_parent_limits() {
        let pool = pool(ResourceLimits {
            max_turns: 10,
            max_tool_calls: 20,
            max_output_bytes: 1000,
            max_concurrency: 32,
            ..ResourceLimits::default()
        });
        let mut handles = Vec::new();
        for _ in 0..32 {
            let pool = Arc::clone(&pool);
            handles.push(thread::spawn(move || {
                if let Ok(mut reservation) = pool.reserve(&ResourceRequest {
                    turns: 2,
                    tool_calls: 4,
                    output_bytes: 100,
                    concurrency: 1,
                    ..ResourceRequest::default()
                }) {
                    // Short critical section only: no I/O under a pool lock.
                    assert!(reservation.try_consume_turn());
                    assert!(reservation.try_consume_turn());
                    thread::yield_now();
                    reservation.settle();
                    true
                } else {
                    false
                }
            }));
        }
        let granted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|granted| *granted)
            .count();
        // 10 turns / 2 per child = 5 children max (even if concurrency recycles).
        assert_eq!(granted, 5);
        let usage = pool.usage();
        assert_eq!(usage.turns, 10);
        assert_eq!(usage.tool_calls, 0);
        assert_eq!(usage.output_bytes, 0);
        assert_eq!(usage.concurrency, 0);
    }

    #[test]
    fn launch_permit_reservation_reports_concurrency_available() {
        let pool = pool(ResourceLimits {
            max_turns: 4,
            max_concurrency: 2,
            ..ResourceLimits::default()
        });
        let a = pool.reserve_launch().unwrap();
        let b = pool.reserve_launch().unwrap();
        let err = pool.reserve_launch().unwrap_err();
        assert!(matches!(
            err,
            ReserveError::Exhausted {
                resource: "concurrency",
                available: 0,
                ..
            }
        ));
        drop(a);
        let c = pool.reserve_launch().unwrap();
        drop(b);
        drop(c);
        assert_eq!(pool.usage().concurrency, 0);
    }
}
