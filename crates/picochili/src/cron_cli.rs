//! User-managed schedules (`/cron ...` and `picochili cron ...`).
//!
//! Schedules are stored in one bounded JSON file (`<data_dir>/user-schedules.json`,
//! mode 0600). The daemon reuses the existing single-queue scheduler: one
//! bounded timer loop, stable `user:<id>` job IDs and one process-wide turn
//! worker, so there is never one thread per schedule.
//!
//! Policy rules enforced here and by the scheduler:
//! * notification destinations are limited to the configured authorized owner
//!   chat (`telegram.chat_id`);
//! * schedules that request consequential external actions are not enabled
//!   until explicitly confirmed (`/cron confirm <id>`);
//! * scheduled and manual runs build a restricted configuration: no
//!   web/terminal/SSH/browser/MCP/orchestra/subagent tools, read-only
//!   workspace gate (`WriteGate::Denied`) and a per-run token budget;
//! * secret references stay private: only skill names are stored and no
//!   environment or secret value is ever persisted in the schedule file.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pico_gateway::{format_utc, Job, MissedPolicy, Schedule, TimeZone, Tokens};
use pico_store::fsutil::{atomic_write, ensure_dir_700};
use serde::{Deserialize, Serialize};

use crate::approvals::WriteGate;
use crate::config::Config;
use crate::paths::{now_unix, RuntimePaths};
use crate::run::{execute_turn_with, RunError};

/// Maximum stored user schedules.
pub const MAX_SCHEDULES: usize = 64;
/// Maximum size of the schedule store file accepted on load (128 KiB).
pub const MAX_SCHEDULE_FILE_BYTES: usize = 128 * 1024;
/// Maximum schedule id length.
pub const MAX_ID_BYTES: usize = 64;
/// Maximum prompt length in bytes.
pub const MAX_PROMPT_BYTES: usize = 4096;
/// Maximum stored skill references per schedule.
pub const MAX_SKILLS: usize = 8;
/// Maximum skill name length.
pub const MAX_SKILL_NAME_BYTES: usize = 128;
/// Per-run budget bounds (tokens).
pub const MIN_BUDGET_TOKENS: u64 = 16;
pub const MAX_BUDGET_TOKENS: u64 = 16_384;
/// Default per-run token budget.
pub const DEFAULT_BUDGET_TOKENS: u64 = 1024;
/// Maximum accepted interval in seconds (365 days).
pub const MAX_INTERVAL_SECS: u64 = 365 * 86_400;

static SCHEDULE_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Error returned by schedule operations.
#[derive(Debug)]
pub enum CronError {
    Invalid(String),
    Store(String),
    Turn(RunError),
}

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CronError::Invalid(message) => write!(f, "{message}"),
            CronError::Store(message) => write!(f, "{message}"),
            CronError::Turn(err) => write!(f, "{}: {}", err.kind, err.message),
        }
    }
}

/// One persisted user schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSchedule {
    pub id: String,
    pub prompt: String,
    pub schedule: Schedule,
    /// Independent session scope (`cron-<id>` by default).
    pub session: String,
    /// Stored skill references activated for scheduled runs.
    #[serde(default)]
    pub skills: Vec<String>,
    /// Authorized notification destination (must equal the owner chat).
    pub notify_chat_id: i64,
    pub enabled: bool,
    /// True when the schedule involves consequential external actions.
    #[serde(default)]
    pub external_actions: bool,
    /// Explicit owner confirmation for external actions.
    #[serde(default)]
    pub confirmed: bool,
    /// Per-run token budget applied to each scheduled execution.
    pub budget_tokens: u64,
    #[serde(default)]
    pub missed_policy: MissedPolicy,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub last_run_at: Option<u64>,
    #[serde(default)]
    pub last_status: Option<String>,
}

impl UserSchedule {
    /// Whether the daemon scheduler should dispatch this schedule.
    pub fn runnable(&self) -> bool {
        self.enabled && (!self.external_actions || self.confirmed)
    }

    /// Prompt passed to the model, including stored skill references.
    pub fn effective_prompt(&self) -> String {
        let mut prompt = self.prompt.trim().to_string();
        if !self.skills.is_empty() {
            prompt.push_str("\n[skills: ");
            prompt.push_str(&self.skills.join(", "));
            prompt.push(']');
        }
        prompt.push_str(
            "\n[read-only scheduled run: use read-only tools only; consequential actions require owner approval]",
        );
        crate::tasks_cli::bound_text(&prompt, MAX_PROMPT_BYTES)
    }
}

/// File-backed bounded schedule store.
#[derive(Debug, Clone)]
pub struct ScheduleStore {
    path: PathBuf,
    schedules: Vec<UserSchedule>,
}

fn validate_id(id: &str) -> Result<(), CronError> {
    if id.is_empty() || id.len() > MAX_ID_BYTES || id == "." || id == ".." {
        return Err(CronError::Invalid(format!("invalid schedule id: {id:?}")));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(CronError::Invalid(format!("invalid schedule id: {id:?}")));
    }
    Ok(())
}

