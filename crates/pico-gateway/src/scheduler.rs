//! Deterministic scheduler for interval, UTC-daily and cron-like jobs.
//!
//! Job and run IDs are stable (`job_id` and `job_id@scheduled_for`). On
//! reboot each job yields at most one missed run (or none with
//! [`MissedPolicy::Skip`]), anchored at the latest scheduled slot. Model-free
//! probes always run; model jobs require the owner to enable them and are
//! capped by request and token counters.
//!
//! Cron-like rules use five bounded fields (`minute hour day-of-month month
//! day-of-week`) with an explicit [`TimeZone`]. No timezone database or
//! external crate is required: UTC, fixed offsets and two built-in DST zones
//! (Europe/Paris, America/New_York) are supported. DST policy is explicit:
//! a local time that does not exist (spring forward) runs shifted forward by
//! the gap, and a local time that occurs twice (fall back) runs once at the
//! earlier instant.

use crate::clock::Clock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const SECS_PER_DAY: u64 = 86_400;
/// Maximum lookback/lookahead days when resolving a cron slot (covers Feb 29).
const CRON_SEARCH_DAYS: i64 = 366 * 4 + 2;
/// Bound on accepted cron expression length.
pub const MAX_CRON_EXPR_BYTES: usize = 128;

/// Civil date (year, month 1..=12, day 1..=31) for days since Unix epoch.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// Days since Unix epoch for a civil date.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Weekday with Sunday = 0 (1970-01-01 was a Thursday).
fn weekday_from_days(days: i64) -> u32 {
    (days + 4).rem_euclid(7) as u32
}

/// Day-of-month index (0-based) of the `nth` weekday in a month.
fn nth_weekday_of_month(year: i64, month: u32, weekday: u32, nth: u32) -> u32 {
    let first_days = days_from_civil(year, month, 1);
    let first_wd = weekday_from_days(first_days);
    let delta = (weekday + 7 - first_wd) % 7;
    1 + delta + 7 * (nth - 1)
}

/// Last day-of-month index of `weekday` in a month.
fn last_weekday_of_month(year: i64, month: u32, weekday: u32) -> u32 {
    let next_first = if month == 12 {
        days_from_civil(year + 1, 1, 1)
    } else {
        days_from_civil(year, month + 1, 1)
    };
    let last_days = next_first - 1;
    let last_wd = weekday_from_days(last_days);
    let back = (last_wd + 7 - weekday) % 7;
    let last_day = civil_from_days(last_days).2;
    last_day - back
}

/// Explicit timezone used by cron-like schedules.
///
/// DST rules are built in (no tzdata dependency): `Europe/Paris` uses the EU
/// rule (last Sunday of March 01:00 UTC to last Sunday of October 01:00 UTC,
/// +01:00 / +02:00) and `America/New_York` uses the US rule (second Sunday of
/// March 02:00 local to first Sunday of November 02:00 local, -05:00 / -04:00).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeZone {
    Utc,
    Fixed { offset_secs: i32 },
    EuropeParis,
    AmericaNewYork,
}

