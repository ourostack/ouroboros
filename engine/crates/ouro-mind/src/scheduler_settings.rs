//! `agent.json`'s `scheduler` block: the owner's quiet hours, and how long a conversation stays
//! quiet before it is reflected on. The background scheduler in `ouro-daemon` keeps both.
//!
//! ```json
//! "scheduler": {
//!   "quietHours": { "startHour": 22, "endHour": 7, "utcOffsetMinutes": -480 },
//!   "autoReflectIdleMinutes": 15
//! }
//! ```
//!
//! Each key may also be written in snake_case (`quiet_hours`, `start_hour`, `end_hour`,
//! `utc_offset_minutes`, `auto_reflect_idle_minutes`); where both spellings are set, the camelCase
//! one is used. `quietHours` also takes `"enabled": false`, which turns the hours off and keeps
//! them written down. Each setting is off unless the block sets it, so a bundle without the block
//! runs as before. A setting the block gets wrong stays off, with a `scheduler_settings_invalid`
//! warning that says why and how to fix it.

use crate::diagnostics::{Diagnostic, RepairActor, Severity, codes};
use serde_json::{Map, Value};

const MS_PER_MINUTE: u64 = 60_000;
const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;

/// The most minutes `autoReflectIdleMinutes` takes: a week. A larger number is more likely
/// meant in another unit than a wish to wait that long.
pub const MAX_AUTO_REFLECT_IDLE_MINUTES: u64 = 7 * 24 * 60;

const QUIET_HOURS_KEYS: [&str; 2] = ["quietHours", "quiet_hours"];
const IDLE_KEYS: [&str; 2] = ["autoReflectIdleMinutes", "auto_reflect_idle_minutes"];
const START_KEYS: [&str; 2] = ["startHour", "start_hour"];
const END_KEYS: [&str; 2] = ["endHour", "end_hour"];
const OFFSET_KEYS: [&str; 2] = ["utcOffsetMinutes", "utc_offset_minutes"];
const ENABLED_KEY: &str = "enabled";

/// The owner's quiet hours: a daily stretch of local time, from `start_hour` until `end_hour`,
/// during which the background scheduler holds a due task that can wait until it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietHours {
    start_hour: u8,
    end_hour: u8,
    utc_offset_minutes: i32,
}

impl QuietHours {
    /// Quiet from `start_hour` until `end_hour` (each 0 to 23) in the local time
    /// `utc_offset_minutes` from UTC (`0` for UTC, `-480` for UTC−8). Hours that start later than
    /// they end run past midnight, as `22` to `7` does. The offset is fixed: it doesn't follow
    /// daylight saving.
    pub fn new(start_hour: u8, end_hour: u8, utc_offset_minutes: i32) -> Result<Self, String> {
        if start_hour > 23 || end_hour > 23 {
            return Err(format!(
                "quiet hours start and end at an hour from 0 to 23, not {start_hour} to {end_hour}"
            ));
        }
        if start_hour == end_hour {
            return Err(format!(
                "quiet hours from {start_hour} to {end_hour} are empty; give two different hours"
            ));
        }
        if !(-720..=840).contains(&utc_offset_minutes) {
            return Err(format!(
                "a UTC offset of {utc_offset_minutes} minutes is outside UTC-12:00 to UTC+14:00"
            ));
        }
        Ok(Self {
            start_hour,
            end_hour,
            utc_offset_minutes,
        })
    }

    pub fn start_hour(&self) -> u8 {
        self.start_hour
    }

    pub fn end_hour(&self) -> u8 {
        self.end_hour
    }

    pub fn utc_offset_minutes(&self) -> i32 {
        self.utc_offset_minutes
    }

    /// When the quiet hours `at_ms` falls in end, or `None` when `at_ms` is outside them.
    pub fn end_after(&self, at_ms: u64) -> Option<u64> {
        let into_day = self.local_ms(at_ms).rem_euclid(MS_PER_DAY);
        let start = i64::from(self.start_hour) * MS_PER_HOUR;
        let end = i64::from(self.end_hour) * MS_PER_HOUR;
        let wait = if start < end {
            if !(start..end).contains(&into_day) {
                return None;
            }
            end - into_day
        } else if into_day >= start {
            MS_PER_DAY - into_day + end
        } else if into_day < end {
            end - into_day
        } else {
            return None;
        };
        at_ms.checked_add(u64::try_from(wait).ok()?)
    }

