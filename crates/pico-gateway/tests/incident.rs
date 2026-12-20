use pico_gateway::{
    AlertKind, IncidentState, IncidentTracker, Severity, Transition, SUPPRESSION_SECS,
};

fn open_warning(t: &mut IncidentTracker, at: u64) -> Transition {
    t.failure("pve", "api", Severity::Warning, at);
    t.failure("pve", "api", Severity::Warning, at + 1);
    t.failure("pve", "api", Severity::Warning, at + 2)
}

#[test]
fn opens_on_third_consecutive_failure() {
    let mut t = IncidentTracker::new();
    let r1 = t.failure("pve", "api", Severity::Warning, 1000);
    assert_eq!(r1.state, IncidentState::Suspect);
    assert!(r1.alert.is_none());
    let r2 = t.failure("pve", "api", Severity::Warning, 1001);
    assert_eq!(r2.state, IncidentState::Suspect);
    assert!(r2.alert.is_none());
    let r3 = t.failure("pve", "api", Severity::Warning, 1002);
    assert_eq!(r3.state, IncidentState::Open);
    let alert = r3.alert.expect("opened alert");
    assert_eq!(alert.kind, AlertKind::Opened);
    assert_eq!(alert.incident_id, "inc:pve:api:1002");
    assert_eq!(r3.incident_id.as_deref(), Some("inc:pve:api:1002"));
    assert!(!r3.suppressed);
    assert_eq!(t.state("pve", "api"), IncidentState::Open);
    assert_eq!(t.open_incidents().len(), 1);
}

#[test]
fn alert_payload_carries_evidence_without_model() {
    let mut t = IncidentTracker::new();
    t.set_alias("pve", "proxmox-nuc");
    t.success("pve", "api", 900);
    t.success("pve", "api", 910);
    t.failure("pve", "ping", Severity::Warning, 950);
    t.failure("pve", "ping", Severity::Warning, 951);
    let r = open_warning(&mut t, 960);
    let a = r.alert.expect("alert");
    assert_eq!(a.host_alias, "proxmox-nuc");
    assert_eq!(a.opened_at, 962);
    assert_eq!(a.detected_at, 962);
    assert_eq!(a.last_success_at, Some(910));
    assert_eq!(a.last_success_check.as_deref(), Some("api"));
    assert_eq!(a.failed_checks, vec!["api".to_string(), "ping".to_string()]);
    let text = a.render();
    assert!(text.contains("alias=proxmox-nuc"));
    assert!(text.contains("incident=inc:pve:api:962"));
    assert!(text.contains("last_success_at=910"));
    assert!(text.contains("last_success_check=api"));
    assert!(text.contains("failed_checks=api,ping"));
    assert!(text.contains("opened_at=962"));
}

#[test]
fn resolves_after_two_consecutive_successes() {
    let mut t = IncidentTracker::new();
    let opened = open_warning(&mut t, 1000);
    let id = opened.incident_id.unwrap();
    let r1 = t.success("pve", "api", 1010);
    assert_eq!(r1.state, IncidentState::Recovering);
    assert_eq!(r1.incident_id.as_deref(), Some(id.as_str()));
    assert!(r1.alert.is_none());
    let r2 = t.success("pve", "api", 1020);
    assert_eq!(r2.state, IncidentState::Healthy);
    assert!(r2.incident_id.is_none());
    let a = r2.alert.expect("resolved alert");
    assert_eq!(a.kind, AlertKind::Resolved);
    assert_eq!(a.incident_id, id);
    assert_eq!(a.resolved_at, Some(1020));
    assert_eq!(t.state("pve", "api"), IncidentState::Healthy);
    assert!(t.open_incidents().is_empty());
}

#[test]
fn recovery_counter_resets_on_failure() {
    let mut t = IncidentTracker::new();
    let opened = open_warning(&mut t, 1000);
    let id = opened.incident_id.unwrap();
    assert_eq!(
        t.success("pve", "api", 1010).state,
        IncidentState::Recovering
    );
    let back = t.failure("pve", "api", Severity::Warning, 1020);
    assert_eq!(back.state, IncidentState::Open);
    assert_eq!(back.incident_id.as_deref(), Some(id.as_str()));
    assert_eq!(t.machine("pve", "api").unwrap().consecutive_successes, 0);
    assert_eq!(
        t.success("pve", "api", 1030).state,
        IncidentState::Recovering
    );
    assert_eq!(t.success("pve", "api", 1040).state, IncidentState::Healthy);
}

