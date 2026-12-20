use pico_core::{
    deadline_reached, time_remaining, Clock, Deadline, DeterministicClock, FakeClock, MonoTime,
    SystemClock, UtcTime,
};
use std::time::Duration;

#[test]
fn deterministic_clock_advances_both_times() {
    let clock = DeterministicClock::from_millis(1_000, 50);
    assert_eq!(clock.utc_now(), UtcTime(1_000));
    assert_eq!(clock.monotonic_now(), MonoTime(50));
    clock.advance(Duration::from_millis(250));
    assert_eq!(clock.utc_now(), UtcTime(1_250));
    assert_eq!(clock.monotonic_now(), MonoTime(300));
}

#[test]
fn utc_and_monotonic_can_be_advanced_independently() {
    let clock = FakeClock::from_millis(5_000, 10);
    clock.advance_utc(Duration::from_secs(3600));
    clock.advance_monotonic(Duration::from_millis(5));
    assert_eq!(clock.utc_now().unix_millis(), 5_000 + 3_600_000);
    assert_eq!(clock.monotonic_now().as_millis(), 15);
    clock.set(UtcTime(42), MonoTime(7));
    assert_eq!(clock.utc_now(), UtcTime(42));
    assert_eq!(clock.monotonic_now(), MonoTime(7));
}

#[test]
fn clock_is_object_safe_and_builds_monotonic_deadlines() {
    let clock = DeterministicClock::from_millis(999_999, 100);
    let dyn_clock: &dyn Clock = &clock;
    let deadline = dyn_clock.deadline_after(Duration::from_secs(5));
    assert_eq!(deadline, Deadline::at(MonoTime(5_100)));
    assert_eq!(
        Deadline::from_now(dyn_clock, Duration::from_millis(250)),
        Deadline::at(MonoTime(350))
    );
    // UTC is irrelevant to deadline construction.
    assert!(!deadline.is_expired(clock.monotonic_now()));
}

#[test]
fn deadline_expires_exactly_at_boundary() {
    let deadline = Deadline::at(MonoTime(1_000));
    assert!(!deadline.is_expired(MonoTime(999)));
    assert!(deadline.is_expired(MonoTime(1_000)));
    assert!(deadline.is_expired(MonoTime(1_001)));
    assert!(!deadline_reached(MonoTime(999), deadline));
    assert!(deadline_reached(MonoTime(1_000), deadline));
}

#[test]
fn remaining_time_saturates_at_zero() {
    let deadline = Deadline::at(MonoTime(1_000));
    assert_eq!(
        deadline.remaining(MonoTime(400)),
        Duration::from_millis(600)
    );
    assert_eq!(deadline.remaining(MonoTime(1_000)), Duration::ZERO);
    assert_eq!(deadline.remaining(MonoTime(9_000)), Duration::ZERO);
    assert_eq!(time_remaining(MonoTime(1_200), deadline), Duration::ZERO);
}

#[test]
fn time_arithmetic_saturates_instead_of_overflowing() {
    let max = MonoTime::from_millis(u64::MAX);
    assert_eq!(max.saturating_add(Duration::from_secs(1)), max);
    assert_eq!(
        MonoTime::ZERO.saturating_sub(Duration::from_secs(1)),
        MonoTime::ZERO
    );
    let utc = UtcTime::from_unix_millis(i64::MAX);
    assert_eq!(utc.saturating_add(Duration::from_secs(1)), utc);
    let mono = MonoTime::from_millis(500);
    let d = Deadline::at(mono);
    assert_eq!(d.instant(), mono);
}

#[test]
fn clock_types_round_trip_through_serde() {
    let vals = [
        serde_json::to_string(&UtcTime(123)).unwrap(),
        serde_json::to_string(&MonoTime(456)).unwrap(),
        serde_json::to_string(&Deadline::at(MonoTime(789))).unwrap(),
    ];
    assert_eq!(vals[0], "123");
    assert_eq!(
        serde_json::from_str::<UtcTime>(&vals[0]).unwrap(),
        UtcTime(123)
    );
    assert_eq!(
        serde_json::from_str::<MonoTime>(&vals[1]).unwrap(),
        MonoTime(456)
    );
    assert_eq!(
        serde_json::from_str::<Deadline>(&vals[2]).unwrap(),
        Deadline::at(MonoTime(789))
    );
}

#[test]
fn system_clock_monotonic_time_is_non_decreasing_and_utc_is_positive() {
    let clock = SystemClock::new();
    let a = clock.monotonic_now();
    let b = clock.monotonic_now();
    assert!(b >= a);
    assert!(clock.utc_now().unix_millis() > 1_600_000_000_000);
    let deadline = clock.deadline_after(Duration::ZERO);
    assert!(deadline.is_expired(clock.monotonic_now()));
}