    /// The local calendar day `at_ms` falls on, counted in days from 1970-01-01.
    pub fn local_day(&self, at_ms: u64) -> i64 {
        self.local_ms(at_ms).div_euclid(MS_PER_DAY)
    }

    fn local_ms(&self, at_ms: u64) -> i64 {
        i64::try_from(at_ms)
            .unwrap_or(i64::MAX)
            .saturating_add(i64::from(self.utc_offset_minutes) * 60_000)
    }
}

/// What `agent.json`'s `scheduler` block sets. The default, for a bundle without the block, has
/// both settings off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SchedulerSettings {
    /// `scheduler.quietHours`: while they last, the scheduler holds a due task that can wait.
    pub quiet_hours: Option<QuietHours>,
    /// `scheduler.autoReflectIdleMinutes`, in milliseconds: how long a conversation goes without
    /// a change before the scheduler reflects on it.
    pub auto_reflect_idle_ms: Option<u64>,
}

/// Reads `agent.json`'s `scheduler` block. Each setting it can't use stays off, with a
/// `scheduler_settings_invalid` warning in `diags`.
pub(crate) fn parse_scheduler(
    root: &Map<String, Value>,
    diags: &mut Vec<Diagnostic>,
) -> SchedulerSettings {
    let block = match root.get("scheduler") {
        None | Some(Value::Null) => return SchedulerSettings::default(),
        Some(Value::Object(block)) => block,
        Some(other) => {
            diags.push(invalid(
                format!(
                    "`scheduler` in agent.json must be an object, not `{other}`, so quiet hours \
                     and idle reflection are off"
                ),
                "Set `scheduler` to an object such as {\"quietHours\": {\"startHour\": 22, \
                 \"endHour\": 7, \"utcOffsetMinutes\": -480}, \"autoReflectIdleMinutes\": 15}, \
                 or remove it.",
            ));
            return SchedulerSettings::default();
        }
    };
    for key in block.keys() {
        if !QUIET_HOURS_KEYS.contains(&key.as_str()) && !IDLE_KEYS.contains(&key.as_str()) {
            diags.push(invalid(
                format!(
                    "`scheduler.{key}` in agent.json is not a scheduler setting and is ignored"
                ),
                format!(
                    "Remove `{key}` from `scheduler`, which takes `quietHours` and \
                     `autoReflectIdleMinutes`."
                ),
            ));
        }
    }
    SchedulerSettings {
        quiet_hours: first_entry(block, &QUIET_HOURS_KEYS)
            .and_then(|(key, raw)| parse_quiet_hours(key, raw, diags)),
        auto_reflect_idle_ms: first_entry(block, &IDLE_KEYS)
            .and_then(|(key, raw)| parse_idle_minutes(key, raw, diags)),
    }
}

fn parse_quiet_hours(key: &str, raw: &Value, diags: &mut Vec<Diagnostic>) -> Option<QuietHours> {
    let path = format!("scheduler.{key}");
    let obj = match raw {
        Value::Null | Value::Bool(false) => return None,
        Value::Object(obj) => obj,
        other => {
            diags.push(quiet_hours_unused(
                &path,
                &format!("it must be an object, not `{other}`"),
            ));
            return None;
        }
    };
    let mut problems = Vec::new();
    match obj.get(ENABLED_KEY) {
        None | Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => return None,
        Some(other) => problems.push(format!("`enabled` must be true or false, not `{other}`")),
    }
    for name in obj.keys() {
        let known = [START_KEYS, END_KEYS, OFFSET_KEYS]
            .iter()
            .any(|keys| keys.contains(&name.as_str()))
            || name == ENABLED_KEY;
        if !known {
            diags.push(invalid(
                format!(
                    "`{path}.{name}` in agent.json is not a quiet-hours setting and is ignored"
                ),
                format!(
                    "Remove `{name}` from `{path}`, which takes `startHour`, `endHour`, \
                     `utcOffsetMinutes` and `enabled`."
                ),
            ));
        }
    }
    let start = read_hour(obj, &START_KEYS, &mut problems);
    let end = read_hour(obj, &END_KEYS, &mut problems);
    let offset = read_offset(obj, &mut problems);
    if problems.is_empty()
        && let (Some(start), Some(end), Some(offset)) = (start, end, offset)
    {
        match QuietHours::new(start, end, offset) {
            Ok(quiet) => return Some(quiet),
            Err(reason) => problems.push(reason),
        }
    }
    diags.push(quiet_hours_unused(&path, &problems.join("; ")));
    None
}

