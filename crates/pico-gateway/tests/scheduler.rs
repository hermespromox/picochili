use pico_gateway::{
    DueBatch, Job, ManualClock, Schedule, Scheduler, SchedulerState, SpendCap, Tokens,
};

fn empty_state() -> SchedulerState {
    SchedulerState::default()
}

#[test]
fn interval_runs_with_stable_run_ids() {
    let jobs = vec![Job::probe("probe-http", Schedule::interval(60, 0))];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(10, 1000));
    let b = s.tick_at(0);
    assert_eq!(b.probes.len(), 1);
    assert_eq!(b.probes[0].run_id, "probe-http@0");
    assert_eq!(b.probes[0].scheduled_for, 0);
    assert!(!b.probes[0].missed);
    assert!(s.tick_at(59).is_empty());
    let b = s.tick_at(60);
    assert_eq!(b.probes[0].run_id, "probe-http@60");
    assert!(b.model.is_empty());
    // Same slot in a rebuilt scheduler yields the same stable run ID.
    let mut s2 = Scheduler::new(
        vec![Job::probe("probe-http", Schedule::interval(60, 0))],
        empty_state(),
        SpendCap::new(10, 1000),
    );
    assert_eq!(s2.tick_at(60).probes[0].run_id, "probe-http@60");
}

#[test]
fn utc_daily_schedule_fires_at_utc_time() {
    // Day 0 02:30 UTC = 9000 seconds.
    let jobs = vec![Job::probe("morning", Schedule::utc_daily(2, 30))];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(10, 1000));
    assert!(s.tick_at(0).is_empty());
    assert!(s.tick_at(8999).is_empty());
    let b = s.tick_at(9000);
    assert_eq!(b.probes.len(), 1);
    assert_eq!(b.probes[0].run_id, "morning@9000");
    assert!(s.tick_at(9001).is_empty());
    let next = s.tick_at(86_400 + 9000);
    assert_eq!(next.probes[0].run_id, format!("morning@{}", 86_400 + 9000));
}

#[test]
fn invalid_utc_time_never_runs() {
    let jobs = vec![Job::probe("bad", Schedule::utc_daily(25, 0))];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(1, 1));
    assert!(s.tick_at(1_000_000).is_empty());
}

#[test]
fn reboot_runs_at_most_one_missed_slot_per_job() {
    let jobs = vec![Job::probe("probe", Schedule::interval(60, 0))];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(10, 1000));
    let b = s.tick_at(10_000); // latest slot is 9960; 166 slots were missed
    assert_eq!(b.probes.len(), 1);
    assert_eq!(b.probes[0].run_id, "probe@9960");
    assert_eq!(b.probes[0].scheduled_for, 9960);
    assert!(b.probes[0].missed);
    assert_eq!(s.state().last_scheduled.get("probe"), Some(&9960));
    // Same tick again produces nothing.
    assert!(s.tick_at(10_000).is_empty());
    // Next slot runs normally.
    let next = s.tick_at(10_020);
    assert_eq!(next.probes[0].run_id, "probe@10020");
    assert_eq!(next.probes[0].scheduled_for, 10020);
    assert!(!next.probes[0].missed);
}

#[test]
fn restored_reboot_state_does_not_replay_runs() {
    let jobs = vec![Job::probe("probe", Schedule::interval(30, 0))];
    let mut s = Scheduler::new(jobs.clone(), empty_state(), SpendCap::new(10, 1000));
    let first = s.tick_at(300);
    assert_eq!(first.probes[0].run_id, "probe@300");
    let json = serde_json::to_string(s.state()).unwrap();
    let state: SchedulerState = serde_json::from_str(&json).unwrap();
    let mut rebooted = Scheduler::new(jobs, state, SpendCap::new(10, 1000));
    assert!(rebooted.tick_at(300).is_empty());
    assert!(rebooted.tick_at(329).is_empty());
    assert_eq!(rebooted.tick_at(330).probes[0].run_id, "probe@330");
}

