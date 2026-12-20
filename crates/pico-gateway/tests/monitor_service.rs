#[path = "common/async_fakes.rs"]
mod fakes;

use fakes::{all_ok, api_fail, outcome, FakeProbe, FakeSink, Step, TestClock};
use pico_gateway::{
    AlertKind, CheckStatus, Clock, Dimension, IncidentState, MonitorService, Severity,
};
use std::sync::Arc;

fn monitor(clock: &Arc<TestClock>, alias: &str) -> MonitorService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock.clone();
    MonitorService::new("pve", dyn_clock).with_alias(alias)
}

#[tokio::test(flavor = "current_thread")]
async fn opens_on_third_failure_alerts_once_then_suppresses() {
    let clock = Arc::new(TestClock::new(1000));
    let mut mon = monitor(&clock, "proxmox-nuc");
    let probe = FakeProbe::repeating(api_fail(), 4);
    let mut sink = FakeSink::default();
    for i in 0..4 {
        clock.set(1000 + i * 30);
        let report = mon.probe_once(&probe, &mut sink).await.unwrap();
        if i < 2 {
            assert_eq!(report.alerts_enqueued, 0);
            assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Suspect);
        }
    }
    assert_eq!(sink.alerts.len(), 1);
    let alert = &sink.alerts[0];
    assert_eq!(alert.kind, AlertKind::Opened);
    assert_eq!(alert.host_alias, "proxmox-nuc");
    assert_eq!(alert.check, "api");
    assert_eq!(alert.failed_checks, vec!["api".to_string()]);
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Open);
    assert_eq!(mon.alerts_enqueued_total(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn alert_payload_carries_last_success_and_alias() {
    let clock = Arc::new(TestClock::new(900));
    let mut mon = monitor(&clock, "proxmox-nuc");
    let mut sink = FakeSink::default();
    mon.probe_once(&FakeProbe::new(vec![all_ok()]), &mut sink)
        .await
        .unwrap();
    let probe = FakeProbe::repeating(api_fail(), 3);
    for _ in 0..3 {
        clock.advance(10);
        mon.probe_once(&probe, &mut sink).await.unwrap();
    }
    assert_eq!(sink.alerts.len(), 1);
    let a = &sink.alerts[0];
    assert_eq!(a.host_alias, "proxmox-nuc");
    assert_eq!(a.opened_at, 930);
    assert_eq!(a.detected_at, 930);
    assert_eq!(a.last_success_at, Some(900));
    assert_eq!(a.last_success_check.as_deref(), Some("api"));
    assert_eq!(a.failed_checks, vec!["api".to_string()]);
    assert!(a.render().contains("alias=proxmox-nuc"));
}

#[tokio::test(flavor = "current_thread")]
async fn closes_on_second_success_and_emits_resolved() {
    let clock = Arc::new(TestClock::new(100));
    let mut mon = monitor(&clock, "pvealias");
    let mut sink = FakeSink::default();
    let fail = FakeProbe::repeating(api_fail(), 3);
    for i in 0..3 {
        clock.set(100 + i);
        mon.probe_once(&fail, &mut sink).await.unwrap();
    }
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Open);

    clock.set(200);
    let ok = FakeProbe::new(vec![all_ok()]);
    let r1 = mon.probe_once(&ok, &mut sink).await.unwrap();
    assert_eq!(r1.alerts_enqueued, 0);
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Recovering);

    clock.set(230);
    let ok2 = FakeProbe::new(vec![all_ok()]);
    let r2 = mon.probe_once(&ok2, &mut sink).await.unwrap();
    assert_eq!(r2.alerts_enqueued, 1);
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Healthy);
    assert_eq!(sink.alerts.last().unwrap().kind, AlertKind::Resolved);
    assert_eq!(sink.alerts.last().unwrap().resolved_at, Some(230));
}

#[tokio::test(flavor = "current_thread")]
async fn failure_during_recovery_resets_counter() {
    let clock = Arc::new(TestClock::new(100));
    let mut mon = monitor(&clock, "pvealias");
    let mut sink = FakeSink::default();
    let fail3 = FakeProbe::repeating(api_fail(), 3);
    for i in 0..3 {
        clock.set(100 + i);
        mon.probe_once(&fail3, &mut sink).await.unwrap();
    }
    let ok = FakeProbe::new(vec![all_ok()]);
    clock.set(200);
    mon.probe_once(&ok, &mut sink).await.unwrap();
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Recovering);
    let fail = FakeProbe::new(vec![Step::Outcome(outcome(&[(
        Dimension::Api,
        CheckStatus::Fail,
    )]))]);
    clock.set(230);
    mon.probe_once(&fail, &mut sink).await.unwrap();
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Open);
    for at in [300, 330, 360] {
        clock.set(at);
        let ok = FakeProbe::new(vec![all_ok()]);
        mon.probe_once(&ok, &mut sink).await.unwrap();
    }
    assert_eq!(mon.tracker().state("pve", "api"), IncidentState::Healthy);
    assert_eq!(sink.alerts.last().unwrap().kind, AlertKind::Resolved);
}

#[tokio::test(flavor = "current_thread")]
async fn auth_failure_is_critical_configuration_incident() {
    let clock = Arc::new(TestClock::new(500));
    let mut mon = monitor(&clock, "pvealias");
    let mut sink = FakeSink::default();
    let auth_fail = Step::Outcome(outcome(&[(Dimension::Auth, CheckStatus::Fail)]));
    let probe = FakeProbe::repeating(auth_fail, 3);
    for i in 0..3 {
        clock.set(500 + i);
        mon.probe_once(&probe, &mut sink).await.unwrap();
    }
    assert_eq!(sink.alerts.len(), 1);
    assert_eq!(sink.alerts[0].check, "auth");
    assert_eq!(sink.alerts[0].severity, Severity::Critical);
    assert!(sink.alerts[0].render().contains("severity=critical"));
}

#[tokio::test(flavor = "current_thread")]
async fn probe_timeout_marks_transport_dimension_failed() {
    tokio::time::pause();
    let clock = Arc::new(TestClock::new(100));
    let mut mon = monitor(&clock, "pvealias").with_probe_timeout(5);
    let probe = FakeProbe::repeating(Step::Hang, 3);
    let mut sink = FakeSink::default();
    for i in 0..3 {
        clock.set(100 + i * 30);
        let report = mon.probe_once(&probe, &mut sink).await.unwrap();
        assert!(report.timed_out);
        assert!(report.failed_dimensions.contains(&Dimension::Tcp));
    }
    assert_eq!(mon.tracker().state("pve", "tcp"), IncidentState::Open);
    assert_eq!(sink.alerts.len(), 1);
    assert_eq!(sink.alerts[0].check, "tcp");
}

#[tokio::test(flavor = "current_thread")]
async fn unknown_dimension_is_not_a_failure() {
    let clock = Arc::new(TestClock::new(100));
    let mut mon = monitor(&clock, "pvealias");
    let step = Step::Outcome(outcome(&[(Dimension::Workload, CheckStatus::Unknown)]));
    let probe = FakeProbe::repeating(step, 5);
    let mut sink = FakeSink::default();
    for i in 0..5 {
        clock.set(100 + i);
        let r = mon.probe_once(&probe, &mut sink).await.unwrap();
        assert!(r.failed_dimensions.is_empty());
    }
    assert!(sink.alerts.is_empty());
    assert_eq!(
        mon.tracker().state("pve", "workload"),
        IncidentState::Healthy
    );
}
