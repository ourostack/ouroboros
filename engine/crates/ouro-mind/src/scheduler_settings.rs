//! `agent.json`'s `scheduler` block: the owner's quiet hours, which the background scheduler in
//! `ouro-daemon` keeps, and how long a turn nobody waits on may stand still.
//!
//! ```json
//! "scheduler": {
//!   "quietHours": { "startHour": 22, "endHour": 7, "utcOffsetMinutes": -480 },
//!   "detachedTurnIdleMinutes": 15
//! }
//! ```
//!
//! Each key may also be written in snake_case (`quiet_hours`, `start_hour`, `end_hour`,
//! `utc_offset_minutes`); where both spellings are set, the camelCase one is used. `quietHours`
//! also takes `"enabled": false`, which turns the hours off and keeps them written down. Quiet
//! hours are off unless the block sets them, so a bundle without the block runs as before. A setting the block gets wrong stays off, with a `scheduler_settings_invalid`
//! warning that says why and how to fix it.
//!
//! `detachedTurnIdleMinutes` (15 unless set, up to 1440) is how long a turn whose client has gone
//! may make no tool call or model step before it is stopped. It never limits a turn that works, so
//! it is always longer than one shell command may take ([`MAX_SHELL_TIMEOUT_MS`]).

use crate::diagnostics::{Diagnostic, RepairActor, Severity, codes};
use ouro_core::exec::MAX_SHELL_TIMEOUT_MS;
use serde_json::{Map, Value};

const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;

const QUIET_HOURS_KEYS: [&str; 2] = ["quietHours", "quiet_hours"];
const START_KEYS: [&str; 2] = ["startHour", "start_hour"];
const END_KEYS: [&str; 2] = ["endHour", "end_hour"];
const OFFSET_KEYS: [&str; 2] = ["utcOffsetMinutes", "utc_offset_minutes"];
const IDLE_KEYS: [&str; 2] = ["detachedTurnIdleMinutes", "detached_turn_idle_minutes"];
const MAX_SHELL_MINUTES: u64 = MAX_SHELL_TIMEOUT_MS.div_ceil(60_000);
const DEFAULT_IDLE_MINUTES: u64 = 15;
const IDLE_RANGE: std::ops::RangeInclusive<u64> = MAX_SHELL_MINUTES + 1..=1440;
const _: () = assert!(DEFAULT_IDLE_MINUTES > MAX_SHELL_MINUTES);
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
/// quiet hours off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerSettings {
    /// `scheduler.quietHours`: while they last, the scheduler holds a due task that can wait.
    pub quiet_hours: Option<QuietHours>,
    /// `scheduler.detachedTurnIdleMinutes`: how long a turn whose client has gone may make no
    /// progress before it is stopped.
    pub detached_turn_idle_minutes: u64,
}

impl Default for SchedulerSettings {
    fn default() -> Self {
        Self {
            quiet_hours: None,
            detached_turn_idle_minutes: DEFAULT_IDLE_MINUTES,
        }
    }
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
                     are off"
                ),
                "Set `scheduler` to an object such as {\"quietHours\": {\"startHour\": 22, \
                 \"endHour\": 7, \"utcOffsetMinutes\": -480}}, \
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
                format!("Remove `{key}` from `scheduler`, which takes `quietHours` and `detachedTurnIdleMinutes`."),
            ));
        }
    }
    SchedulerSettings {
        quiet_hours: first_entry(block, &QUIET_HOURS_KEYS)
            .and_then(|(key, raw)| parse_quiet_hours(key, raw, diags)),
        detached_turn_idle_minutes: first_entry(block, &IDLE_KEYS)
            .and_then(|(key, raw)| parse_idle_minutes(key, raw, diags))
            .unwrap_or(DEFAULT_IDLE_MINUTES),
    }
}

fn parse_idle_minutes(key: &str, raw: &Value, diags: &mut Vec<Diagnostic>) -> Option<u64> {
    let minutes = raw.as_u64().filter(|n| IDLE_RANGE.contains(n));
    let (least, most) = (IDLE_RANGE.start(), IDLE_RANGE.end());
    if minutes.is_none() {
        diags.push(invalid(
            format!(
                "`scheduler.{key}` in agent.json must be a whole number of minutes from {least} to {most} \
                 (one command may take {MAX_SHELL_MINUTES}), \
                 not `{raw}`, so it stays {DEFAULT_IDLE_MINUTES}"
            ),
            format!("Set `scheduler.{key}` to a whole number from {least} to {most}, or remove it."),
        ));
    }
    minutes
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