impl TimeZone {
    /// Parse `UTC`, a fixed offset (`+01:00`, `-05:30`, `UTC+02:00`) or one
    /// of the built-in DST zones.
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("timezone must not be empty".to_string());
        }
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "utc" | "z" | "gmt" => return Ok(TimeZone::Utc),
            "europe/paris" => return Ok(TimeZone::EuropeParis),
            "america/new_york" => return Ok(TimeZone::AmericaNewYork),
            _ => {}
        }
        let offset_part = trimmed
            .strip_prefix("UTC")
            .or_else(|| trimmed.strip_prefix("utc"))
            .unwrap_or(trimmed);
        if let Some(rest) = offset_part.strip_prefix('+') {
            return parse_hhmm(rest, 1).map(|offset_secs| TimeZone::Fixed { offset_secs });
        }
        if let Some(rest) = offset_part.strip_prefix('-') {
            return parse_hhmm(rest, -1).map(|offset_secs| TimeZone::Fixed { offset_secs });
        }
        Err(format!(
            "unsupported timezone {text:?}; use UTC, +HH:MM, Europe/Paris or America/New_York"
        ))
    }

    /// Human-readable label persisted and shown by `/cron list`.
    pub fn label(&self) -> String {
        match self {
            TimeZone::Utc => "UTC".to_string(),
            TimeZone::Fixed { offset_secs } => {
                let sign = if *offset_secs < 0 { '-' } else { '+' };
                let abs = offset_secs.unsigned_abs();
                format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
            }
            TimeZone::EuropeParis => "Europe/Paris".to_string(),
            TimeZone::AmericaNewYork => "America/New_York".to_string(),
        }
    }

    fn offsets(&self) -> (i64, i64) {
        match self {
            TimeZone::Utc => (0, 0),
            TimeZone::Fixed { offset_secs } => (*offset_secs as i64, *offset_secs as i64),
            TimeZone::EuropeParis => (3_600, 7_200),
            TimeZone::AmericaNewYork => (-5 * 3_600, -4 * 3_600),
        }
    }

    /// UTC offset in seconds that applies at the given Unix instant.
    pub fn offset_at(&self, utc_secs: u64) -> i64 {
        match self {
            TimeZone::Utc | TimeZone::Fixed { .. } => self.offsets().0,
            TimeZone::EuropeParis => {
                let year = civil_from_days((utc_secs / SECS_PER_DAY) as i64).0;
                let start_day = days_from_civil(year, 3, last_weekday_of_month(year, 3, 0));
                let end_day = days_from_civil(year, 10, last_weekday_of_month(year, 10, 0));
                let start = start_day as u64 * SECS_PER_DAY + 3_600;
                let end = end_day as u64 * SECS_PER_DAY + 3_600;
                if utc_secs >= start && utc_secs < end {
                    7_200
                } else {
                    3_600
                }
            }
            TimeZone::AmericaNewYork => {
                let year = civil_from_days((utc_secs / SECS_PER_DAY) as i64).0;
                let start_day = days_from_civil(year, 3, nth_weekday_of_month(year, 3, 0, 2));
                let end_day = days_from_civil(year, 11, nth_weekday_of_month(year, 11, 0, 1));
                // 02:00 EST = 07:00 UTC; 02:00 EDT = 06:00 UTC.
                let start = start_day as u64 * SECS_PER_DAY + 7 * 3_600;
                let end = end_day as u64 * SECS_PER_DAY + 6 * 3_600;
                if utc_secs >= start && utc_secs < end {
                    -4 * 3_600
                } else {
                    -5 * 3_600
                }
            }
        }
    }

    /// Convert a local wall-clock timestamp (seconds since epoch as if UTC)
    /// into a real Unix instant, applying the documented DST policy.
    pub fn local_to_utc(&self, local_secs: i64) -> u64 {
        match self {
            TimeZone::Utc | TimeZone::Fixed { .. } => {
                (local_secs - self.offset_at(0)).max(0) as u64
            }
            TimeZone::EuropeParis | TimeZone::AmericaNewYork => {
                let (std, dst) = self.offsets();
                let cand_std = local_secs - std;
                let cand_dst = local_secs - dst;
                let valid_std = cand_std >= 0 && self.offset_at(cand_std as u64) == std;
                let valid_dst = cand_dst >= 0 && self.offset_at(cand_dst as u64) == dst;
                let chosen = match (valid_std, valid_dst) {
                    (true, true) => cand_std.min(cand_dst),
                    (true, false) => cand_std,
                    (false, true) => cand_dst,
                    // Spring-forward gap: shift forward by the gap length.
                    (false, false) => cand_std.max(cand_dst),
                };
                chosen.max(0) as u64
            }
        }
    }

    /// Convert a Unix instant into a local wall-clock timestamp.
    pub fn utc_to_local(&self, utc_secs: u64) -> i64 {
        utc_secs as i64 + self.offset_at(utc_secs)
    }
}

fn parse_hhmm(text: &str, sign: i32) -> Result<i32, String> {
    let (hours, minutes) = text
        .split_once(':')
        .ok_or_else(|| format!("invalid timezone offset {text:?}; expected HH:MM"))?;
    let hours: i32 = hours
        .parse()
        .map_err(|_| format!("invalid timezone offset {text:?}"))?;
    let minutes: i32 = minutes
        .parse()
        .map_err(|_| format!("invalid timezone offset {text:?}"))?;
    if !(0..=14).contains(&hours) || !(0..=59).contains(&minutes) {
        return Err(format!("invalid timezone offset {text:?}"));
    }
    Ok(sign * (hours * 3_600 + minutes * 60))
}

