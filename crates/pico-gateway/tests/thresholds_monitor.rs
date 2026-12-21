#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{all_ok, api_fail, FakeProbe, FakeSink, TestClock};
use pico_gateway::{AlertKind, Clock, IncidentState, MonitorService};
use std::sync::Arc;

#[tokio::test(flavor = "current_thread")]
async fn with_thresholds_opens_on_second_failure_and_closes_on_third_success() {
    let clock = Arc::new(TestClock::new(100));
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    let mut mon = MonitorService::new("pve", dyn_clock).with_thresholds(2, 3);
    assert_eq!(mon.tracker().failures_to_open(), 2);
    assert_eq!(mon.tracker().successes_to_resolve(), 3);
    let mut sink = FakeSink::default();

    clock.set(100);
    let r1 = mon
        .probe_once(&FakeProbe::repeating(api_fail(), 1), &mut sink)
        .await
        .unwrap();
    assert_eq!(r1.alerts_enqueued, 0);
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Suspect);

    clock.set(130);
    let r2 = mon
        .probe_once(&FakeProbe::repeating(api_fail(), 1), &mut sink)
        .await
        .unwrap();
    assert_eq!(r2.alerts_enqueued, 1);
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Open);
    assert_eq!(sink.alerts.last().unwrap().kind, AlertKind::Opened);

    // Two successes are not enough under the third-success threshold.
    for at in [200, 230] {
        clock.set(at);
        let r = mon
            .probe_once(&FakeProbe::new(vec![all_ok()]), &mut sink)
            .await
            .unwrap();
        assert_eq!(r.alerts_enqueued, 0);
        assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Recovering);
    }
    clock.set(260);
    let r3 = mon
        .probe_once(&FakeProbe::new(vec![all_ok()]), &mut sink)
        .await
        .unwrap();
    assert_eq!(r3.alerts_enqueued, 1);
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Healthy);
    assert_eq!(sink.alerts.last().unwrap().kind, AlertKind::Resolved);
}

#[tokio::test(flavor = "current_thread")]
async fn default_thresholds_remain_three_and_two() {
    let clock = Arc::new(TestClock::new(100));
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    let mut mon = MonitorService::new("pve", dyn_clock);
    assert_eq!(mon.tracker().failures_to_open(), 3);
    assert_eq!(mon.tracker().successes_to_resolve(), 2);
    let mut sink = FakeSink::default();

    clock.set(100);
    mon.probe_once(&FakeProbe::repeating(api_fail(), 1), &mut sink)
        .await
        .unwrap();
    clock.set(130);
    let second = mon
        .probe_once(&FakeProbe::repeating(api_fail(), 1), &mut sink)
        .await
        .unwrap();
    assert_eq!(second.alerts_enqueued, 0);
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Suspect);
    clock.set(160);
    let third = mon
        .probe_once(&FakeProbe::repeating(api_fail(), 1), &mut sink)
        .await
        .unwrap();
    assert_eq!(third.alerts_enqueued, 1);
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Open);
}