fn validate_schedule(schedule: &UserSchedule, owner_chat_id: i64) -> Result<(), CronError> {
    validate_id(&schedule.id)?;
    if schedule.prompt.trim().is_empty() {
        return Err(CronError::Invalid(
            "schedule prompt must not be empty".to_string(),
        ));
    }
    if schedule.prompt.len() > MAX_PROMPT_BYTES {
        return Err(CronError::Invalid(format!(
            "schedule prompt exceeds {MAX_PROMPT_BYTES} bytes"
        )));
    }
    if schedule.session.is_empty() || schedule.session.len() > 128 {
        return Err(CronError::Invalid(
            "schedule session must be 1..=128 characters".to_string(),
        ));
    }
    if schedule.skills.len() > MAX_SKILLS {
        return Err(CronError::Invalid(format!(
            "schedule has too many skill references (max {MAX_SKILLS})"
        )));
    }
    for skill in &schedule.skills {
        if skill.trim().is_empty() || skill.len() > MAX_SKILL_NAME_BYTES {
            return Err(CronError::Invalid(format!(
                "invalid skill reference {skill:?}"
            )));
        }
    }
    if schedule.notify_chat_id != owner_chat_id {
        return Err(CronError::Invalid(format!(
            "notification destination {} is not the authorized owner chat {owner_chat_id}",
            schedule.notify_chat_id
        )));
    }
    if !(MIN_BUDGET_TOKENS..=MAX_BUDGET_TOKENS).contains(&schedule.budget_tokens) {
        return Err(CronError::Invalid(format!(
            "budget_tokens must be between {MIN_BUDGET_TOKENS} and {MAX_BUDGET_TOKENS}"
        )));
    }
    if schedule.updated_at < schedule.created_at {
        return Err(CronError::Invalid(
            "schedule timestamps are decreasing".to_string(),
        ));
    }
    if schedule.external_actions && !schedule.confirmed && schedule.enabled {
        return Err(CronError::Invalid(
            "external-action schedules require explicit confirmation before enabling".to_string(),
        ));
    }
    Ok(())
}

impl ScheduleStore {
    /// Open the schedule store at `path`, creating the directory if needed.
    /// A missing file is an empty store; oversized or corrupt files are errors.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, CronError> {
        let path = path.into();
        let schedules = match std::fs::read(&path) {
            Ok(bytes) => {
                if bytes.len() > MAX_SCHEDULE_FILE_BYTES {
                    return Err(CronError::Store(format!(
                        "schedule file exceeds {MAX_SCHEDULE_FILE_BYTES} bytes"
                    )));
                }
                let schedules: Vec<UserSchedule> = serde_json::from_slice(&bytes)
                    .map_err(|e| CronError::Store(format!("invalid schedule file: {e}")))?;
                if schedules.len() > MAX_SCHEDULES {
                    return Err(CronError::Store(format!(
                        "schedule file has too many entries (max {MAX_SCHEDULES})"
                    )));
                }
                schedules
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                return Err(CronError::Store(format!(
                    "cannot read schedule file: {err}"
                )))
            }
        };
        Ok(Self { path, schedules })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn schedules(&self) -> &[UserSchedule] {
        &self.schedules
    }

    fn save(&self) -> Result<(), CronError> {
        if let Some(parent) = self.path.parent() {
            ensure_dir_700(parent).map_err(|e| CronError::Store(e.to_string()))?;
        }
        let bytes = serde_json::to_vec_pretty(&self.schedules)
            .map_err(|e| CronError::Store(e.to_string()))?;
        if bytes.len() > MAX_SCHEDULE_FILE_BYTES {
            return Err(CronError::Store(format!(
                "schedule store would exceed {MAX_SCHEDULE_FILE_BYTES} bytes"
            )));
        }
        atomic_write(&self.path, &bytes).map_err(|e| CronError::Store(e.to_string()))
    }

    fn get_index(&self, id: &str) -> Result<usize, CronError> {
        validate_id(id)?;
        self.schedules
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| CronError::Invalid(format!("schedule {id:?} not found")))
    }

    fn new_id(&self) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        for _ in 0..16 {
            let seq = SCHEDULE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
            let id = format!("sched-{:x}-{:x}-{}", now.as_secs(), now.subsec_nanos(), seq);
            if !self.schedules.iter().any(|s| s.id == id) {
                return id;
            }
        }
        format!("sched-{}", now.as_secs())
    }

    /// Add a validated schedule and persist the store.
    pub fn add(&mut self, mut schedule: UserSchedule, owner_chat_id: i64) -> Result<(), CronError> {
        if schedule.id.trim().is_empty() {
            schedule.id = self.new_id();
        }
        validate_id(&schedule.id)?;
        if self.schedules.iter().any(|s| s.id == schedule.id) {
            return Err(CronError::Invalid(format!(
                "schedule {:?} already exists",
                schedule.id
            )));
        }
        if self.schedules.len() >= MAX_SCHEDULES {
            return Err(CronError::Invalid(format!(
                "schedule store is full: max {MAX_SCHEDULES} schedules"
            )));
        }
        validate_schedule(&schedule, owner_chat_id)?;
        self.schedules.push(schedule);
        self.schedules.sort_by(|a, b| a.id.cmp(&b.id));
        self.save()
    }

    /// Apply `f` to one schedule, validate and persist. Nothing is written if
    /// validation fails.
    pub fn update<F>(
        &mut self,
        id: &str,
        owner_chat_id: i64,
        f: F,
    ) -> Result<UserSchedule, CronError>
    where
        F: FnOnce(&mut UserSchedule),
    {
        let idx = self.get_index(id)?;
        let mut schedule = self.schedules[idx].clone();
        f(&mut schedule);
        schedule.id = id.to_string();
        validate_schedule(&schedule, owner_chat_id)?;
        self.schedules[idx] = schedule.clone();
        self.save()?;
        Ok(schedule)
    }

    pub fn remove(&mut self, id: &str) -> Result<(), CronError> {
        let idx = self.get_index(id)?;
        self.schedules.remove(idx);
        self.save()
    }

    pub fn get(&self, id: &str) -> Result<&UserSchedule, CronError> {
        let idx = self.get_index(id)?;
        Ok(&self.schedules[idx])
    }
}