/// Parsed five-field cron expression (minute hour day-of-month month dow).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronExpr {
    raw: String,
    minute: u64,
    hour: u64,
    dom: u64,
    month: u64,
    dow: u64,
}

impl PartialEq for CronExpr {
    fn eq(&self, other: &Self) -> bool {
        self.minute == other.minute
            && self.hour == other.hour
            && self.dom == other.dom
            && self.month == other.month
            && self.dow == other.dow
    }
}

impl Eq for CronExpr {}

fn parse_cron_field(
    spec: &str,
    min: u32,
    max: u32,
    map_seven_to_zero: bool,
) -> Result<u64, String> {
    if spec.is_empty() {
        return Err("cron field must not be empty".to_string());
    }
    let mut mask = 0u64;
    for part in spec.split(',') {
        if part.is_empty() {
            return Err(format!("empty cron list item in {spec:?}"));
        }
        let (range_part, step) = match part.split_once('/') {
            Some((range, step_text)) => {
                let step: u32 = step_text
                    .parse()
                    .map_err(|_| format!("invalid cron step {step_text:?}"))?;
                if step == 0 {
                    return Err("cron step must be at least 1".to_string());
                }
                (range, step)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let a: u32 = a
                .parse()
                .map_err(|_| format!("invalid cron range {range_part:?}"))?;
            let b: u32 = b
                .parse()
                .map_err(|_| format!("invalid cron range {range_part:?}"))?;
            if a > b || a < min || b > max {
                return Err(format!(
                    "cron range {range_part:?} out of bounds {min}..={max}"
                ));
            }
            (a, b)
        } else {
            let value: u32 = range_part
                .parse()
                .map_err(|_| format!("invalid cron value {range_part:?}"))?;
            if value < min || value > max {
                return Err(format!("cron value {value} out of bounds {min}..={max}"));
            }
            if step > 1 {
                return Err("cron step requires a range or `*`".to_string());
            }
            (value, value)
        };
        let mut value = start;
        while value <= end {
            let mapped = if map_seven_to_zero && value == 7 {
                0
            } else {
                value
            };
            mask |= 1u64 << mapped;
            value += step;
        }
    }
    if mask == 0 {
        return Err(format!("cron field {spec:?} matches nothing"));
    }
    Ok(mask)
}

impl CronExpr {
    /// Parse a bounded five-field cron expression.
    pub fn parse(expr: &str) -> Result<Self, String> {
        if expr.len() > MAX_CRON_EXPR_BYTES {
            return Err(format!(
                "cron expression exceeds {MAX_CRON_EXPR_BYTES} bytes"
            ));
        }
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "cron expression must have 5 fields (minute hour dom month dow), got {}",
                fields.len()
            ));
        }
        Ok(Self {
            raw: fields.join(" "),
            minute: parse_cron_field(fields[0], 0, 59, false)
                .map_err(|e| format!("minute: {e}"))?,
            hour: parse_cron_field(fields[1], 0, 23, false).map_err(|e| format!("hour: {e}"))?,
            dom: parse_cron_field(fields[2], 1, 31, false)
                .map_err(|e| format!("day-of-month: {e}"))?,
            month: parse_cron_field(fields[3], 1, 12, false).map_err(|e| format!("month: {e}"))?,
            dow: parse_cron_field(fields[4], 0, 7, true)
                .map_err(|e| format!("day-of-week: {e}"))?,
        })
    }

    /// Normalized five-field expression text.
    pub fn expression(&self) -> &str {
        &self.raw
    }

    fn matches_day(&self, days: i64) -> bool {
        let (year, month, day) = civil_from_days(days);
        let _ = year;
        if self.month & (1u64 << month) == 0 {
            return false;
        }
        let dow = weekday_from_days(days);
        let dom_restricted = self.dom != ((1u64 << 32) - 1) & !1u64;
        let dow_restricted = self.dow != 0x7f;
        let dom_match = self.dom & (1u64 << day) != 0;
        let dow_match = self.dow & (1u64 << dow) != 0;
        match (dom_restricted, dow_restricted) {
            (true, false) => dom_match,
            (false, true) => dow_match,
            (true, true) => dom_match || dow_match,
            (false, false) => true,
        }
    }

    /// Latest matching instant at or before `now`, or `None` when never due.
    pub fn latest_slot_at_or_before(&self, now: u64, tz: TimeZone) -> Option<u64> {
        let local_now = tz.utc_to_local(now);
        let today = local_now.div_euclid(SECS_PER_DAY as i64);
        for back in 0..CRON_SEARCH_DAYS {
            let day = today - back;
            if !self.matches_day(day) {
                continue;
            }
            let day_start = day * SECS_PER_DAY as i64;
            let max_local = if back == 0 {
                local_now
            } else {
                day_start + SECS_PER_DAY as i64 - 1
            };
            for hour in (0..24u32).rev() {
                if self.hour & (1u64 << hour) == 0 {
                    continue;
                }
                for minute in (0..60u32).rev() {
                    if self.minute & (1u64 << minute) == 0 {
                        continue;
                    }
                    let local = day_start + hour as i64 * 3_600 + minute as i64 * 60;
                    if local > max_local {
                        continue;
                    }
                    let utc = tz.local_to_utc(local);
                    if utc <= now {
                        return Some(utc);
                    }
                }
            }
        }
        None
    }

    /// Earliest matching instant strictly after `after`.
    pub fn next_after(&self, after: u64, tz: TimeZone) -> Option<u64> {
        let local_after = tz.utc_to_local(after);
        let today = local_after.div_euclid(SECS_PER_DAY as i64);
        for ahead in 0..CRON_SEARCH_DAYS {
            let day = today + ahead;
            if !self.matches_day(day) {
                continue;
            }
            let day_start = day * SECS_PER_DAY as i64;
            let mut best: Option<u64> = None;
            for hour in 0..24u32 {
                if self.hour & (1u64 << hour) == 0 {
                    continue;
                }
                for minute in 0..60u32 {
                    if self.minute & (1u64 << minute) == 0 {
                        continue;
                    }
                    let local = day_start + hour as i64 * 3_600 + minute as i64 * 60;
                    let utc = tz.local_to_utc(local);
                    if utc > after && best.is_none_or(|b| utc < b) {
                        best = Some(utc);
                    }
                }
            }
            if best.is_some() {
                return best;
            }
        }
        None
    }
}