#[test]
fn success_in_suspect_returns_healthy() {
    let mut t = IncidentTracker::new();
    t.failure("pve", "api", Severity::Warning, 100);
    t.failure("pve", "api", Severity::Warning, 101);
    let r = t.success("pve", "api", 102);
    assert_eq!(r.state, IncidentState::Healthy);
    assert!(r.alert.is_none());
    assert_eq!(t.machine("pve", "api").unwrap().consecutive_failures, 0);
}

#[test]
fn duplicate_notifications_suppressed_for_thirty_minutes() {
    let mut t = IncidentTracker::new();
    open_warning(&mut t, 1000); // last notified at 1002
    let early = t.failure("pve", "api", Severity::Warning, 1010);
    assert!(early.suppressed);
    assert!(early.alert.is_none());
    let before = t.failure("pve", "api", Severity::Warning, 1002 + SUPPRESSION_SECS - 1);
    assert!(before.suppressed);
    assert!(before.alert.is_none());
    let due = t.failure("pve", "api", Severity::Warning, 1002 + SUPPRESSION_SECS);
    assert!(!due.suppressed);
    assert_eq!(due.alert.unwrap().kind, AlertKind::Reminder);
    assert_eq!(
        t.machine("pve", "api").unwrap().incident_id.as_deref(),
        Some("inc:pve:api:1002")
    );
}

#[test]
fn severity_change_bypasses_suppression() {
    let mut t = IncidentTracker::new();
    open_warning(&mut t, 1000);
    let esc = t.failure("pve", "api", Severity::Critical, 1050);
    assert!(!esc.suppressed);
    let a = esc.alert.expect("severity change alert");
    assert_eq!(a.kind, AlertKind::SeverityChanged);
    assert_eq!(a.severity, Severity::Critical);
    let dup = t.failure("pve", "api", Severity::Critical, 1060);
    assert!(dup.suppressed);
    assert!(dup.alert.is_none());
    // Downgrade is also a severity change and is preserved immediately.
    let down = t.failure("pve", "api", Severity::Warning, 1070);
    let a2 = down.alert.expect("downgrade alert");
    assert_eq!(a2.kind, AlertKind::SeverityChanged);
    assert_eq!(a2.severity, Severity::Warning);
}

#[test]
fn new_incident_after_resolve_has_new_id() {
    let mut t = IncidentTracker::new();
    let first = open_warning(&mut t, 1000).incident_id.unwrap();
    t.success("pve", "api", 1010);
    t.success("pve", "api", 1020);
    let second = open_warning(&mut t, 2000);
    let id2 = second.incident_id.unwrap();
    assert_ne!(first, id2);
    assert_eq!(second.alert.unwrap().kind, AlertKind::Opened);
    assert_eq!(id2, "inc:pve:api:2002");
}

#[test]
fn tracks_first_and_last_success_timestamps() {
    let mut t = IncidentTracker::new();
    t.success("pve", "api", 100);
    t.success("pve", "api", 200);
    let m = t.machine("pve", "api").unwrap();
    assert_eq!(m.first_success_at, Some(100));
    assert_eq!(m.last_success_at, Some(200));
    assert_eq!(m.last_success_check.as_deref(), Some("api"));
}

#[test]
fn tracker_state_survives_serialization() {
    let mut t = IncidentTracker::new();
    t.set_alias("pve", "box");
    open_warning(&mut t, 1000);
    let json = serde_json::to_string(&t).unwrap();
    let restored: IncidentTracker = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.state("pve", "api"), IncidentState::Open);
    let r = restored.machine("pve", "api").unwrap();
    assert_eq!(r.incident_id.as_deref(), Some("inc:pve:api:1002"));
    assert_eq!(r.last_notified_at, Some(1002));
}