/// Parse a `HH:MM` daily time.
pub fn parse_hhmm(text: &str) -> Result<(u8, u8), String> {
    let (h, m) = text
        .split_once(':')
        .ok_or_else(|| format!("invalid daily time {text:?}; expected HH:MM"))?;
    let hour: u8 = h
        .parse()
        .map_err(|_| format!("invalid daily time {text:?}; expected HH:MM"))?;
    let minute: u8 = m
        .parse()
        .map_err(|_| format!("invalid daily time {text:?}; expected HH:MM"))?;
    if hour >= 24 || minute >= 60 {
        return Err(format!("invalid daily time {text:?}; expected HH:MM"));
    }
    Ok((hour, minute))
}

/// Build a schedule from CLI/Telegram selector flags.
pub fn parse_schedule(
    every: Option<u64>,
    daily: Option<&str>,
    cron: Option<&str>,
    tz: Option<&str>,
) -> Result<Schedule, String> {
    let count =
        usize::from(every.is_some()) + usize::from(daily.is_some()) + usize::from(cron.is_some());
    if count != 1 {
        return Err(
            "specify exactly one of --every <seconds>, --daily HH:MM or --cron \"<5 fields>\""
                .to_string(),
        );
    }
    let tz = match tz {
        Some(text) => TimeZone::parse(text)?,
        None => TimeZone::Utc,
    };
    if let Some(every_secs) = every {
        if every_secs == 0 || every_secs > MAX_INTERVAL_SECS {
            return Err(format!(
                "interval must be between 1 and {MAX_INTERVAL_SECS} seconds"
            ));
        }
        return Ok(Schedule::interval(every_secs, 0));
    }
    if let Some(daily_text) = daily {
        let (hour, minute) = parse_hhmm(daily_text)?;
        return Schedule::daily_in(hour, minute, tz);
    }
    let cron_text = cron.unwrap_or_default();
    Schedule::cron(cron_text, tz)
}

/// Structured add request shared by CLI and Telegram parsing.
#[derive(Debug, Clone, Default)]
pub struct AddSpec {
    pub id: Option<String>,
    pub prompt: String,
    pub every: Option<u64>,
    pub daily: Option<String>,
    pub cron: Option<String>,
    pub tz: Option<String>,
    pub session: Option<String>,
    pub skills: Vec<String>,
    pub notify_chat_id: Option<i64>,
    pub budget_tokens: Option<u64>,
    pub missed: Option<MissedPolicy>,
    pub external: bool,
    pub confirm: bool,
    pub disabled: bool,
}

/// Structured update request.
#[derive(Debug, Clone, Default)]
pub struct UpdateSpec {
    pub prompt: Option<String>,
    pub every: Option<u64>,
    pub daily: Option<String>,
    pub cron: Option<String>,
    pub tz: Option<String>,
    pub session: Option<String>,
    pub skills: Option<Vec<String>>,
    pub notify_chat_id: Option<i64>,
    pub budget_tokens: Option<u64>,
    pub missed: Option<MissedPolicy>,
    pub external: Option<bool>,
    pub confirm: bool,
    pub disabled: Option<bool>,
}

/// Parse a `--missed` flag value.
pub fn parse_missed(text: &str) -> Result<MissedPolicy, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "catchup" | "catch-up" | "catchup-once" | "once" => Ok(MissedPolicy::CatchUpOnce),
        "skip" => Ok(MissedPolicy::Skip),
        other => Err(format!(
            "invalid --missed value {other:?}; use catchup or skip"
        )),
    }
}

/// Add a schedule from an [`AddSpec`].
pub fn add_from_spec(
    config: &Config,
    paths: &RuntimePaths,
    spec: &AddSpec,
) -> Result<Vec<String>, CronError> {
    let owner_chat = config.telegram.chat_id;
    let mut store = ScheduleStore::open(&paths.schedules_path)?;
    let schedule = parse_schedule(
        spec.every,
        spec.daily.as_deref(),
        spec.cron.as_deref(),
        spec.tz.as_deref(),
    )
    .map_err(CronError::Invalid)?;
    let prompt = spec.prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(CronError::Invalid(
            "schedule prompt must not be empty".to_string(),
        ));
    }
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(CronError::Invalid(format!(
            "schedule prompt exceeds {MAX_PROMPT_BYTES} bytes"
        )));
    }
    if spec.skills.len() > MAX_SKILLS {
        return Err(CronError::Invalid(format!(
            "schedule has too many skill references (max {MAX_SKILLS})"
        )));
    }
    let notify_chat_id = spec.notify_chat_id.unwrap_or(owner_chat);
    if notify_chat_id != owner_chat {
        return Err(CronError::Invalid(format!(
            "notification destination {notify_chat_id} is not the authorized owner chat {owner_chat}"
        )));
    }
    let budget_tokens = spec.budget_tokens.unwrap_or(DEFAULT_BUDGET_TOKENS);
    if !(MIN_BUDGET_TOKENS..=MAX_BUDGET_TOKENS).contains(&budget_tokens) {
        return Err(CronError::Invalid(format!(
            "budget_tokens must be between {MIN_BUDGET_TOKENS} and {MAX_BUDGET_TOKENS}"
        )));
    }
    let now = now_unix();
    let id = spec
        .id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| store.new_id());
    let external = spec.external;
    let confirmed = !external || spec.confirm;
    let enabled = if spec.disabled {
        false
    } else {
        !external || spec.confirm
    };
    let schedule = UserSchedule {
        id: id.clone(),
        prompt,
        session: spec
            .session
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("cron-{id}")),
        skills: spec.skills.clone(),
        notify_chat_id,
        enabled,
        external_actions: external,
        confirmed,
        budget_tokens,
        missed_policy: spec.missed.unwrap_or_default(),
        schedule,
        created_at: now,
        updated_at: now,
        last_run_at: None,
        last_status: None,
    };
    let next = next_line(&schedule, now);
    store.add(schedule, owner_chat)?;
    let state = if enabled {
        "enabled"
    } else if external && !confirmed {
        "paused (confirmation required)"
    } else {
        "paused"
    };
    Ok(vec![format!("added schedule {id} ({state})"), next])
}

