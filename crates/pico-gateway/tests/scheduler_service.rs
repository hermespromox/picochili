use pico_gateway::Schedule;
use pico_gateway::{
    BoxFuture, Clock, Job, ScheduledRun, Scheduler, SchedulerHandler, SchedulerService,
    SchedulerState, SpendCap, StopToken, Tokens,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct TestClock(AtomicU64);
impl TestClock {
    fn new(v: u64) -> Self {
        Self(AtomicU64::new(v))
    }
    fn set(&self, v: u64) {
        self.0.store(v, Ordering::SeqCst);
    }
    fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}
impl Clock for TestClock {
    fn now_secs(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct FakeHandler {
    runs: Vec<ScheduledRun>,
    fail_job: Option<String>,
}

impl SchedulerHandler for FakeHandler {
    fn on_run(&mut self, run: ScheduledRun) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.runs.push(run.clone());
            if self.fail_job.as_deref() == Some(run.job_id.as_str()) {
                Err(format!("boom {}", run.job_id))
            } else {
                Ok(())
            }
        })
    }
}

fn service(
    jobs: Vec<Job>,
    cap: SpendCap,
    clock: Arc<TestClock>,
    tick_secs: u64,
) -> SchedulerService {
    let dyn_clock: Arc<dyn Clock + Send + Sync> = clock;
    let sched = Scheduler::new(jobs, SchedulerState::default(), cap);
    SchedulerService::new(sched, tick_secs, dyn_clock)
}