/// Missed-run/catch-up policy for a job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MissedPolicy {
    /// Run the latest missed slot once after downtime (bounded).
    #[default]
    CatchUpOnce,
    /// Skip slots whose scheduled time is already in the past.
    Skip,
}

/// Format a Unix timestamp as `YYYY-MM-DD HH:MM UTC`.
pub fn format_utc(secs: u64) -> String {
    let days = (secs / SECS_PER_DAY) as i64;
    let rem = secs % SECS_PER_DAY;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rem / 3_600,
        (rem % 3_600) / 60
    )
}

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
    /// Five-field cron-like rule evaluated in an explicit timezone with the
    /// documented DST policy.
    Cron { expr: CronExpr, tz: TimeZone },
}

impl Schedule {
    pub fn interval(every_secs: u64, anchor: u64) -> Self {
        Schedule::Interval { every_secs, anchor }
    }

    pub fn utc_daily(hour: u8, minute: u8) -> Self {
        Schedule::UtcDaily { hour, minute }
    }

    /// Parse a cron-like expression with an explicit timezone.
    pub fn cron(expr: &str, tz: TimeZone) -> Result<Self, String> {
        Ok(Schedule::Cron {
            expr: CronExpr::parse(expr)?,
            tz,
        })
    }

    /// Daily schedule in an arbitrary explicit timezone (compiled to cron).
    pub fn daily_in(hour: u8, minute: u8, tz: TimeZone) -> Result<Self, String> {
        if hour >= 24 || minute >= 60 {
            return Err("daily time must be HH:MM with hour < 24 and minute < 60".to_string());
        }
        match tz {
            TimeZone::Utc => Ok(Schedule::UtcDaily { hour, minute }),
            other => Self::cron(&format!("{minute} {hour} * * *"), other),
        }
    }