fn schedule_summary(s: &UserSchedule, now: u64) -> String {
    let state = if s.runnable() {
        "enabled"
    } else if s.external_actions && !s.confirmed {
        "awaiting-confirmation"
    } else {
        "paused"
    };
    let next = match s.schedule.next_after(now) {
        Some(ts) => format_utc(ts),
        None => "never".to_string(),
    };
    bound_line(&format!(
        "{}\t{}\t{}\tnext={}\ttz={}\tsession={}\tskills={}\tnotify={}\tbudget={}\tmissed={}\tlast={}",
        s.id,
        state,
        s.schedule.describe(),
        next,
        s.schedule.timezone_label(),
        s.session,
        if s.skills.is_empty() {
            "-".to_string()
        } else {
            s.skills.join(",")
        },
        s.notify_chat_id,
        s.budget_tokens,
        match s.missed_policy {
            MissedPolicy::CatchUpOnce => "catchup",
            MissedPolicy::Skip => "skip",
        },
        s.last_status.as_deref().unwrap_or("-"),
    ))
}

fn next_line(s: &UserSchedule, now: u64) -> String {
    let next = match s.schedule.next_after(now) {
        Some(ts) => format_utc(ts),
        None => "never".to_string(),
    };
    format!(
        "next run: {next} (timezone {})",
        s.schedule.timezone_label()
    )
}

fn bound_line(text: &str) -> String {
    crate::tasks_cli::bound_text(text, 1024)
}

/// List schedules with next run and timezone.
pub fn list(_config: &Config, paths: &RuntimePaths) -> Result<Vec<String>, CronError> {
    let store = ScheduleStore::open(&paths.schedules_path)?;
    let now = now_unix();
    if store.schedules().is_empty() {
        return Ok(vec!["no schedules".to_string()]);
    }
    Ok(store
        .schedules()
        .iter()
        .map(|s| schedule_summary(s, now))
        .collect())
}

/// Show one schedule with next run and timezone.
pub fn show(_config: &Config, paths: &RuntimePaths, id: &str) -> Result<Vec<String>, CronError> {
    let store = ScheduleStore::open(&paths.schedules_path)?;
    let s = store.get(id)?;
    let now = now_unix();
    Ok(vec![
        schedule_summary(s, now),
        next_line(s, now),
        format!("prompt: {}", bound_line(&s.prompt)),
    ])
}

/// Update a schedule from an [`UpdateSpec`].
pub fn update_from_spec(
    config: &Config,
    paths: &RuntimePaths,
    id: &str,
    spec: &UpdateSpec,
) -> Result<Vec<String>, CronError> {
    let owner_chat = config.telegram.chat_id;
    let mut store = ScheduleStore::open(&paths.schedules_path)?;
    let existing = store.get(id)?.clone();
    let schedule_changing = spec.every.is_some() || spec.daily.is_some() || spec.cron.is_some();
    let tz_changing = spec.tz.is_some();
    if tz_changing && !schedule_changing {
        return Err(CronError::Invalid(
            "--tz requires --every, --daily or --cron".to_string(),
        ));
    }
    let new_schedule = if schedule_changing {
        Some(
            parse_schedule(
                spec.every,
                spec.daily.as_deref(),
                spec.cron.as_deref(),
                spec.tz.as_deref(),
            )
            .map_err(CronError::Invalid)?,
        )
    } else {
        None
    };
    let now = now_unix();
    let updated = store.update(id, owner_chat, |s| {
        if let Some(prompt) = &spec.prompt {
            s.prompt = prompt.trim().to_string();
        }
        if let Some(schedule) = new_schedule {
            s.schedule = schedule;
        }
        if let Some(session) = &spec.session {
            s.session = session.trim().to_string();
        }
        if let Some(skills) = &spec.skills {
            s.skills = skills.clone();
        }
        if let Some(notify) = spec.notify_chat_id {
            s.notify_chat_id = notify;
        }
        if let Some(budget) = spec.budget_tokens {
            s.budget_tokens = budget;
        }
        if let Some(missed) = spec.missed {
            s.missed_policy = missed;
        }
        if let Some(external) = spec.external {
            s.external_actions = external;
            if external {
                s.confirmed = spec.confirm;
                if !spec.confirm {
                    s.enabled = false;
                }
            } else if s.confirmed {
                s.confirmed = true;
            }
        } else if spec.confirm && s.external_actions {
            s.confirmed = true;
        }
        if let Some(disabled) = spec.disabled {
            if disabled {
                s.enabled = false;
            } else if !s.external_actions || s.confirmed {
                s.enabled = true;
            }
        }
        s.updated_at = now.max(s.created_at).max(existing.updated_at);
    })?;
    Ok(vec![
        format!("updated schedule {id}"),
        schedule_summary(&updated, now),
        next_line(&updated, now),
    ])
}

