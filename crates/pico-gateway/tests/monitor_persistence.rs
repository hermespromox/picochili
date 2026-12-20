#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{all_ok, api_fail, FakeProbe, FakeSink, TestClock};
use pico_gateway::{Clock, IncidentState, MonitorService, StopToken};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;

fn monitor(clock: &Arc<TestClock>, alias: &str) -> MonitorService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    MonitorService::new("pve", dyn_clock).with_alias(alias)
}

#[tokio::test(flavor = "current_thread")]
async fn state_persists_and_reloads_open_incident() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("state.json");
    let clock = Arc::new(TestClock::new(100));
    let mut first = {
        let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
        MonitorService::new("pve", dyn_clock)
            .with_alias("prox")
            .with_state_path(&path)
    };
    let mut sink = FakeSink::default();
    let fail = FakeProbe::repeating(api_fail(), 3);
    for i in 0..3 {
        clock.set(100 + i);
        first.probe_once(&fail, &mut sink).await.unwrap();
    }
    assert!(path.exists());
    let raw = fs::read_to_string(&path).unwrap();
    assert!(raw.contains("inc:pve:api:"));

    let mut second = {
        let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
        MonitorService::new("pve", dyn_clock)
            .with_alias("prox")
            .with_state_path(&path)
    };
    assert_eq!(second.tracker().state("pve", "api"), IncidentState::Open);
    clock.set(500);
    let ok = FakeProbe::new(vec![all_ok()]);
    second.probe_once(&ok, &mut sink).await.unwrap();
    assert_eq!(
        second.tracker().state("pve", "api"),
        IncidentState::Recovering
    );
}

#[tokio::test(flavor = "current_thread")]
async fn persistence_failure_enters_degraded_mode_but_keeps_probing() {
    let dir = tempdir().unwrap();
    let blocker = dir.path().join("not-a-dir");
    fs::write(&blocker, b"x").unwrap();
    let bad_path = blocker.join("state.json");
    let clock = Arc::new(TestClock::new(100));
    let mut mon = {
        let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
        MonitorService::new("pve", dyn_clock)
            .with_alias("prox")
            .with_state_path(&bad_path)
    };
    let mut sink = FakeSink::default();
    let fail = FakeProbe::repeating(api_fail(), 4);
    let mut last = None;
    for i in 0..4 {
        clock.set(100 + i);
        last = Some(mon.probe_once(&fail, &mut sink).await.unwrap());
    }
    let report = last.unwrap();
    assert!(report.degraded);
    assert!(mon.is_degraded());
    assert!(mon.fault().unwrap().starts_with("persist:"));
    assert_eq!(mon.probe_count(), 4);
    assert_eq!(sink.alerts.len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn alert_sink_failure_is_exposed_and_not_counted_as_delivered() {
    let clock = Arc::new(TestClock::new(100));
    let mut mon = monitor(&clock, "pvealias");
    let mut sink = FakeSink {
        alerts: Vec::new(),
        fail: true,
    };
    let fail = FakeProbe::repeating(api_fail(), 3);
    for i in 0..3 {
        clock.set(100 + i);
        let r = mon.probe_once(&fail, &mut sink).await.unwrap();
        if i == 2 {
            assert_eq!(r.alerts_failed, 1);
            assert!(r.degraded);
        }
    }
    assert_eq!(mon.alerts_enqueued_total(), 0);
    assert!(mon.fault().unwrap().starts_with("sink:"));
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Open);
}

#[tokio::test(flavor = "current_thread")]
async fn run_loop_probes_interval_until_stopped() {
    tokio::time::pause();
    let clock = Arc::new(TestClock::new(0));
    let mut mon = monitor(&clock, "pvealias").with_probe_interval(30);
    let probe = FakeProbe::repeating(all_ok(), 10);
    let mut sink = FakeSink::default();
    let (stop_handle, token) = StopToken::new();
    let count = Arc::new(AtomicU64::new(0));
    let count_driver = count.clone();
    let stopper = async move {
        tokio::time::sleep(Duration::from_millis(1)).await;
        count_driver.store(1, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        count_driver.store(2, Ordering::SeqCst);
        stop_handle.stop();
    };
    let run = mon.run(&probe, &mut sink, token);
    let (res, ()) = tokio::join!(run, stopper);
    assert!(res.is_ok());
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(mon.probe_count(), 2);
    assert_eq!(mon.last_probe_unix(), Some(0));
}