    /// Latest scheduled slot at or before `now`, or `None` if not yet due.
    pub fn latest_slot_at_or_before(&self, now: u64) -> Option<u64> {
        match self {
            Schedule::Interval { every_secs, anchor } => {
                if *every_secs == 0 || now < *anchor {
                    None
                } else {
                    Some(*anchor + ((now - *anchor) / *every_secs) * *every_secs)
                }
            }
            Schedule::UtcDaily { hour, minute } => {
                if *hour >= 24 || *minute >= 60 {
                    return None;
                }
                let day = now / 86_400;
                let today = day * 86_400 + *hour as u64 * 3_600 + *minute as u64 * 60;
                if today <= now {
                    Some(today)
                } else if day == 0 {
                    None
                } else {
                    Some(today - 86_400)
                }
            }
            Schedule::Cron { expr, tz } => expr.latest_slot_at_or_before(now, *tz),
        }
    }

    /// Earliest scheduled instant strictly after `after`.
    pub fn next_after(&self, after: u64) -> Option<u64> {
        match self {
            Schedule::Interval { every_secs, anchor } => {
                if *every_secs == 0 {
                    return None;
                }
                if after < *anchor {
                    Some(*anchor)
                } else {
                    let elapsed = after - *anchor;
                    Some(*anchor + (elapsed / *every_secs + 1) * *every_secs)
                }
            }
            Schedule::UtcDaily { hour, minute } => {
                if *hour >= 24 || *minute >= 60 {
                    return None;
                }
                let day = after / 86_400;
                let today = day * 86_400 + *hour as u64 * 3_600 + *minute as u64 * 60;
                if today > after {
                    Some(today)
                } else {
                    Some(today + 86_400)
                }
            }
            Schedule::Cron { expr, tz } => expr.next_after(after, *tz),
        }
    }

    /// Timezone label shown by schedule listings.
    pub fn timezone_label(&self) -> String {
        match self {
            Schedule::Interval { .. } => "UTC".to_string(),
            Schedule::UtcDaily { .. } => "UTC".to_string(),
            Schedule::Cron { tz, .. } => tz.label(),
        }
    }