/// Pause a schedule (keeps state; scheduler consumes skipped slots).
pub fn pause(config: &Config, paths: &RuntimePaths, id: &str) -> Result<Vec<String>, CronError> {
    let mut store = ScheduleStore::open(&paths.schedules_path)?;
    let now = now_unix();
    let updated = store.update(id, config.telegram.chat_id, |s| {
        s.enabled = false;
        s.updated_at = now.max(s.created_at).max(s.updated_at);
    })?;
    Ok(vec![
        format!("paused schedule {id}"),
        schedule_summary(&updated, now),
    ])
}

/// Resume a schedule. External-action schedules must be confirmed first.
pub fn resume(config: &Config, paths: &RuntimePaths, id: &str) -> Result<Vec<String>, CronError> {
    let mut store = ScheduleStore::open(&paths.schedules_path)?;
    let existing = store.get(id)?.clone();
    if existing.external_actions && !existing.confirmed {
        return Err(CronError::Invalid(format!(
            "schedule {id:?} requires confirmation for consequential external actions; run confirm {id} first"
        )));
    }
    let now = now_unix();
    let updated = store.update(id, config.telegram.chat_id, |s| {
        s.enabled = true;
        s.updated_at = now.max(s.created_at).max(s.updated_at);
    })?;
    Ok(vec![
        format!("resumed schedule {id}"),
        schedule_summary(&updated, now),
    ])
}

/// Confirm an external-action schedule and enable it.
pub fn confirm(config: &Config, paths: &RuntimePaths, id: &str) -> Result<Vec<String>, CronError> {
    let mut store = ScheduleStore::open(&paths.schedules_path)?;
    let now = now_unix();
    let updated = store.update(id, config.telegram.chat_id, |s| {
        s.confirmed = true;
        if s.external_actions {
            s.enabled = true;
        }
        s.updated_at = now.max(s.created_at).max(s.updated_at);
    })?;
    Ok(vec![
        format!("confirmed schedule {id}"),
        schedule_summary(&updated, now),
    ])
}

/// Remove a schedule.
pub fn remove(_config: &Config, paths: &RuntimePaths, id: &str) -> Result<Vec<String>, CronError> {
    let mut store = ScheduleStore::open(&paths.schedules_path)?;
    store.remove(id)?;
    Ok(vec![format!("removed schedule {id}")])
}

/// Restricted configuration used by every scheduled/manual schedule run:
/// no web/terminal/SSH/browser/MCP/orchestra/subagent tools, no hooks, and a
/// tighter output budget derived from the schedule's per-run token budget.
pub fn scheduled_config(config: &Config, budget_tokens: u64) -> Config {
    let mut scoped = config.clone();
    scoped.tools.web.enabled = false;
    scoped.tools.terminal.enabled = false;
    scoped.tools.ssh.enabled = false;
    scoped.tools.browser.enabled = false;
    scoped.tools.orchestra.enabled = false;
    scoped.tools.subagent.enabled = false;
    scoped.mcp.servers.clear();
    scoped.hooks.hooks.clear();
    let budget = budget_tokens.clamp(MIN_BUDGET_TOKENS, MAX_BUDGET_TOKENS) as usize;
    scoped.provider.reserve_output_tokens = scoped
        .provider
        .reserve_output_tokens
        .min(budget)
        .max(MIN_BUDGET_TOKENS as usize);
    scoped
}

/// Manual `cron run <id>`: execute one bounded read-only scheduled turn now.
pub async fn run_once(
    config: &Config,
    paths: &RuntimePaths,
    id: &str,
) -> Result<Vec<String>, CronError> {
    let mut store = ScheduleStore::open(&paths.schedules_path)?;
    let schedule = store.get(id)?.clone();
    if schedule.external_actions && !schedule.confirmed {
        return Err(CronError::Invalid(format!(
            "schedule {id:?} requires confirmation for consequential external actions; run confirm {id} first"
        )));
    }
    let prompt = schedule.effective_prompt();
    let scoped = scheduled_config(config, schedule.budget_tokens);
    let now = now_unix();
    let result = execute_turn_with(
        &scoped,
        paths,
        Some(&schedule.session),
        &prompt,
        None,
        WriteGate::Denied,
    )
    .await;
    let (status, lines) = match result {
        Ok(report) => (
            "ok".to_string(),
            vec![
                format!("ran schedule {id}"),
                crate::tasks_cli::bound_text(&report.final_text, 4096),
            ],
        ),
        Err(err) => {
            let message =
                crate::tasks_cli::bound_text(&format!("{}: {}", err.kind, err.message), 512);
            let _ = store.update(id, config.telegram.chat_id, |s| {
                s.last_run_at = Some(now);
                s.last_status = Some(format!("error: {message}"));
                s.updated_at = now.max(s.created_at).max(s.updated_at);
            });
            return Err(CronError::Turn(err));
        }
    };
    let _ = store.update(id, config.telegram.chat_id, |s| {
        s.last_run_at = Some(now);
        s.last_status = Some(status.clone());
        s.updated_at = now.max(s.created_at).max(s.updated_at);
    });
    Ok(lines)
}

