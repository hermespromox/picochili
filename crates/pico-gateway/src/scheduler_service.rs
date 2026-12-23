//! Async scheduler service wrapping the deterministic [`crate::scheduler`].
//!
//! Probe jobs are dispatched before model jobs in each tick. A model job
//! failure (or the model spend cap) never prevents probe jobs from running:
//! probes are model-free and always pass `Scheduler::tick_at`'s `allowed`
//! check, while only model jobs reserve request/token budget. Missed slots
//! are capped at one run per job by the pure scheduler. Model spend counters
//! reset at each UTC day boundary.

use crate::clock::Clock;
use crate::runtime::{BoxFuture, StopToken};
use crate::scheduler::{DueRun, Scheduler, SpendCap};
use std::sync::Arc;
use std::time::Duration;
use tokio::select;

/// Stable scheduled run descriptor (job ID plus scheduled slot).
pub type ScheduledRun = DueRun;

pub trait SchedulerHandler {
    fn on_run(&mut self, run: ScheduledRun) -> BoxFuture<'_, Result<(), String>>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    pub dispatched: Vec<ScheduledRun>,
    pub failures: Vec<(String, String)>,
}

pub struct SchedulerService {
    scheduler: Scheduler,
    tick_interval_secs: u64,
    clock: Arc<dyn Clock + Send + Sync>,
    spend_day: u64,
}

impl SchedulerService {
    pub fn new(
        scheduler: Scheduler,
        tick_interval_secs: u64,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Self {
        let spend_day = clock.now_secs() / 86_400;
        Self {
            scheduler,
            tick_interval_secs: tick_interval_secs.max(1),
            clock,
            spend_day,
        }
    }

    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    pub fn spend(&self) -> &SpendCap {
        self.scheduler.spend()
    }

    pub fn scheduler_mut(&mut self) -> &mut Scheduler {
        &mut self.scheduler
    }

    pub fn state(&self) -> &crate::scheduler::SchedulerState {
        self.scheduler.state()
    }

    /// Reset per-day model counters at UTC midnight.
    fn rollover_spend(&mut self, now: u64) {
        let day = now / 86_400;
        if day != self.spend_day {
            self.spend_day = day;
            let spend = self.scheduler.spend_mut();
            spend.used_requests.0 = 0;
            spend.used_tokens.0 = 0;
        }
    }

    /// Compute due runs and dispatch probes first, then model jobs.
    pub async fn tick_once<H: SchedulerHandler>(&mut self, handler: &mut H) -> TickReport {
        let now = self.clock.now_secs();
        self.rollover_spend(now);
        let batch = self.scheduler.tick_at(now);
        let mut report = TickReport::default();
        for run in batch.probes.into_iter().chain(batch.model) {
            let run_id = run.run_id.clone();
            match handler.on_run(run.clone()).await {
                Ok(()) => report.dispatched.push(run),
                Err(err) => {
                    report.failures.push((run_id, err));
                    report.dispatched.push(run);
                }
            }
        }
        report
    }

    /// Tick immediately, then every `tick_interval_secs` until stopped.
    pub async fn run<H: SchedulerHandler + Send>(
        &mut self,
        handler: &mut H,
        mut stop: StopToken,
    ) -> Result<(), String> {
        while !stop.is_stopped() {
            let _ = self.tick_once(handler).await;
            select! {
                _ = tokio::time::sleep(Duration::from_secs(self.tick_interval_secs)) => {}
                _ = stop.stopped() => {}
            }
        }
        Ok(())
    }
}
