//! Deterministic scheduler for interval and UTC-daily jobs.
//!
//! Job and run IDs are stable (`job_id` and `job_id@scheduled_for`). On
//! reboot each job yields at most one missed run, anchored at the latest
//! scheduled slot. Model-free probes always run; model jobs require the owner
//! to enable them and are capped by request and token counters.

use crate::clock::Clock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Requests(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Tokens(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendCap {
    pub max_requests: Requests,
    pub max_tokens: Tokens,
    pub used_requests: Requests,
    pub used_tokens: Tokens,
}

impl SpendCap {
    pub fn new(max_requests: u64, max_tokens: u64) -> Self {
        Self {
            max_requests: Requests(max_requests),
            max_tokens: Tokens(max_tokens),
            used_requests: Requests(0),
            used_tokens: Tokens(0),
        }
    }

    pub fn can_start(&self, estimated: Tokens) -> bool {
        self.used_requests.0 < self.max_requests.0
            && self.used_tokens.0.saturating_add(estimated.0) <= self.max_tokens.0
    }

    /// Reserve one request and the estimated token budget if both fit.
    pub fn try_reserve(&mut self, estimated: Tokens) -> bool {
        if !self.can_start(estimated) {
            return false;
        }
        self.used_requests.0 += 1;
        self.used_tokens.0 = self.used_tokens.0.saturating_add(estimated.0);
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Schedule {
    /// Repeats every `every_secs` starting at `anchor`.
    Interval { every_secs: u64, anchor: u64 },
    /// Daily at `hour:minute` UTC; `hour` must be < 24 and `minute` < 60.
    UtcDaily { hour: u8, minute: u8 },
}

impl Schedule {
    pub fn interval(every_secs: u64, anchor: u64) -> Self {
        Schedule::Interval {
            every_secs,
            anchor,
        }
    }

    pub fn utc_daily(hour: u8, minute: u8) -> Self {
        Schedule::UtcDaily { hour, minute }
    }

    /// Latest scheduled slot at or before `now`, or `None` if not yet due.
    pub fn latest_slot_at_or_before(&self, now: u64) -> Option<u64> {
        match *self {
            Schedule::Interval {
                every_secs,
                anchor,
            } => {
                if every_secs == 0 || now < anchor {
                    None
                } else {
                    Some(anchor + ((now - anchor) / every_secs) * every_secs)
                }
            }
            Schedule::UtcDaily { hour, minute } => {
                if hour >= 24 || minute >= 60 {
                    return None;
                }
                let day = now / 86_400;
                let today = day * 86_400 + hour as u64 * 3_600 + minute as u64 * 60;
                if today <= now {
                    Some(today)
                } else if day == 0 {
                    None
                } else {
                    Some(today - 86_400)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    Probe,
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub kind: JobKind,
    pub schedule: Schedule,
    pub owner_enabled: bool,
    pub estimated_tokens: Tokens,
}

impl Job {
    /// Model-free probe; always enabled.
    pub fn probe(id: impl Into<String>, schedule: Schedule) -> Self {
        Self {
            id: id.into(),
            kind: JobKind::Probe,
            schedule,
            owner_enabled: true,
            estimated_tokens: Tokens(0),
        }
    }

    /// Owner-enabled model job; disabled until `.enabled()` is applied.
    pub fn model(
        id: impl Into<String>,
        schedule: Schedule,
        estimated_tokens: Tokens,
    ) -> Self {
        Self {
            id: id.into(),
            kind: JobKind::Model,
            schedule,
            owner_enabled: false,
            estimated_tokens,
        }
    }

    pub fn enabled(mut self) -> Self {
        self.owner_enabled = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueRun {
    pub run_id: String,
    pub job_id: String,
    pub kind: JobKind,
    pub scheduled_for: u64,
    pub missed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerState {
    pub last_scheduled: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueBatch {
    pub probes: Vec<DueRun>,
    pub model: Vec<DueRun>,
}

impl DueBatch {
    pub fn is_empty(&self) -> bool {
        self.probes.is_empty() && self.model.is_empty()
    }

    pub fn all(&self) -> Vec<&DueRun> {
        self.probes.iter().chain(self.model.iter()).collect()
    }
}

#[derive(Debug, Clone)]
pub struct Scheduler {
    jobs: Vec<Job>,
    state: SchedulerState,
    spend: SpendCap,
}

impl Scheduler {
    pub fn new(mut jobs: Vec<Job>, state: SchedulerState, spend: SpendCap) -> Self {
        jobs.sort_by(|a, b| a.id.cmp(&b.id));
        Self { jobs, state, spend }
    }

    pub fn state(&self) -> &SchedulerState {
        &self.state
    }

    pub fn into_state(self) -> SchedulerState {
        self.state
    }

    pub fn spend(&self) -> &SpendCap {
        &self.spend
    }

    pub fn spend_mut(&mut self) -> &mut SpendCap {
        &mut self.spend
    }

    pub fn tick(&mut self, clock: &dyn Clock) -> DueBatch {
        self.tick_at(clock.now_secs())
    }

    /// Advance to `now`, returning at most one run per job: probes first,
    /// then model jobs, each in stable job-ID order.
    pub fn tick_at(&mut self, now: u64) -> DueBatch {
        let mut probes = Vec::new();
        let mut model = Vec::new();
        for job in &self.jobs {
            let slot = match job.schedule.latest_slot_at_or_before(now) {
                Some(s) => s,
                None => continue,
            };
            if let Some(last) = self.state.last_scheduled.get(&job.id) {
                if *last >= slot {
                    continue;
                }
            }
            let allowed = match job.kind {
                JobKind::Probe => true,
                JobKind::Model => {
                    job.owner_enabled && self.spend.try_reserve(job.estimated_tokens)
                }
            };
            // Consume the slot even when skipped, so a reboot never replays
            // more than the latest missed slot and disabled jobs stay stale.
            self.state.last_scheduled.insert(job.id.clone(), slot);
            if !allowed {
                continue;
            }
            let run = DueRun {
                run_id: format!("{}@{}", job.id, slot),
                job_id: job.id.clone(),
                kind: job.kind,
                scheduled_for: slot,
                missed: slot < now,
            };
            match job.kind {
                JobKind::Probe => probes.push(run),
                JobKind::Model => model.push(run),
            }
        }
        DueBatch { probes, model }
    }
}