/// One validated manual-run launch descriptor built by the daemon handlers
/// so `/cron run <id>` goes through the same restricted worker path as timer
/// triggers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualRun {
    pub schedule_id: String,
    pub prompt: String,
    pub session: String,
    pub chat_id: i64,
    pub budget_tokens: u64,
}

/// Validate and build a manual-run descriptor from the stored schedule.
pub fn manual_run(config: &Config, paths: &RuntimePaths, id: &str) -> Result<ManualRun, CronError> {
    let store = ScheduleStore::open(&paths.schedules_path)?;
    let schedule = store.get(id)?.clone();
    if schedule.external_actions && !schedule.confirmed {
        return Err(CronError::Invalid(format!(
            "schedule {id:?} requires confirmation for consequential external actions; run confirm {id} first"
        )));
    }
    if schedule.notify_chat_id != config.telegram.chat_id {
        return Err(CronError::Invalid(
            "schedule notification destination is not the authorized owner chat".to_string(),
        ));
    }
    Ok(ManualRun {
        schedule_id: schedule.id.clone(),
        prompt: schedule.effective_prompt(),
        session: schedule.session.clone(),
        chat_id: schedule.notify_chat_id,
        budget_tokens: schedule.budget_tokens,
    })
}

/// Record the outcome of a scheduled/manual run on the stored schedule.
pub fn record_run_result(config: &Config, paths: &RuntimePaths, id: &str, ok: bool, detail: &str) {
    let now = now_unix();
    if let Ok(mut store) = ScheduleStore::open(&paths.schedules_path) {
        let _ = store.update(id, config.telegram.chat_id, |s| {
            s.last_run_at = Some(now);
            s.last_status = Some(if ok {
                "ok".to_string()
            } else {
                format!("error: {}", crate::tasks_cli::bound_text(detail, 256))
            });
            s.updated_at = now.max(s.created_at).max(s.updated_at);
        });
    }
}

/// Build scheduler jobs for all stored schedules (stable `user:<id>` job IDs).
pub fn jobs_for_schedules(schedules: &[UserSchedule]) -> Vec<Job> {
    schedules
        .iter()
        .map(|s| {
            let mut job = Job::model(
                format!("user:{}", s.id),
                s.schedule.clone(),
                Tokens(s.budget_tokens),
            )
            .with_missed_policy(s.missed_policy);
            if s.runnable() {
                job = job.enabled();
            }
            job
        })
        .collect()
}

/// Split a command argument string with single/double quotes (bounded).
pub fn split_args(input: &str) -> Result<Vec<String>, String> {
    const MAX_ARGS: usize = 128;
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for ch in input.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    started = true;
                } else if ch.is_whitespace() {
                    if started {
                        args.push(std::mem::take(&mut current));
                        started = false;
                        if args.len() > MAX_ARGS {
                            return Err("too many arguments".to_string());
                        }
                    }
                } else {
                    current.push(ch);
                    started = true;
                }
            }
        }
        if current.len() > MAX_PROMPT_BYTES {
            return Err("argument too long".to_string());
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".to_string());
    }
    if started {
        args.push(current);
    }
    Ok(args)
}

fn take_flag_value(args: &[String], idx: &mut usize) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| "missing flag value".to_string())
}

/// Parse and execute a `/cron ...` argument string (Telegram and tests).
pub fn execute_text(
    config: &Config,
    paths: &RuntimePaths,
    text: &str,
) -> Result<Vec<String>, CronError> {
    let args = split_args(text).map_err(CronError::Invalid)?;
    let Some(sub) = args.first().map(String::as_str) else {
        return Ok(vec![cron_usage().to_string()]);
    };
    let rest = &args[1..];
    match sub {
        "list" => list(config, paths),
        "show" => {
            let id = rest
                .first()
                .ok_or_else(|| CronError::Invalid("usage: /cron show <id>".to_string()))?;
            show(config, paths, id)
        }
        "add" => {
            let spec = parse_add_args(rest)?;
            add_from_spec(config, paths, &spec)
        }
        "update" => {
            let id = rest.first().ok_or_else(|| {
                CronError::Invalid("usage: /cron update <id> [flags]".to_string())
            })?;
            let spec = parse_update_args(&rest[1..])?;
            update_from_spec(config, paths, id, &spec)
        }
        "pause" => {
            let id = rest
                .first()
                .ok_or_else(|| CronError::Invalid("usage: /cron pause <id>".to_string()))?;
            pause(config, paths, id)
        }
        "resume" => {
            let id = rest
                .first()
                .ok_or_else(|| CronError::Invalid("usage: /cron resume <id>".to_string()))?;
            resume(config, paths, id)
        }
        "confirm" => {
            let id = rest
                .first()
                .ok_or_else(|| CronError::Invalid("usage: /cron confirm <id>".to_string()))?;
            confirm(config, paths, id)
        }
        "remove" | "rm" => {
            let id = rest
                .first()
                .ok_or_else(|| CronError::Invalid("usage: /cron remove <id>".to_string()))?;
            remove(config, paths, id)
        }
        "run" => {
            let id = rest
                .first()
                .ok_or_else(|| CronError::Invalid("usage: /cron run <id>".to_string()))?;
            Ok(vec![format!("manual run queued for {id}")])
        }
        "help" => Ok(vec![cron_usage().to_string()]),
        other => Err(CronError::Invalid(format!(
            "unknown /cron subcommand {other:?}; try /cron help"
        ))),
    }
}