fn read_hour(
    obj: &Map<String, Value>,
    keys: &[&'static str; 2],
    problems: &mut Vec<String>,
) -> Option<u8> {
    let Some((name, raw)) = first_entry(obj, keys) else {
        problems.push(format!("`{}` is missing", keys[0]));
        return None;
    };
    let hour = raw
        .as_u64()
        .filter(|n| *n <= 23)
        .and_then(|n| u8::try_from(n).ok());
    if hour.is_none() {
        problems.push(format!(
            "`{name}` must be a whole hour from 0 to 23, not `{raw}`"
        ));
    }
    hour
}

fn read_offset(obj: &Map<String, Value>, problems: &mut Vec<String>) -> Option<i32> {
    let Some((name, raw)) = first_entry(obj, &OFFSET_KEYS) else {
        problems.push(format!("`{}` is missing", OFFSET_KEYS[0]));
        return None;
    };
    let offset = raw
        .as_i64()
        .filter(|n| (-720..=840).contains(n))
        .and_then(|n| i32::try_from(n).ok());
    if offset.is_none() {
        problems.push(format!(
            "`{name}` must be a whole number of minutes from -720 to 840, not `{raw}`"
        ));
    }
    offset
}

fn parse_idle_minutes(key: &str, raw: &Value, diags: &mut Vec<Diagnostic>) -> Option<u64> {
    if matches!(raw, Value::Null | Value::Bool(false)) {
        return None;
    }
    let minutes = raw
        .as_u64()
        .filter(|m| (1..=MAX_AUTO_REFLECT_IDLE_MINUTES).contains(m));
    if minutes.is_none() {
        diags.push(invalid(
            format!(
                "`scheduler.{key}` in agent.json is not used, so idle reflection is off: it must \
                 be a whole number of minutes from 1 to {MAX_AUTO_REFLECT_IDLE_MINUTES} (a week), \
                 not `{raw}`"
            ),
            format!(
                "Set `scheduler.{key}` to how many minutes a conversation stays quiet before it is \
                 reflected on, such as 15, or remove it."
            ),
        ));
    }
    minutes.map(|m| m * MS_PER_MINUTE)
}

fn quiet_hours_unused(path: &str, problems: &str) -> Diagnostic {
    invalid(
        format!("`{path}` in agent.json is not used, so quiet hours are off: {problems}"),
        format!(
            "Give `{path}` a `startHour` and an `endHour`, two different whole hours from 0 to 23 \
             in the owner's local time, and `utcOffsetMinutes`, the owner's offset from UTC in \
             minutes from -720 to 840 (-480 for UTC-8, 0 for UTC); or remove it."
        ),
    )
}

fn invalid(message: impl Into<String>, repair: impl Into<String>) -> Diagnostic {
    Diagnostic::new(
        Severity::Warning,
        codes::SCHEDULER_SETTINGS_INVALID,
        message,
        RepairActor::AgentRunnable,
        repair,
    )
}

/// The first of `keys` that `obj` holds, with its value.
fn first_entry<'a>(
    obj: &'a Map<String, Value>,
    keys: &[&'static str],
) -> Option<(&'static str, &'a Value)> {
    keys.iter()
        .find_map(|key| obj.get(*key).map(|value| (*key, value)))
}