#[tokio::test(flavor = "current_thread")]
async fn probes_dispatch_before_model_jobs_with_stable_ids() {
    let clock = Arc::new(TestClock::new(0));
    let jobs = vec![
        Job::model("z-model", Schedule::interval(30, 0), Tokens(10)).enabled(),
        Job::probe("b-probe", Schedule::interval(30, 0)),
        Job::probe("a-probe", Schedule::interval(30, 0)),
    ];
    let mut svc = service(jobs, SpendCap::new(5, 100), clock.clone(), 30);
    clock.set(30);
    let mut handler = FakeHandler::default();
    let report = svc.tick_once(&mut handler).await;
    let ids: Vec<_> = report
        .dispatched
        .iter()
        .map(|r| r.run_id.as_str())
        .collect();
    assert_eq!(ids, vec!["a-probe@30", "b-probe@30", "z-model@30"]);
    assert!(report.failures.is_empty());
    // Rebuild with the same state: no duplicate dispatch for the same slot.
    let state = svc.state().clone();
    let rebuilt = Scheduler::new(
        vec![Job::probe("a-probe", Schedule::interval(30, 0))],
        state,
        SpendCap::new(5, 100),
    );
    let mut svc2 = SchedulerService::new(rebuilt, 30, Arc::new(TestClock::new(30)));
    let r2 = svc2.tick_once(&mut FakeHandler::default()).await;
    assert!(r2.dispatched.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn missed_run_is_dispatched_once_after_downtime() {
    let clock = Arc::new(TestClock::new(0));
    let jobs = vec![Job::probe("probe", Schedule::interval(60, 0))];
    let mut svc = service(jobs, SpendCap::new(1, 1), clock.clone(), 30);
    clock.set(10_000);
    let mut handler = FakeHandler::default();
    let first = svc.tick_once(&mut handler).await;
    assert_eq!(first.dispatched.len(), 1);
    assert_eq!(first.dispatched[0].run_id, "probe@9960");
    assert!(first.dispatched[0].missed);
    let second = svc.tick_once(&mut handler).await;
    assert!(second.dispatched.is_empty());
    clock.advance(20);
    let third = svc.tick_once(&mut handler).await;
    assert_eq!(third.dispatched[0].run_id, "probe@10020");
    assert!(!third.dispatched[0].missed);
    assert_eq!(handler.runs.len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn model_request_cap_is_daily_and_probes_never_blocked() {
    let clock = Arc::new(TestClock::new(0));
    let jobs = vec![
        Job::probe("probe", Schedule::interval(30, 0)),
        Job::model("ai", Schedule::interval(30, 0), Tokens(10)).enabled(),
    ];
    let mut svc = service(jobs, SpendCap::new(1, 10), clock.clone(), 30);
    clock.set(30);
    let mut handler = FakeHandler::default();
    let r1 = svc.tick_once(&mut handler).await;
    assert_eq!(r1.dispatched.len(), 2);
    assert_eq!(svc.spend().used_requests.0, 1);
    assert_eq!(svc.spend().used_tokens.0, 10);

    clock.set(60);
    let r2 = svc.tick_once(&mut handler).await;
    let ids: Vec<_> = r2.dispatched.iter().map(|r| r.job_id.as_str()).collect();
    assert_eq!(ids, vec!["probe"], "probe still runs when model cap is hit");
    assert_eq!(svc.spend().used_requests.0, 1);

    // Next UTC day resets the daily counters and allows one more model run.
    clock.set(86_400 + 30);
    let r3 = svc.tick_once(&mut handler).await;
    assert_eq!(r3.dispatched.len(), 2);
    assert_eq!(svc.spend().used_requests.0, 1);
    assert_eq!(svc.spend().used_tokens.0, 10);
    assert!(r3.dispatched.iter().any(|r| r.job_id == "ai"));
}

#[tokio::test(flavor = "current_thread")]
async fn token_cap_and_model_failure_do_not_block_probes() {
    let clock = Arc::new(TestClock::new(0));
    let jobs = vec![
        Job::model("ai", Schedule::interval(30, 0), Tokens(100)).enabled(),
        Job::probe("probe", Schedule::interval(30, 0)),
    ];
    let mut svc = service(jobs, SpendCap::new(10, 50), clock.clone(), 30);
    clock.set(30);
    let mut handler = FakeHandler::default();
    let r1 = svc.tick_once(&mut handler).await;
    let ids: Vec<_> = r1.dispatched.iter().map(|r| r.job_id.as_str()).collect();
    assert_eq!(ids, vec!["probe"]);
    assert_eq!(svc.spend().used_requests.0, 0);

    // With enough budget, a failing model handler is reported but the probe
    // (dispatched first) still runs and model failure does not veto it.
    let clock2 = Arc::new(TestClock::new(0));
    let jobs2 = vec![
        Job::probe("probe", Schedule::interval(30, 0)),
        Job::model("ai", Schedule::interval(30, 0), Tokens(10)).enabled(),
    ];
    let mut svc2 = service(jobs2, SpendCap::new(10, 100), clock2.clone(), 30);
    clock2.set(30);
    let mut failing = FakeHandler {
        runs: Vec::new(),
        fail_job: Some("ai".to_string()),
    };
    let r2 = svc2.tick_once(&mut failing).await;
    let ids2: Vec<_> = r2.dispatched.iter().map(|r| r.job_id.as_str()).collect();
    assert_eq!(ids2, vec!["probe", "ai"]);
    assert_eq!(r2.failures.len(), 1);
    assert_eq!(r2.failures[0].0, "ai@30");
}

struct SharedHandler {
    runs: Arc<std::sync::Mutex<Vec<ScheduledRun>>>,
}

impl SchedulerHandler for SharedHandler {
    fn on_run(&mut self, run: ScheduledRun) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.runs.lock().unwrap().push(run);
            Ok(())
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn run_loop_ticks_and_stops_on_cancellation() {
    tokio::time::pause();
    let clock = Arc::new(TestClock::new(0));
    let jobs = vec![Job::probe("probe", Schedule::interval(10, 0))];
    let mut svc = service(jobs, SpendCap::new(1, 1), clock.clone(), 10);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut handler = SharedHandler { runs: seen.clone() };
    let (stop_handle, token) = StopToken::new();
    let stopper = async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(seen.lock().unwrap().len(), 1);
        clock.set(10);
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(seen.lock().unwrap().len(), 2);
        stop_handle.stop();
    };
    let run = svc.run(&mut handler, token);
    let (res, ()) = tokio::join!(run, stopper);
    assert!(res.is_ok());
    let ids: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.run_id.clone())
        .collect();
    assert_eq!(ids, vec!["probe@0", "probe@10"]);
}