fn cron_usage() -> &'static str {
    "cron commands: /cron list | add --prompt TEXT (--every S | --daily HH:MM | --cron \"M H DOM MO DOW\" [--tz TZ]) [--session ID] [--skill NAME] [--budget-tokens N] [--missed catchup|skip] [--external --confirm] [--disabled] | update <id> [flags] | pause <id> | resume <id> | confirm <id> | run <id> | remove <id>"
}

fn parse_add_args(args: &[String]) -> Result<AddSpec, CronError> {
    let mut spec = AddSpec::default();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "--id" => spec.id = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?),
            "--prompt" | "-p" => {
                spec.prompt = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?
            }
            "--every" => {
                let value = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?;
                spec.every = Some(
                    value
                        .parse()
                        .map_err(|_| CronError::Invalid(format!("invalid --every {value:?}")))?,
                );
            }
            "--daily" => {
                spec.daily = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--cron" => {
                spec.cron = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--tz" | "--timezone" => {
                spec.tz = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--session" => {
                spec.session = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--skill" => spec
                .skills
                .push(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?),
            "--notify-chat-id" => {
                let value = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?;
                spec.notify_chat_id = Some(value.parse().map_err(|_| {
                    CronError::Invalid(format!("invalid --notify-chat-id {value:?}"))
                })?);
            }
            "--budget-tokens" => {
                let value = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?;
                spec.budget_tokens = Some(value.parse().map_err(|_| {
                    CronError::Invalid(format!("invalid --budget-tokens {value:?}"))
                })?);
            }
            "--missed" => {
                let value = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?;
                spec.missed = Some(parse_missed(&value).map_err(CronError::Invalid)?);
            }
            "--external" => spec.external = true,
            "--confirm" => spec.confirm = true,
            "--disabled" => spec.disabled = true,
            other if !other.starts_with('-') && spec.prompt.is_empty() => {
                spec.prompt = other.to_string();
            }
            other => {
                return Err(CronError::Invalid(format!(
                    "unknown /cron add argument {other:?}"
                )))
            }
        }
        idx += 1;
    }
    Ok(spec)
}