#[test]
fn probes_run_even_when_model_spend_cap_is_exhausted() {
    let jobs = vec![
        Job::probe("probe", Schedule::interval(30, 0)),
        Job::model("ai", Schedule::interval(30, 0), Tokens(100)).enabled(),
    ];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(1, 100));
    let b = s.tick_at(30);
    assert_eq!(b.probes.len(), 1);
    assert_eq!(b.model.len(), 1);
    assert_eq!(b.model[0].run_id, "ai@30");
    assert_eq!(s.spend().used_requests.0, 1);
    assert_eq!(s.spend().used_tokens.0, 100);

    let b = s.tick_at(60);
    assert_eq!(b.probes.len(), 1, "probes stay model-free");
    assert!(
        b.model.is_empty(),
        "model request cap blocks scheduled spend"
    );
    assert_eq!(s.spend().used_requests.0, 1);
}

#[test]
fn token_cap_blocks_model_job_before_dispatch() {
    let jobs = vec![
        Job::probe("probe", Schedule::interval(30, 0)),
        Job::model("ai", Schedule::interval(30, 0), Tokens(100)).enabled(),
    ];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(10, 150));
    let b = s.tick_at(30);
    assert_eq!(b.model.len(), 1);
    assert_eq!(s.spend().used_requests.0, 1);
    assert_eq!(s.spend().used_tokens.0, 100);
    let b = s.tick_at(60);
    assert_eq!(b.probes.len(), 1);
    assert!(b.model.is_empty());
    assert_eq!(s.spend().used_requests.0, 1);
    assert_eq!(s.spend().used_tokens.0, 100);
}

#[test]
fn owner_disabled_model_job_never_runs_or_spends() {
    let jobs = vec![
        Job::probe("probe", Schedule::interval(30, 0)),
        Job::model("ai", Schedule::interval(30, 0), Tokens(10)),
    ];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(10, 1000));
    let b = s.tick_at(30);
    assert_eq!(b.probes.len(), 1);
    assert!(b.model.is_empty());
    assert_eq!(s.spend().used_requests.0, 0);
    assert!(s.tick_at(60).model.is_empty());
    assert_eq!(s.spend().used_requests.0, 0);
}

#[test]
fn jobs_stay_sorted_by_stable_id_and_batches_are_partitioned() {
    let jobs = vec![
        Job::model("z-model", Schedule::interval(10, 0), Tokens(1)).enabled(),
        Job::probe("b-probe", Schedule::interval(10, 0)),
        Job::probe("a-probe", Schedule::interval(10, 0)),
        Job::model("m-model", Schedule::interval(10, 0), Tokens(1)).enabled(),
    ];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(10, 100));
    let b: DueBatch = s.tick_at(10);
    let probe_ids: Vec<_> = b.probes.iter().map(|r| r.job_id.as_str()).collect();
    let model_ids: Vec<_> = b.model.iter().map(|r| r.job_id.as_str()).collect();
    assert_eq!(probe_ids, vec!["a-probe", "b-probe"]);
    assert_eq!(model_ids, vec!["m-model", "z-model"]);
    assert_eq!(b.all().len(), 4);
}

#[test]
fn clock_injection_is_deterministic() {
    let jobs = vec![Job::probe("probe", Schedule::interval(60, 100))];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(1, 1));
    let mut clock = ManualClock::new(99);
    assert!(s.tick(&clock).is_empty());
    clock.set(100);
    let b = s.tick(&clock);
    assert_eq!(b.probes[0].run_id, "probe@100");
    clock.advance(59);
    assert!(s.tick(&clock).is_empty());
    clock.advance(1);
    assert_eq!(s.tick(&clock).probes[0].run_id, "probe@160");
}

#[test]
fn zero_interval_is_never_due() {
    let jobs = vec![Job::probe("bad", Schedule::interval(0, 0))];
    let mut s = Scheduler::new(jobs, empty_state(), SpendCap::new(1, 1));
    assert!(s.tick_at(1000).is_empty());
}