    /// Bounded human-readable description including the timezone.
    pub fn describe(&self) -> String {
        match self {
            Schedule::Interval { every_secs, .. } => {
                format!("every {every_secs}s ({})", self.timezone_label())
            }
            Schedule::UtcDaily { hour, minute } => {
                format!("daily {hour:02}:{minute:02} (UTC)")
            }
            Schedule::Cron { expr, tz } => {
                format!("cron \"{}\" ({})", expr.expression(), tz.label())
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
    #[serde(default)]
    pub missed_policy: MissedPolicy,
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
            missed_policy: MissedPolicy::CatchUpOnce,
        }
    }

    /// Owner-enabled model job; disabled until `.enabled()` is applied.
    pub fn model(id: impl Into<String>, schedule: Schedule, estimated_tokens: Tokens) -> Self {
        Self {
            id: id.into(),
            kind: JobKind::Model,
            schedule,
            owner_enabled: false,
            estimated_tokens,
            missed_policy: MissedPolicy::CatchUpOnce,
        }
    }

    pub fn enabled(mut self) -> Self {
        self.owner_enabled = true;
        self
    }

    pub fn with_missed_policy(mut self, policy: MissedPolicy) -> Self {
        self.missed_policy = policy;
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

    /// Forget persisted slot state for one job (used when a user schedule is
    /// edited so the new rule takes effect immediately).
    pub fn clear_job_state(&mut self, job_id: &str) {
        self.state.last_scheduled.remove(job_id);
    }

    /// Replace the job list while preserving slot state and spend counters.
    pub fn set_jobs(&mut self, mut jobs: Vec<Job>) {
        jobs.sort_by(|a, b| a.id.cmp(&b.id));
        let ids: std::collections::BTreeSet<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        self.state
            .last_scheduled
            .retain(|job_id, _| ids.contains(job_id.as_str()));
        self.jobs = jobs;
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
            // Consume the slot even when skipped, so a reboot never replays
            // more than the latest missed slot and disabled jobs stay stale.
            if slot < now && job.missed_policy == MissedPolicy::Skip {
                self.state.last_scheduled.insert(job.id.clone(), slot);
                continue;
            }
            let allowed = match job.kind {
                JobKind::Probe => true,
                JobKind::Model => job.owner_enabled && self.spend.try_reserve(job.estimated_tokens),
            };
            // Consume the slot even when skipped, so disabled jobs stay stale.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timezone_parse_and_labels() {
        assert_eq!(TimeZone::parse("UTC").unwrap(), TimeZone::Utc);
        assert_eq!(
            TimeZone::parse("+01:30").unwrap(),
            TimeZone::Fixed { offset_secs: 5_400 }
        );
        assert_eq!(
            TimeZone::parse("-05:00").unwrap(),
            TimeZone::Fixed {
                offset_secs: -18_000
            }
        );
        assert_eq!(
            TimeZone::parse("europe/paris").unwrap(),
            TimeZone::EuropeParis
        );
        assert_eq!(
            TimeZone::parse("America/New_York").unwrap(),
            TimeZone::AmericaNewYork
        );
        assert_eq!(TimeZone::EuropeParis.label(), "Europe/Paris");
        assert_eq!(
            TimeZone::Fixed {
                offset_secs: -18_000
            }
            .label(),
            "-05:00"
        );
        assert!(TimeZone::parse("Mars/Olympus").is_err());
        assert!(TimeZone::parse("").is_err());
        assert!(TimeZone::parse("+25:00").is_err());
    }

    #[test]
    fn cron_expression_parses_and_rejects_invalid() {
        let expr = CronExpr::parse("*/15 9-17 * * 1-5").unwrap();
        assert_eq!(expr.expression(), "*/15 9-17 * * 1-5");
        assert!(CronExpr::parse("* * * *").is_err());
        assert!(CronExpr::parse("60 * * * *").is_err());
        assert!(CronExpr::parse("* 24 * * *").is_err());
        assert!(CronExpr::parse("* * 0 * *").is_err());
        assert!(CronExpr::parse("*/0 * * * *").is_err());
        assert!(CronExpr::parse(&"* ".repeat(80)).is_err());
        // Sunday can be written as 7.
        let sunday = CronExpr::parse("0 9 * * 7").unwrap();
        assert_eq!(sunday, CronExpr::parse("0 9 * * 0").unwrap());
    }

    #[test]
    fn dst_spring_forward_shifts_nonexistent_time() {
        // 2026-03-29: Europe/Paris jumps 02:00 -> 03:00 at 01:00 UTC.
        let tz = TimeZone::EuropeParis;
        let schedule = Schedule::cron("30 2 * * *", tz).unwrap();
        let after = 1_774_699_200; // 2026-03-28 12:00 UTC
        let next = schedule.next_after(after).unwrap();
        // 02:30 local does not exist; shifted forward to 03:30 CEST = 01:30 UTC.
        assert_eq!(next, 1_774_747_800);
        assert_eq!(format_utc(next), "2026-03-29 01:30 UTC");
        assert_eq!(schedule.latest_slot_at_or_before(next + 600), Some(next));
    }

    #[test]
    fn dst_fall_back_runs_once_at_earliest_and_no_duplicate() {
        // 2026-10-25: Europe/Paris repeats 02:00-03:00 local.
        let schedule = Schedule::cron("30 2 * * *", TimeZone::EuropeParis).unwrap();
        let first = 1_792_888_200; // 00:30 UTC = first 02:30 CEST
        let second = 1_792_891_800; // 01:30 UTC = second 02:30 CET
        assert_eq!(schedule.next_after(1_792_843_200), Some(first));
        let jobs = vec![Job::model("daily", schedule, Tokens(1)).enabled()];
        let mut s = Scheduler::new(jobs, SchedulerState::default(), SpendCap::new(10, 100));
        let b1 = s.tick_at(first);
        assert_eq!(b1.model.len(), 1);
        assert_eq!(b1.model[0].scheduled_for, first);
        assert!(!b1.model[0].missed);
        // Tick at the second occurrence of the same local wall time: duplicate
        // slot is suppressed.
        assert!(s.tick_at(second).is_empty());
        // The next local-day occurrence still fires (UTC offset changed).
        let next_day = first + 86_400 + 3_600;
        let b2 = s.tick_at(next_day);
        assert_eq!(b2.model.len(), 1);
        assert_eq!(b2.model[0].scheduled_for, next_day);
    }

    #[test]
    fn dst_daily_time_follows_utc_offset_change() {
        let schedule = Schedule::cron("0 9 * * *", TimeZone::EuropeParis).unwrap();
        let after = 1_774_699_200; // 2026-03-28 12:00 UTC
        let before_change = schedule.next_after(after - 86_400).unwrap();
        // 2026-03-28 09:00 CET = 08:00 UTC.
        assert_eq!(before_change, 1_774_684_800);
        // After the transition, 09:00 CEST = 07:00 UTC.
        let after_change = schedule.next_after(after).unwrap();
        assert_eq!(after_change, 1_774_767_600);
        assert_eq!(format_utc(after_change), "2026-03-29 07:00 UTC");
    }

    #[test]
    fn america_new_york_dst_boundaries() {
        let tz = TimeZone::AmericaNewYork;
        // 2026-03-08 07:00 UTC transition to EDT.
        assert_eq!(tz.offset_at(1_772_953_199), -5 * 3_600);
        assert_eq!(tz.offset_at(1_772_953_200), -4 * 3_600);
        // 2026-11-01 06:00 UTC transition back to EST.
        assert_eq!(tz.offset_at(1_793_512_799), -4 * 3_600);
        assert_eq!(tz.offset_at(1_793_512_800), -5 * 3_600);
        let schedule = Schedule::cron("0 12 * * *", tz).unwrap();
        // 2026-03-08 12:00 EDT = 16:00 UTC.
        let next = schedule.next_after(1_772_928_000).unwrap();
        assert_eq!(next, 1_772_953_200 + 9 * 3_600);
    }

    #[test]
    fn missed_policy_catchup_once_and_skip() {
        let catchup = vec![Job::probe("p", Schedule::interval(60, 0))];
        let mut s = Scheduler::new(catchup, SchedulerState::default(), SpendCap::new(1, 1));
        let b = s.tick_at(10_000);
        assert_eq!(b.probes.len(), 1);
        assert!(b.probes[0].missed);

        let skip =
            vec![Job::probe("p", Schedule::interval(60, 0)).with_missed_policy(MissedPolicy::Skip)];
        let mut s = Scheduler::new(skip, SchedulerState::default(), SpendCap::new(1, 1));
        assert!(s.tick_at(10_000).is_empty());
        // The skipped slot is consumed; the exact next slot still runs.
        let next = s.tick_at(10_020);
        assert_eq!(next.probes.len(), 1);
        assert!(!next.probes[0].missed);
    }

    #[test]
    fn duplicate_cron_triggers_are_suppressed_and_restart_preserves_state() {
        let schedule = Schedule::cron("0 * * * *", TimeZone::Utc).unwrap();
        let jobs = vec![Job::probe("hourly", schedule.clone())];
        let mut s = Scheduler::new(jobs.clone(), SchedulerState::default(), SpendCap::new(1, 1));
        let slot = 3_600;
        let b = s.tick_at(slot);
        assert_eq!(b.probes.len(), 1);
        assert_eq!(b.probes[0].run_id, "hourly@3600");
        // Repeated ticks within the same minute never duplicate the trigger.
        assert!(s.tick_at(slot + 1).is_empty());
        assert!(s.tick_at(slot + 59).is_empty());
        let state: SchedulerState =
            serde_json::from_str(&serde_json::to_string(s.state()).unwrap()).unwrap();
        let mut restarted = Scheduler::new(jobs, state, SpendCap::new(1, 1));
        assert!(restarted.tick_at(slot + 120).is_empty());
        assert_eq!(restarted.tick_at(slot + 3_600).probes.len(), 1);
    }

    #[test]
    fn next_after_for_interval_and_daily() {
        let interval = Schedule::interval(60, 0);
        assert_eq!(interval.next_after(0), Some(60));
        assert_eq!(interval.next_after(59), Some(60));
        assert_eq!(interval.next_after(60), Some(120));
        let daily = Schedule::utc_daily(2, 30);
        assert_eq!(daily.next_after(0), Some(9_000));
        assert_eq!(daily.next_after(9_000), Some(86_400 + 9_000));
        assert_eq!(Schedule::daily_in(2, 30, TimeZone::Utc).unwrap(), daily);
    }
}