fn parse_update_args(args: &[String]) -> Result<UpdateSpec, CronError> {
    let mut spec = UpdateSpec::default();
    let mut skills: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "--prompt" | "-p" => {
                spec.prompt = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--every" => {
                let value = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?;
                spec.every = Some(
                    value
                        .parse()
                        .map_err(|_| CronError::Invalid(format!("invalid --every {value:?}")))?,
                );
            }
            "--daily" => {
                spec.daily = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--cron" => {
                spec.cron = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--tz" | "--timezone" => {
                spec.tz = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--session" => {
                spec.session = Some(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?)
            }
            "--skill" => skills.push(take_flag_value(args, &mut idx).map_err(CronError::Invalid)?),
            "--notify-chat-id" => {
                let value = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?;
                spec.notify_chat_id = Some(value.parse().map_err(|_| {
                    CronError::Invalid(format!("invalid --notify-chat-id {value:?}"))
                })?);
            }
            "--budget-tokens" => {
                let value = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?;
                spec.budget_tokens = Some(value.parse().map_err(|_| {
                    CronError::Invalid(format!("invalid --budget-tokens {value:?}"))
                })?);
            }
            "--missed" => {
                let value = take_flag_value(args, &mut idx).map_err(CronError::Invalid)?;
                spec.missed = Some(parse_missed(&value).map_err(CronError::Invalid)?);
            }
            "--external" => spec.external = Some(true),
            "--no-external" => spec.external = Some(false),
            "--confirm" => spec.confirm = true,
            "--enable" => spec.disabled = Some(false),
            "--disabled" => spec.disabled = Some(true),
            other => {
                return Err(CronError::Invalid(format!(
                    "unknown /cron update argument {other:?}"
                )))
            }
        }
        idx += 1;
    }
    if !skills.is_empty() {
        spec.skills = Some(skills);
    }
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn test_config(root: &Path) -> Config {
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/token"
owner_id = 42
chat_id = 77
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[tools.web]
enabled = true
"#,
            root.join("data").display(),
            root.join("work").display()
        );
        Config::parse_str(&text).expect("config")
    }

    #[test]
    fn add_list_update_pause_resume_remove_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let added = execute_text(
            &config,
            &paths,
            "add --id daily --prompt \"check disk\" --every 60 --budget-tokens 100 --skill ops",
        )
        .unwrap();
        assert!(added[0].contains("added schedule daily"), "{added:?}");
        assert!(added[1].contains("next run:"), "{added:?}");
        assert!(added[1].contains("UTC"), "{added:?}");

        let listed = list(&config, &paths).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].contains("daily"));
        assert!(listed[0].contains("next="));
        assert!(listed[0].contains("tz=UTC"));
        assert!(listed[0].contains("skills=ops"));

        let updated = execute_text(
            &config,
            &paths,
            "update daily --cron \"0 9 * * 1-5\" --tz Europe/Paris --missed skip",
        )
        .unwrap();
        assert!(updated[0].contains("updated schedule daily"));
        assert!(updated[1].contains("Europe/Paris"), "{updated:?}");
        assert!(updated[1].contains("missed=skip"), "{updated:?}");

        pause(&config, &paths, "daily").unwrap();
        let store = ScheduleStore::open(&paths.schedules_path).unwrap();
        assert!(!store.get("daily").unwrap().enabled);
        resume(&config, &paths, "daily").unwrap();
        let store = ScheduleStore::open(&paths.schedules_path).unwrap();
        assert!(store.get("daily").unwrap().enabled);

        remove(&config, &paths, "daily").unwrap();
        assert!(list(&config, &paths).unwrap()[0].contains("no schedules"));
    }

    #[test]
    fn external_actions_require_confirmation_before_enable() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let added = execute_text(
            &config,
            &paths,
            "add --id deploy --prompt \"restart service\" --every 300 --external",
        )
        .unwrap();
        assert!(added[0].contains("confirmation required"), "{added:?}");
        let store = ScheduleStore::open(&paths.schedules_path).unwrap();
        let schedule = store.get("deploy").unwrap();
        assert!(!schedule.enabled);
        assert!(!schedule.confirmed);
        assert!(resume(&config, &paths, "deploy").is_err());
        // Approval cannot be bypassed by manual run.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(runtime
            .block_on(run_once(&config, &paths, "deploy"))
            .is_err());
        let confirmed = confirm(&config, &paths, "deploy").unwrap();
        assert!(confirmed[1].contains("enabled"), "{confirmed:?}");
        let store = ScheduleStore::open(&paths.schedules_path).unwrap();
        assert!(store.get("deploy").unwrap().runnable());
    }

    #[test]
    fn unauthorized_notify_destination_and_bad_inputs_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let paths = RuntimePaths::from_config(&config);
        let err = add_from_spec(
            &config,
            &paths,
            &AddSpec {
                prompt: "hello".to_string(),
                every: Some(60),
                notify_chat_id: Some(999),
                ..AddSpec::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("authorized owner chat"), "{err}");

        assert!(parse_schedule(Some(60), Some("09:00"), None, None).is_err());
        assert!(parse_schedule(None, None, None, None).is_err());
        assert!(parse_schedule(Some(0), None, None, None).is_err());
        assert!(parse_schedule(None, Some("25:00"), None, None).is_err());
        assert!(parse_schedule(None, None, Some("bad"), None).is_err());
        assert!(parse_schedule(None, Some("09:00"), None, Some("Mars/Base")).is_err());
        assert!(add_from_spec(
            &config,
            &paths,
            &AddSpec {
                prompt: "   ".to_string(),
                every: Some(60),
                ..AddSpec::default()
            },
        )
        .is_err());
        assert!(show(&config, &paths, "../escape").is_err());
    }

    #[test]
    fn scheduled_config_strips_consequential_tools_and_applies_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path());
        let scoped = scheduled_config(&config, 128);
        assert!(!scoped.tools.web.enabled);
        assert!(config.tools.web.enabled);
        assert_eq!(scoped.provider.reserve_output_tokens, 128);
        assert!(scoped.mcp.servers.is_empty());
        assert!(scoped.hooks.hooks.is_empty());
        // Prompt includes stored skill references and stays bounded.
        let schedule = UserSchedule {
            id: "s".to_string(),
            prompt: "do work".to_string(),
            schedule: Schedule::interval(60, 0),
            session: "cron-s".to_string(),
            skills: vec!["ops".to_string()],
            notify_chat_id: 77,
            enabled: true,
            external_actions: false,
            confirmed: true,
            budget_tokens: 128,
            missed_policy: MissedPolicy::CatchUpOnce,
            created_at: 1,
            updated_at: 1,
            last_run_at: None,
            last_status: None,
        };
        let prompt = schedule.effective_prompt();
        assert!(prompt.contains("[skills: ops]"), "{prompt}");
        assert!(prompt.contains("read-only"), "{prompt}");
    }

    #[test]
    fn jobs_for_schedules_respect_runnable_and_budget() {
        let base = UserSchedule {
            id: "a".to_string(),
            prompt: "p".to_string(),
            schedule: Schedule::interval(60, 0),
            session: "cron-a".to_string(),
            skills: Vec::new(),
            notify_chat_id: 77,
            enabled: true,
            external_actions: false,
            confirmed: true,
            budget_tokens: 256,
            missed_policy: MissedPolicy::Skip,
            created_at: 1,
            updated_at: 1,
            last_run_at: None,
            last_status: None,
        };
        let paused = UserSchedule {
            id: "b".to_string(),
            enabled: false,
            ..base.clone()
        };
        let jobs = jobs_for_schedules(&[base, paused]);
        assert_eq!(jobs.len(), 2);
        assert!(jobs[0].owner_enabled);
        assert_eq!(jobs[0].estimated_tokens, Tokens(256));
        assert_eq!(jobs[0].missed_policy, MissedPolicy::Skip);
        assert!(!jobs[1].owner_enabled);
        assert_eq!(jobs[0].id, "user:a");
    }

    #[test]
    fn split_args_handles_quotes_and_rejects_unterminated() {
        assert_eq!(
            split_args("add --prompt \"check disk\" --every 60").unwrap(),
            vec!["add", "--prompt", "check disk", "--every", "60"]
        );
        assert!(split_args("add --prompt \"open").is_err());
    }
}
