//! Durable scheduling engine for habits and scheduled tasks in `ouro.db`.
//!
//! Pure-Rust UTC scheduling with zero additional external crates:
//! - One-shot ISO-8601 UTC timestamps (`2026-12-10T17:00:00Z`, fractional seconds, offsets)
//! - Simple intervals (`30m`, `2h`, `1d`, `1w`, `every 15m`, `hourly`, `daily`, `weekly`)
//! - Standard 5-field UTC cron expressions (`min hour dom month dow`, Vixie dom/dow semantics)
//! - Idempotent transactional due-claim semantics on `scheduled_tasks` (never double-fires on crash/restart)
//! - Durable execution ledger in `habit_receipts` with UTC-day paid-turn counting.

use crate::error::{ArcError, Result};
use crate::jobs::{JobMonitor, KIND_JOB_MONITORS, TASK_WATCHING};
use crate::machine::remembered;
use crate::schema::WRITTEN;
use crate::store::{ArcStore, KIND_HABIT_RECEIPTS, KIND_HABITS, KIND_SCHEDULED_TASKS, Record};
use crate::util::{day_from_ms, validate_id};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

const MS_PER_SECOND: u64 = 1_000;
const MS_PER_MINUTE: u64 = 60 * MS_PER_SECOND;
const MS_PER_HOUR: u64 = 60 * MS_PER_MINUTE;
const MS_PER_DAY: u64 = 24 * MS_PER_HOUR;
const MAX_CRON_SEARCH_YEARS: i32 = 9;

/// Decomposed UTC date and time with day-of-week (`0` = Sunday .. `6` = Saturday).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub dow: u8,
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since Unix epoch (`1970-01-01` = 0) via Howard Hinnant's civil algorithm.
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Converts days since Unix epoch (`1970-01-01` = 0) into `(year, month, day)`.
fn civil_from_days(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year as i32, month as u8, day as u8)
}

fn dow_from_days(days: i64) -> u8 {
    // 1970-01-01 was Thursday (4).
    (days + 4).rem_euclid(7) as u8
}

/// Converts an epoch-millisecond timestamp to [`UtcDateTime`].
pub fn utc_from_ms(ms: u64) -> UtcDateTime {
    let total_secs = ms / MS_PER_SECOND;
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    UtcDateTime {
        year,
        month,
        day,
        hour: (secs_of_day / 3_600) as u8,
        minute: ((secs_of_day % 3_600) / 60) as u8,
        second: (secs_of_day % 60) as u8,
        dow: dow_from_days(days),
    }
}

/// Converts a validated UTC calendar tuple into epoch milliseconds.
fn ms_from_utc(
    year: i32,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    millis: u64,
) -> Option<u64> {
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 || millis >= 1_000 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))?;
    if secs < 0 {
        return None;
    }
    (secs as u64).checked_mul(1_000)?.checked_add(millis)
}

/// Formats epoch milliseconds as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn format_iso8601_utc(ms: u64) -> String {
    let dt = utc_from_ms(ms);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

/// Returns `00:00:00Z` of the UTC day containing `ms`.
pub fn start_of_utc_day_ms(ms: u64) -> u64 {
    (ms / MS_PER_DAY) * MS_PER_DAY
}

fn parse_digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

/// Parses an ISO-8601 / RFC-3339 timestamp with `Z` or `±HH:MM` offset into UTC epoch ms.
///
/// Accepts `YYYY-MM-DDTHH:MM:SSZ`, `YYYY-MM-DDTHH:MM:SS.sssZ`, `YYYY-MM-DDTHH:MMZ`, and
/// explicit timezone offsets like `+00:00` or `-05:00`.
pub fn parse_iso8601_utc_ms(raw: &str) -> Result<u64> {
    let bad = |detail: &str| ArcError::Invalid {
        what: "ISO-8601 timestamp",
        detail: format!("`{raw}`: {detail}"),
    };
    let s = raw.trim();
    if s.len() < 16 {
        return Err(bad(
            "expected RFC-3339 UTC format like 2026-12-10T17:00:00Z",
        ));
    }
    let sep_pos = s
        .find(['T', 't', ' '])
        .ok_or_else(|| bad("missing T date/time separator"))?;
    let date_part = &s[..sep_pos];
    let rest = &s[sep_pos + 1..];

    let mut date_it = date_part.split('-');
    let year_str = date_it.next().ok_or_else(|| bad("missing year"))?;
    let month_str = date_it.next().ok_or_else(|| bad("missing month"))?;
    let day_str = date_it.next().ok_or_else(|| bad("missing day"))?;
    if date_it.next().is_some() || year_str.len() != 4 || month_str.len() != 2 || day_str.len() != 2
    {
        return Err(bad("date must be YYYY-MM-DD"));
    }
    let year = parse_digits(year_str).ok_or_else(|| bad("invalid year"))? as i32;
    let month = parse_digits(month_str).ok_or_else(|| bad("invalid month"))? as u8;
    let day = parse_digits(day_str).ok_or_else(|| bad("invalid day"))? as u8;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(bad("invalid calendar date"));
    }

    // Split timezone suffix (`Z`/`z`, `+HH:MM`, `-HH:MM`, `+HHMM`, `-HHMM`).
    let (time_and_frac, offset_secs): (&str, i64) = if let Some(t) = rest.strip_suffix(['Z', 'z']) {
        (t, 0)
    } else {
        let tz_pos = rest
            .rfind(['+', '-'])
            .ok_or_else(|| bad("missing UTC timezone suffix (`Z` or `±HH:MM`)"))?;
        let sign: i64 = if rest.as_bytes().get(tz_pos) == Some(&b'-') {
            -1
        } else {
            1
        };
        let tz_digits = &rest[tz_pos + 1..];
        let (tz_h, tz_m) = if let Some((h, m)) = tz_digits.split_once(':') {
            if h.len() != 2 || m.len() != 2 {
                return Err(bad("timezone offset must be ±HH:MM"));
            }
            (
                parse_digits(h).ok_or_else(|| bad("invalid offset hour"))?,
                parse_digits(m).ok_or_else(|| bad("invalid offset minute"))?,
            )
        } else if tz_digits.len() == 4 && tz_digits.is_ascii() {
            (
                parse_digits(&tz_digits[..2]).ok_or_else(|| bad("invalid offset hour"))?,
                parse_digits(&tz_digits[2..]).ok_or_else(|| bad("invalid offset minute"))?,
            )
        } else {
            return Err(bad("timezone offset must be ±HH:MM"));
        };
        if tz_h > 23 || tz_m > 59 {
            return Err(bad("timezone offset out of range"));
        }
        (
            &rest[..tz_pos],
            sign * (i64::from(tz_h) * 3_600 + i64::from(tz_m) * 60),
        )
    };

    let (time_part, millis) = match time_and_frac.split_once('.') {
        Some((t, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad("invalid fractional seconds"));
            }
            let mut ms_str = String::with_capacity(3);
            for ch in frac.chars().take(3) {
                ms_str.push(ch);
            }
            while ms_str.len() < 3 {
                ms_str.push('0');
            }
            let ms = ms_str
                .parse::<u64>()
                .map_err(|_| bad("invalid milliseconds"))?;
            (t, ms)
        }
        None => (time_and_frac, 0),
    };

    let parts: Vec<&str> = time_part.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return Err(bad("time must be HH:MM or HH:MM:SS"));
    }
    if parts.iter().any(|p| p.len() != 2) {
        return Err(bad("time fields must be two digits"));
    }
    let hour = parse_digits(parts[0]).ok_or_else(|| bad("invalid hour"))? as u8;
    let minute = parse_digits(parts[1]).ok_or_else(|| bad("invalid minute"))? as u8;
    let second = if parts.len() == 3 {
        parse_digits(parts[2]).ok_or_else(|| bad("invalid second"))? as u8
    } else {
        0
    };
    if hour > 23 || minute > 59 || second > 59 {
        return Err(bad("time component out of range"));
    }

    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(86_400)
        .and_then(|d| {
            d.checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))
        })
        .ok_or_else(|| bad("timestamp overflow"))?;
    let utc_secs = local_secs
        .checked_sub(offset_secs)
        .ok_or_else(|| bad("timestamp underflow"))?;
    if utc_secs < 0 {
        return Err(bad("timestamp precedes Unix epoch"));
    }
    (utc_secs as u64)
        .checked_mul(1_000)
        .and_then(|s| s.checked_add(millis))
        .ok_or_else(|| bad("timestamp millisecond overflow"))
}

/// Parsed 5-field UTC cron expression (`min hour dom month dow`).
///
/// Uses standard Vixie cron semantics: when both `dom` and `dow` are restricted (neither is `*`),
/// a calendar day matches if either `dom` OR `dow` matches. `dow` accepts `0`..=`7` (`0` and `7`
/// both mean Sunday) as well as `SUN`..`SAT`, and `month` accepts `1`..=`12` or `JAN`..`DEC`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    raw: String,
    minutes: u64,
    hours: u32,
    dom: u32,
    dom_wildcard: bool,
    months: u16,
    dow: u8,
    dow_wildcard: bool,
    /// With a `CRON_TZ=<IANA zone>` prefix, the fields are that zone's local time, daylight
    /// saving and all; without one, UTC.
    tz: Option<jiff::tz::TimeZone>,
}

fn month_name(tok: &str) -> Option<u8> {
    match tok.to_ascii_uppercase().as_str() {
        "JAN" => Some(1),
        "FEB" => Some(2),
        "MAR" => Some(3),
        "APR" => Some(4),
        "MAY" => Some(5),
        "JUN" => Some(6),
        "JUL" => Some(7),
        "AUG" => Some(8),
        "SEP" => Some(9),
        "OCT" => Some(10),
        "NOV" => Some(11),
        "DEC" => Some(12),
        _ => None,
    }
}

fn dow_name(tok: &str) -> Option<u8> {
    match tok.to_ascii_uppercase().as_str() {
        "SUN" => Some(0),
        "MON" => Some(1),
        "TUE" => Some(2),
        "WED" => Some(3),
        "THU" => Some(4),
        "FRI" => Some(5),
        "SAT" => Some(6),
        _ => None,
    }
}

fn parse_cron_atom(
    tok: &str,
    min: u8,
    max: u8,
    allow_seven_as_zero: bool,
    name_fn: Option<fn(&str) -> Option<u8>>,
) -> std::result::Result<u8, String> {
    let v = if let Some(f) = name_fn
        && let Some(named) = f(tok)
    {
        named
    } else {
        if tok.is_empty() || !tok.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid token `{tok}`"));
        }
        tok.parse::<u8>()
            .map_err(|_| format!("value `{tok}` out of range"))?
    };
    let upper = if allow_seven_as_zero { 7 } else { max };
    if v < min || v > upper {
        return Err(format!("value `{tok}` must be within {min}..={upper}"));
    }
    Ok(v)
}

fn parse_cron_field(
    field: &str,
    min: u8,
    max: u8,
    allow_seven_as_zero: bool,
    name_fn: Option<fn(&str) -> Option<u8>>,
) -> std::result::Result<(u64, bool), String> {
    if field.is_empty() {
        return Err("empty field".into());
    }
    let is_wildcard = field == "*";
    let mut mask = 0u64;
    for part in field.split(',') {
        if part.is_empty() {
            return Err("empty list item".into());
        }
        let (base, step) = match part.split_once('/') {
            Some((b, s)) => {
                if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
                    return Err(format!("invalid step `{s}`"));
                }
                let step_v = s
                    .parse::<u8>()
                    .map_err(|_| format!("step `{s}` out of range"))?;
                if step_v == 0 {
                    return Err("step must be >= 1".into());
                }
                (b, step_v)
            }
            None => (part, 1u8),
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            let start = parse_cron_atom(a, min, max, allow_seven_as_zero, name_fn)?;
            let end = parse_cron_atom(b, min, max, allow_seven_as_zero, name_fn)?;
            if start > end {
                return Err(format!("range start `{a}` exceeds end `{b}`"));
            }
            (start, end)
        } else {
            let single = parse_cron_atom(base, min, max, allow_seven_as_zero, name_fn)?;
            if part.contains('/') {
                let effective_start = if allow_seven_as_zero && single == 7 {
                    0
                } else {
                    single
                };
                (effective_start, max)
            } else {
                (single, single)
            }
        };
        let mut cur = start;
        while cur <= end {
            let bit = if allow_seven_as_zero && cur == 7 {
                0
            } else {
                cur
            };
            mask |= 1u64 << bit;
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    if mask == 0 {
        return Err("field matched no values".into());
    }
    Ok((mask, is_wildcard))
}

impl CronExpr {
    /// Parses a 5-field UTC cron expression (`min hour dom month dow`) or standard `@` macro.
    pub fn parse(raw: &str) -> Result<Self> {
        let whole = raw.trim();
        let (tz, trimmed) = match whole.strip_prefix("CRON_TZ=") {
            Some(rest) => {
                let (zone, fields) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                let tz = jiff::tz::TimeZone::get(zone).map_err(|_| ArcError::Invalid {
                    what: "cron expression",
                    detail: format!(
                        "`{zone}` in `{raw}` isn't an IANA time zone (like `America/Los_Angeles`)"
                    ),
                })?;
                (Some(tz), fields.trim())
            }
            None => (None, whole),
        };
        let expanded = match trimmed.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            _ => trimmed,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(ArcError::Invalid {
                what: "cron expression",
                detail: format!(
                    "`{raw}`: expected 5 UTC fields (`min hour dom month dow`), got {}",
                    fields.len()
                ),
            });
        }
        let map_err = |label: &str, detail: String| ArcError::Invalid {
            what: "cron expression",
            detail: format!("`{raw}` ({label}): {detail}"),
        };
        let (minutes, _) =
            parse_cron_field(fields[0], 0, 59, false, None).map_err(|e| map_err("minute", e))?;
        let (hours, _) =
            parse_cron_field(fields[1], 0, 23, false, None).map_err(|e| map_err("hour", e))?;
        let (dom, dom_wildcard) =
            parse_cron_field(fields[2], 1, 31, false, None).map_err(|e| map_err("dom", e))?;
        let (months, _) = parse_cron_field(fields[3], 1, 12, false, Some(month_name))
            .map_err(|e| map_err("month", e))?;
        let (dow, dow_wildcard) = parse_cron_field(fields[4], 0, 6, true, Some(dow_name))
            .map_err(|e| map_err("dow", e))?;

        Ok(Self {
            raw: whole.to_string(),
            tz,
            minutes,
            hours: hours as u32,
            dom: dom as u32,
            dom_wildcard,
            months: months as u16,
            dow: dow as u8,
            dow_wildcard,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    fn matches_month(&self, month: u8) -> bool {
        (self.months & (1u16 << month)) != 0
    }

    fn matches_day(&self, day: u8, dow: u8) -> bool {
        let dom_hit = (self.dom & (1u32 << day)) != 0;
        let dow_hit = (self.dow & (1u8 << dow)) != 0;
        if !self.dom_wildcard && !self.dow_wildcard {
            dom_hit || dow_hit
        } else {
            dom_hit && dow_hit
        }
    }

    fn next_hour_from(&self, start_hour: u8) -> Option<u8> {
        (start_hour..=23).find(|h| (self.hours & (1u32 << h)) != 0)
    }

    fn next_minute_from(&self, start_min: u8) -> Option<u8> {
        (start_min..=59).find(|m| (self.minutes & (1u64 << m)) != 0)
    }

    /// Returns `true` when `dt` (ignoring seconds) matches this UTC cron expression.
    pub fn matches(&self, dt: UtcDateTime) -> bool {
        self.matches_month(dt.month)
            && self.matches_day(dt.day, dt.dow)
            && (self.hours & (1u32 << dt.hour)) != 0
            && (self.minutes & (1u64 << dt.minute)) != 0
    }

    /// Computes the earliest UTC millisecond strictly after `after_ms` matching this expression,
    /// in its zone's local time when it has one. A local time skipped by a daylight-saving jump
    /// runs just after the jump. Returns `None` for impossible dates (e.g., February 31).
    pub fn next_after(&self, after_ms: u64) -> Option<u64> {
        let Some(tz) = &self.tz else {
            return self.next_after_utc(after_ms);
        };
        use jiff::Timestamp;
        use jiff::tz::TimeZone;
        // Local wall-clock times are searched as if they were UTC, then placed in the zone.
        let as_utc = |ms: u64| -> Option<Timestamp> {
            Timestamp::from_millisecond(i64::try_from(ms).ok()?).ok()
        };
        let local_after = as_utc(after_ms)?.to_zoned_datetime(tz.clone()).datetime();
        let naive = |dt: jiff::civil::DateTime| -> Option<u64> {
            let ms = dt
                .to_zoned_datetime(TimeZone::UTC)
                .ok()?
                .timestamp()
                .as_millisecond();
            u64::try_from(ms).ok()
        };
        let mut candidate = self.next_after_utc(naive(local_after)?)?;
        for _ in 0..8 {
            let local = as_utc(candidate)?
                .to_zoned_datetime(TimeZone::UTC)
                .datetime();
            let ambiguous = tz.to_ambiguous_zoned_datetime(local);
            // When clocks go back a local time happens twice: either reading may be the next one
            // after `after_ms`. A time skipped going forward runs just after the jump.
            let readings = if matches!(ambiguous.offset(), jiff::tz::AmbiguousOffset::Fold { .. }) {
                vec![ambiguous.clone().earlier(), ambiguous.later()]
            } else {
                vec![ambiguous.compatible()]
            };
            for reading in readings.into_iter().flatten() {
                let real = u64::try_from(reading.timestamp().as_millisecond()).ok()?;
                if real > after_ms {
                    return Some(real);
                }
            }
            candidate = self.next_after_utc(candidate)?;
        }
        None
    }

    fn next_after_utc(&self, after_ms: u64) -> Option<u64> {
        let start_min_ms = (after_ms / MS_PER_MINUTE)
            .checked_add(1)?
            .checked_mul(MS_PER_MINUTE)?;
        let start = utc_from_ms(start_min_ms);
        let max_year = start.year.saturating_add(MAX_CRON_SEARCH_YEARS);

        let mut year = start.year;
        let mut month = start.month;
        let mut day = start.day;
        let mut hour = start.hour;
        let mut minute = start.minute;

        while year <= max_year {
            if !self.matches_month(month) {
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }

            let dim = days_in_month(year, month);
            if day > dim {
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }

            let dow = dow_from_days(days_from_civil(year, month, day));
            if !self.matches_day(day, dow) {
                day += 1;
                hour = 0;
                minute = 0;
                continue;
            }

            match self.next_hour_from(hour) {
                Some(h) if h == hour => {}
                Some(h) => {
                    hour = h;
                    minute = 0;
                }
                None => {
                    day += 1;
                    hour = 0;
                    minute = 0;
                    continue;
                }
            }

            match self.next_minute_from(minute) {
                Some(m) => {
                    return ms_from_utc(year, month, day, hour, m, 0, 0);
                }
                None => {
                    if hour == 23 {
                        day += 1;
                        hour = 0;
                    } else {
                        hour += 1;
                    }
                    minute = 0;
                }
            }
        }
        None
    }
}

/// Parses interval shorthands used in `habits/*.md` frontmatter and scheduling tools into ms.
///
/// Accepts `"30m"`, `"2h"`, `"1d"`, `"1w"`, `"90s"`, `"every 30m"`, `"every:15m"`,
/// `"every_minutes:30"`, `"hourly"`, `"daily"`, `"weekly"`.
pub fn parse_interval_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "hourly" | "every_hour" | "every hour" => return Some(MS_PER_HOUR),
        "daily" | "every_day" | "every day" => return Some(MS_PER_DAY),
        "weekly" | "every_week" | "every week" => return Some(7 * MS_PER_DAY),
        _ => {}
    }

    if let Some(rest) = lower
        .strip_prefix("every_minutes:")
        .or_else(|| lower.strip_prefix("every_minutes="))
    {
        let mins = rest.trim().parse::<u64>().ok()?;
        return if mins > 0 {
            mins.checked_mul(MS_PER_MINUTE)
        } else {
            None
        };
    }

    let body = lower
        .strip_prefix("every:")
        .or_else(|| lower.strip_prefix("every "))
        .unwrap_or(&lower)
        .trim();
    if body.len() < 2 {
        return None;
    }
    let unit = body.as_bytes()[body.len() - 1];
    let num_str = body[..body.len() - 1].trim();
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let count = num_str.parse::<u64>().ok()?;
    if count == 0 {
        return None;
    }
    let factor = match unit {
        b's' => MS_PER_SECOND,
        b'm' => MS_PER_MINUTE,
        b'h' => MS_PER_HOUR,
        b'd' => MS_PER_DAY,
        b'w' => 7 * MS_PER_DAY,
        _ => return None,
    };
    count.checked_mul(factor)
}

/// Parsed schedule specification shared across `habits` and `scheduled_tasks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleExpr {
    Once { run_at_ms: u64, raw: String },
    Interval { interval_ms: u64, raw: String },
    Cron(CronExpr),
}

impl ScheduleExpr {
    /// Parses a schedule string: ISO-8601 UTC timestamp, interval shorthand, or 5-field UTC cron.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ArcError::Invalid {
                what: "schedule",
                detail: "schedule expression must not be empty".into(),
            });
        }
        if let Some(ms) = parse_interval_ms(trimmed) {
            return Ok(Self::Interval {
                interval_ms: ms,
                raw: trimmed.to_string(),
            });
        }
        if let Some(ts) = trimmed.strip_prefix("at:") {
            let run_at_ms = parse_iso8601_utc_ms(ts.trim())?;
            return Ok(Self::Once {
                run_at_ms,
                raw: format_iso8601_utc(run_at_ms),
            });
        }
        if let Ok(run_at_ms) = parse_iso8601_utc_ms(trimmed) {
            return Ok(Self::Once {
                run_at_ms,
                raw: format_iso8601_utc(run_at_ms),
            });
        }
        if trimmed.starts_with('@')
            || trimmed.starts_with("CRON_TZ=")
            || trimmed.split_whitespace().count() == 5
        {
            return Ok(Self::Cron(CronExpr::parse(trimmed)?));
        }
        Err(ArcError::Invalid {
            what: "schedule",
            detail: format!(
                "`{raw}`: expected ISO-8601 UTC timestamp, interval (e.g. `30m`, `2h`, `1d`, `daily`), or 5-field cron (`min hour dom month dow`, UTC, or local with a `CRON_TZ=<IANA zone> ` prefix)"
            ),
        })
    }

    pub fn is_one_shot(&self) -> bool {
        matches!(self, Self::Once { .. })
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Once { raw, .. } | Self::Interval { raw, .. } => raw,
            Self::Cron(c) => c.as_str(),
        }
    }

    /// Computes the next run time strictly after `after_ms`.
    pub fn next_run_after(&self, after_ms: u64) -> Option<u64> {
        match self {
            Self::Once { run_at_ms, .. } => (*run_at_ms > after_ms).then_some(*run_at_ms),
            Self::Interval { interval_ms, .. } => after_ms.checked_add(*interval_ms),
            Self::Cron(cron) => cron.next_after(after_ms),
        }
    }

    /// Computes the next run timestamp for a habit given its optional `last_run_ms` and `now_ms`.
    ///
    /// - When `last_run_ms` is known, returns `next_run_after(last_run_ms)` (if `<= now_ms`, the
    ///   habit is due immediately).
    /// - When `last_run_ms` is `None`:
    ///   - Intervals are immediately due (`Some(now_ms)`).
    ///   - Cron expressions check if today's UTC occurrence has already occurred (and if so,
    ///     return that occurrence so it fires once); otherwise return the next future occurrence.
    ///   - One-shot timestamps return `Some(run_at_ms)`.
    pub fn habit_next_run_ms(&self, last_run_ms: Option<u64>, now_ms: u64) -> Option<u64> {
        if let Some(last) = last_run_ms {
            return self.next_run_after(last);
        }
        match self {
            Self::Once { run_at_ms, .. } => Some(*run_at_ms),
            Self::Interval { .. } => Some(now_ms),
            Self::Cron(cron) => {
                let day_start = start_of_utc_day_ms(now_ms);
                let today_utc = day_from_ms(now_ms);
                let probe_before = day_start.saturating_sub(1);
                if let Some(first_today) = cron.next_after(probe_before)
                    && day_from_ms(first_today) == today_utc
                    && first_today <= now_ms
                {
                    return Some(first_today);
                }
                cron.next_after(now_ms)
            }
        }
    }
}

/// Extracts the schedule string from a synced habit JSON body, checking `cadence`, `schedule`,
/// and `interval` at both top-level and inside `frontmatter`.
pub fn extract_habit_schedule_str(body: &Value) -> Option<String> {
    let pick = |obj: &Value, key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    for key in ["cadence", "schedule", "interval"] {
        if let Some(v) = pick(body, key) {
            return Some(v);
        }
    }
    if let Some(fm) = body.get("frontmatter") {
        for key in ["cadence", "schedule", "interval"] {
            if let Some(v) = pick(fm, key) {
                return Some(v);
            }
        }
    }
    None
}

/// A habit that has never run looks this far back for activity to settle on.
const ACTIVITY_LOOKBACK_MS: u64 = MS_PER_DAY;

/// When a habit last ran and when it is next due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HabitDue {
    pub last_ms: Option<u64>,
    /// `None` when the habit is paused, has no rhythm, or waits for activity that hasn't come.
    pub next_ms: Option<u64>,
    pub cadence: Option<String>,
    /// How long people must have been quiet after messaging the agent before it runs.
    pub after_activity_ms: Option<u64>,
    /// The cadence is set but doesn't parse.
    pub invalid_cadence: bool,
}

impl HabitDue {
    /// The habit's rhythm in words, for its prompt: `30m`, `after 10m quiet`, or both.
    pub fn rhythm(&self) -> Option<String> {
        let quiet = self
            .after_activity_ms
            .map(|ms| format!("after {}m quiet", ms.div_ceil(MS_PER_MINUTE)));
        match (self.cadence.clone(), quiet) {
            (Some(c), Some(q)) => Some(format!("{c}, and {q}")),
            (a, b) => a.or(b),
        }
    }
}

/// Extracts `after_activity` / `afterActivity` (a duration such as `10m`) from a synced habit body.
pub fn extract_habit_after_activity_ms(body: &Value) -> Option<u64> {
    ["after_activity", "afterActivity"].iter().find_map(|k| {
        body.get(*k)
            .or_else(|| body.get("frontmatter").and_then(|fm| fm.get(*k)))
            .and_then(Value::as_str)
            .and_then(|v| parse_interval_ms(v.trim()))
    })
}

/// Returns the effective habit status (`"active"` when omitted).
pub fn extract_habit_status(body: &Value) -> &str {
    body.get("status")
        .and_then(Value::as_str)
        .or_else(|| {
            body.get("frontmatter")
                .and_then(|fm| fm.get("status"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
}

/// Extracts `lastRun` / `last_run` from a synced habit body as UTC epoch milliseconds.
pub fn extract_habit_last_run_ms(body: &Value) -> Option<u64> {
    for key in ["lastRun", "last_run"] {
        if let Some(v) = body.get(key) {
            if let Some(ms) = v.as_u64() {
                return Some(ms);
            }
            if let Some(s) = v.as_str()
                && let Ok(ms) = parse_iso8601_utc_ms(s)
            {
                return Some(ms);
            }
        }
    }
    if let Some(fm) = body.get("frontmatter") {
        for key in ["lastRun", "last_run"] {
            if let Some(s) = fm.get(key).and_then(Value::as_str)
                && let Ok(ms) = parse_iso8601_utc_ms(s)
            {
                return Some(ms);
            }
        }
    }
    None
}

/// A peer warning can finish elsewhere between scheduling and delivery. Keep its
/// redacted lines separate so the scheduler can send just those still owed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerDoctorWake {
    pub name: String,
    pub host: String,
    pub agent: String,
    pub lines: Vec<PeerWarning>,
    /// Areas that were red too and are left out, because the peer's daemon had just started.
    #[serde(default)]
    pub settling: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerWarning {
    pub id: String,
    pub after_ms: Option<u64>,
    pub text: String,
}

/// Persistent scheduled task stored in `ouro.db`'s `scheduled_tasks` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTask {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub schedule: String,
    pub next_run_ms: Option<u64>,
    pub last_run_ms: Option<u64>,
    pub enabled: bool,
    pub one_shot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_sense: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_session: Option<String>,
    /// `"active"`, `"running"`, `"completed"`, `"cancelled"`, `"failed"`, `"interrupted"`, or
    /// `"rested"` (a reminder whose turn chose to send nothing). Watches also use `"watching"`
    /// and `"paused"`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<u64>,
    /// The trust its turns run with; saved as [`SavedTrust`].
    #[serde(flatten, with = "SavedTrust")]
    pub trust: Option<String>,
    /// The machine it was made on ([`ArcStore::machine`]), whose files it may need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// For a peer doctor wake, each warning's ID and the last time it was known clear.
    /// These travel with the task so a copy taking it over can check it before running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_warnings: Option<PeerDoctorWake>,
    /// For the task that tells of a daemon interruption, the sessions whose turns it cut off. Its
    /// turn is shown what other copies sent from there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cut_off_sessions: Vec<String>,
    /// Who the turn that made it ran for, when it knew.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_for: Option<MadeFor>,
}

/// Who a turn runs for, kept with the tasks it makes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeFor {
    /// What is known of who asked, as a message to another agent says it (`AskedBy`).
    pub asked: serde_json::Value,
    /// The conversation of the agent that passed it on; `None` when they asked here themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// What tells them from others who ask in the same chat.
    pub whose: String,
    /// The session they asked in.
    pub chat: String,
    /// The `send_message` arguments that reach them there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<serde_json::Value>,
}

impl MadeFor {
    /// Whether another agent passed both on for the same person, or passed on neither. The people
    /// in a chat of their own see what is made there together.
    pub fn same(a: Option<&Self>, b: Option<&Self>) -> bool {
        let whose = |of: Option<&Self>| {
            let of = of.filter(|of| of.agent.is_some())?;
            Some(of.whose.clone())
        };
        whose(a) == whose(b)
    }
}

/// How a task's trust is saved. An older build runs a one-shot task as Family when it doesn't know
/// the task's trust, so the agent's own work is saved as `friend`, with a mark that build ignores.
#[derive(Serialize, Deserialize)]
struct SavedTrust {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trust: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    own: bool,
}

impl SavedTrust {
    fn serialize<S: Serializer>(
        trust: &Option<String>,
        to: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let own = trust.as_deref() == Some("own");
        let trust = if own {
            Some("friend".into())
        } else {
            trust.clone()
        };
        Serialize::serialize(&Self { trust, own }, to)
    }

    fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> std::result::Result<Option<String>, D::Error> {
        let saved = <Self as Deserialize>::deserialize(from)?;
        Ok(if saved.own {
            Some("own".into())
        } else {
            saved.trust
        })
    }
}

/// A scheduled task atomically claimed for execution; its `next_run_ms` is the occurrence it was
/// claimed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedScheduledTask {
    pub task: ScheduledTask,
    pub previous_last_run_ms: Option<u64>,
    pub claim_token: String,
}

fn default_receipt_kind() -> String {
    "habit".to_string()
}

/// Durable execution receipt stored in `ouro.db`'s `habit_receipts` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HabitReceipt {
    pub id: String,
    pub habit_id: String,
    #[serde(default = "default_receipt_kind")]
    pub kind: String,
    pub ran_at_ms: u64,
    #[serde(default)]
    pub day_utc: String,
    pub outcome: String,
    #[serde(default)]
    pub steps: u32,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub paid_turn: bool,
}

impl HabitReceipt {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        habit_id: impl Into<String>,
        kind: impl Into<String>,
        ran_at_ms: u64,
        outcome: impl Into<String>,
        steps: u32,
        summary: impl Into<String>,
        paid_turn: bool,
    ) -> Self {
        Self {
            id: id.into(),
            habit_id: habit_id.into(),
            kind: kind.into(),
            ran_at_ms,
            day_utc: day_from_ms(ran_at_ms),
            outcome: outcome.into(),
            steps,
            summary: summary.into(),
            paid_turn,
        }
    }
}

/// `41m`, `2h 37m`.
fn span(ms: u64) -> String {
    let minutes = ms.saturating_add(MS_PER_MINUTE / 2) / MS_PER_MINUTE;
    match (minutes / 60, minutes % 60) {
        (0, 0) => "under a minute".into(),
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

fn parse_task_record(rec: Record) -> Option<(ScheduledTask, u64)> {
    serde_json::from_value::<ScheduledTask>(rec.body)
        .ok()
        .map(|task| (task, rec.generation))
}

/// The index `inbound_activity` answers it. What another session put in a chat is nobody's message.
const ACTIVITY_SQL: &str = "SELECT max(received_at_ms) FROM inbound_journal \
     WHERE received_at_ms > ?1 AND json_type(payload, '$.sense_id') IS NOT NULL \
     AND json_type(payload, '$.params.transport_meta.relay') IS NULL";

fn parse_receipt_record(rec: Record) -> Option<HabitReceipt> {
    let mut receipt = serde_json::from_value::<HabitReceipt>(rec.body).ok()?;
    if receipt.id.is_empty() {
        receipt.id = rec.id;
    }
    if receipt.day_utc.is_empty() {
        receipt.day_utc = day_from_ms(receipt.ran_at_ms);
    }
    Some(receipt)
}

/// How the id of a task starts that wakes the agent for this machine's messages that failed.
pub const UNANSWERED_WAKE: &str = "unanswered-";

/// A message somebody sent the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub key: String,
    /// When they sent it, or else when it came.
    pub at_ms: u64,
    pub transport: String,
    /// Their id on the transport.
    pub sender: String,
    pub tenant: Option<String>,
    /// `<transport>:<conversation>`, without a thread.
    pub chat: String,
}

/// The index `inbound_written` has all it asks for.
fn written_sql() -> String {
    format!(
        "SELECT idempotency_key,
            min(coalesce(nullif(CAST(json_extract(payload, '$.params.sent_at') AS INTEGER), 0),
                         received_at_ms), received_at_ms) AS at_ms,
            transport, CAST(json_extract(payload, '$.params.sender_external_id') AS TEXT),
            coalesce(json_extract(payload, '$.params.transport_meta.tenant_id'),
                     json_extract(payload, '$.params.transport_meta.tenantId')),
            transport || ':' || json_extract(payload, '$.params.conversation_id'),
            CAST(coalesce(json_extract(payload, '$.params.transport_meta.message_id'),
                          json_extract(payload, '$.params.transport_meta.message_guid'),
                          json_extract(payload, '$.params.transport_meta.call_id')) AS TEXT)
         FROM inbound_journal
         WHERE received_at_ms > ?1 AND at_ms > ?1 AND {WRITTEN}
           AND transport NOT IN ('mcp', 'cli') AND idempotency_key NOT LIKE 'owed:%'
           AND NOT EXISTS (SELECT 1 FROM control_flags f WHERE f.value = 1
               AND f.name IN ('turn-refused:' || idempotency_key, 'peer-refused:' || idempotency_key))
         ORDER BY at_ms DESC, seq DESC"
    )
}

impl ArcStore {
    /// A private one-shot due on this machine now. The caller may save it in the same
    /// transaction as the event that needs the agent's attention.
    pub fn wake_task(
        &self,
        id: String,
        title: String,
        prompt: String,
        trust: &str,
        now_ms: u64,
    ) -> ScheduledTask {
        ScheduledTask {
            id,
            title,
            prompt,
            schedule: format_iso8601_utc(now_ms),
            next_run_ms: Some(now_ms),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(now_ms),
            trust: Some(trust.into()),
            machine_id: self.machine(),
            peer_warnings: None,
            cut_off_sessions: Vec::new(),
            made_for: None,
        }
    }

    /// Creates a new [`ScheduledTask`] record in `scheduled_tasks` at generation 1. Where it came
    /// from stays unknown.
    pub fn create_scheduled_task(&self, task: &ScheduledTask) -> Result<u64> {
        validate_id("scheduled task id", &task.id)?;
        let body = serde_json::to_value(task)?;
        self.put_record(KIND_SCHEDULED_TASKS, &task.id, &body)
    }

    /// `created_by_session` still controls the scheduler. The original place travels separately.
    pub fn create_scheduled_task_from(
        &self,
        task: &ScheduledTask,
        source: &crate::Source,
    ) -> Result<u64> {
        validate_id("scheduled task id", &task.id)?;
        let body = serde_json::to_value(task)?;
        self.transaction(|tx| tx.put_record_from(KIND_SCHEDULED_TASKS, &task.id, &body, source))
    }

    /// Reads one [`ScheduledTask`] by id.
    pub fn get_scheduled_task(&self, id: &str) -> Result<Option<Record<ScheduledTask>>> {
        let Some(rec) = self.get_record(KIND_SCHEDULED_TASKS, id)? else {
            return Ok(None);
        };
        let task: ScheduledTask =
            serde_json::from_value(rec.body).map_err(|e| ArcError::CorruptRow {
                table: KIND_SCHEDULED_TASKS.into(),
                id: id.into(),
                detail: e.to_string(),
            })?;
        Ok(Some(Record {
            id: rec.id,
            generation: rec.generation,
            body: task,
        }))
    }

    /// Lists all scheduled tasks ordered by `next_run_ms` (nulls last) then `id`.
    pub fn list_scheduled_tasks(&self) -> Result<Vec<ScheduledTask>> {
        let mut tasks: Vec<ScheduledTask> = self
            .list(KIND_SCHEDULED_TASKS)?
            .into_iter()
            .filter_map(|r| parse_task_record(r).map(|(t, _)| t))
            .collect();
        tasks.sort_by(|a, b| match (a.next_run_ms, b.next_run_ms) {
            (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.id.cmp(&b.id)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.id.cmp(&b.id),
        });
        Ok(tasks)
    }

    /// Other alarms still kept here. Between wakes a recurring monitor can outlive its
    /// completed one-shot task. A paused one wakes nobody. A copied watch's state is authoritative only on its keeper.
    pub fn local_alarms(&self, except: &str) -> Result<Vec<(ScheduledTask, Option<JobMonitor>)>> {
        let elsewhere = self.elsewhere();
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT t.body, m.body, j.machine_id FROM scheduled_tasks t
                 LEFT JOIN arc_records m ON m.kind = ?1 AND m.id = t.id
                 LEFT JOIN jobs j ON j.job_id = json_extract(m.body, '$.job_id')
                 WHERE t.id != ?2
                   AND json_extract(t.body, '$.status') NOT IN ('cancelled', 'paused')
                   AND (json_extract(t.body, '$.enabled') OR json_extract(m.body, '$.wake.last') = 0)
                 ORDER BY t.id",
            )?;
            let mut rows = stmt.query(rusqlite::params![KIND_JOB_MONITORS, except])?;
            let mut alarms = Vec::new();
            while let Some(row) = rows.next()? {
                // One that can't be read is left out, as `list_scheduled_tasks` leaves it out.
                let Ok(task) = serde_json::from_str::<ScheduledTask>(&row.get::<_, String>(0)?)
                else {
                    continue;
                };
                let monitor = row.get::<_, Option<String>>(1)?;
                let Ok(monitor) = monitor
                    .map(|s| serde_json::from_str::<JobMonitor>(&s))
                    .transpose()
                else {
                    continue;
                };
                if let Some(m) = &monitor
                    && (m.done || elsewhere(task.machine_id.as_deref())
                        || elsewhere(row.get::<_, Option<String>>(2)?.as_deref()))
                {
                    continue;
                }
                let repeats = monitor.as_ref().and_then(|m| m.wake.as_ref()).is_some_and(|w| !w.last);
                let live = match task.status.as_str() {
                    "active" => task.next_run_ms.is_some(),
                    TASK_WATCHING => monitor.is_some(),
                    "running" => !task.one_shot,
                    _ => false,
                };
                if (task.enabled && live) || repeats {
                    alarms.push((task, monitor));
                }
            }
            Ok(alarms)
        })
    }

    /// Says so when the last day's runs of `session` (`scheduled:<id>` or `habit:<id>`) here took
    /// too long for its `rhythm`: only one runs at a time. A gap between runs that a person's
    /// turn, a pause or a sleeping machine made isn't counted. Sleep during a run is part of it.
    pub fn held_up_by_its_runs(
        &self,
        session: &str,
        rhythm: &str,
        now_ms: u64,
    ) -> Result<Option<String>> {
        let (Ok(schedule), Some((kind, id))) =
            (ScheduleExpr::parse(rhythm), session.split_once(':'))
        else {
            return Ok(None);
        };
        let is_habit = kind == "habit";
        let runs: Vec<(u64, Option<u64>)> = self.read_transaction(|tx| {
            // The ten first, so that only their receipts are looked for.
            let mut stmt = tx.conn().prepare(
                "SELECT t.last_started_ms,
                   (SELECT min(json_extract(r.body, '$.ran_at_ms')) FROM habit_receipts r
                    WHERE r.id > ?3 AND r.id < ?4
                      AND json_extract(r.body, '$.habit_id') = ?5
                      AND CASE WHEN ?6
                        THEN ifnull(json_extract(r.body, '$.kind'), 'habit') = 'habit'
                        ELSE json_extract(r.body, '$.scheduled_key') = t.inbound_key END
                      AND json_extract(r.body, '$.ran_at_ms') >= t.last_started_ms)
                 FROM (SELECT inbound_key, last_started_ms FROM turn_attempts
                       WHERE inbound_key > ?1 AND inbound_key < ?2 AND status = 'completed'
                         AND last_started_ms BETWEEN ?7 AND ?8
                       ORDER BY last_started_ms DESC LIMIT 10) t
                 ORDER BY t.last_started_ms DESC",
            )?;
            let keys = rusqlite::params![
                format!("{session}:"),
                format!("{session};"),
                format!("rcpt-{id}-"),
                format!("rcpt-{id}."),
                id,
                is_habit,
                now_ms.saturating_sub(MS_PER_DAY),
                now_ms,
            ];
            let rows = stmt.query_map(keys, |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })?;
        let (mut count, mut asked, mut real, mut over, mut longest) = (0, 0u64, 0u64, 0, 0);
        let mut later = u64::MAX;
        for (start, ended) in runs {
            // One whose receipt was lost would be given the next run's.
            let ended = ended.filter(|at| *at <= later);
            later = start;
            let (Some(ended), Some(due)) = (ended, schedule.next_run_after(start)) else {
                continue;
            };
            let next = if is_habit {
                schedule.next_run_after(ended).unwrap_or(due)
            } else {
                due.max(ended)
            };
            count += 1;
            asked = asked.saturating_add(due - start);
            real = real.saturating_add(next - start);
            over += u64::from(ended > due);
            longest = longest.max(ended - start);
        }
        let held_up = match schedule {
            // Half as long again is worth saying: Slugger 12-31, since 5 minutes that come out
            // at 6 are near enough; a guess.
            ScheduleExpr::Interval { .. } => real.saturating_mul(2) >= asked.saturating_mul(3),
            _ => over * 2 >= count,
        };
        if count == 0 || !held_up {
            return Ok(None);
        }
        let (longest, runs) = (span(longest), if count == 1 { "run" } else { "runs" });
        Ok(Some(match schedule {
            // The average, since that is how many runs somebody gets in an evening.
            ScheduleExpr::Interval { .. } => format!(
                "its last {count} {runs} took up to {longest}, which makes it about every {}",
                span(real / count)
            ),
            _ => format!(
                "{over} of its last {count} {runs} took longer than the wait for its next time, \
                 up to {longest}"
            ),
        }))
    }

    /// Count started occurrences, not retries or matches delivered inside an existing turn.
    /// A plain poll can end in `rest` without its task receipt saying `rested`.
    pub fn scheduled_turns_24h(&self, id: &str, now_ms: u64) -> Result<(u64, u64)> {
        self.read_transaction(|tx| {
            // The primary-key range covers exactly the prefix `scheduled:<id>:` (the next
            // character after ':' is ';'). The occurrence suffix is a millisecond timestamp.
            let counts = tx.conn().query_row(
                "SELECT count(*), count(r.idempotency_key)
                 FROM turn_attempts t
                 LEFT JOIN side_effect_journal r ON r.idempotency_key = 'rest:' || t.inbound_key
                   AND t.status = 'completed' AND r.action = 'rest' AND r.status = 'receipt'
                 WHERE t.inbound_key > ?1 AND t.inbound_key < ?2
                   AND substr(t.inbound_key, length(?1) + 1) NOT GLOB '*[^0-9]*'
                   AND t.last_started_ms BETWEEN ?3 AND ?4",
                rusqlite::params![
                    format!("scheduled:{id}:"),
                    format!("scheduled:{id};"),
                    now_ms.saturating_sub(MS_PER_DAY),
                    now_ms
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok(counts)
        })
    }

    /// Cancels and disables a scheduled task by id atomically.
    pub fn cancel_scheduled_task(&self, id: &str) -> Result<ScheduledTask> {
        self.cancel_scheduled_task_from(id).map(|(_, now)| now)
    }

    /// Cancels as [`Self::cancel_scheduled_task`] does, and returns the task as it was just before
    /// too: one that was `active` then can no longer be claimed.
    pub fn cancel_scheduled_task_from(&self, id: &str) -> Result<(ScheduledTask, ScheduledTask)> {
        self.transaction(|tx| cancel_task(tx, id))
    }
}

/// Cancels task `id`, and returns it as it was just before and as it is now.
pub(crate) fn cancel_task(
    tx: &crate::store::Tx<'_>,
    id: &str,
) -> Result<(ScheduledTask, ScheduledTask)> {
    let Some(rec) = tx.get_record(KIND_SCHEDULED_TASKS, id)? else {
        return Err(ArcError::NotFound {
            kind: KIND_SCHEDULED_TASKS.into(),
            id: id.into(),
        });
    };
    let mut task: ScheduledTask =
        serde_json::from_value(rec.body).map_err(|e| ArcError::CorruptRow {
            table: KIND_SCHEDULED_TASKS.into(),
            id: id.into(),
            detail: e.to_string(),
        })?;
    let was = task.clone();
    task.enabled = false;
    task.status = "cancelled".into();
    task.next_run_ms = None;
    task.claim_token = None;
    task.claimed_at_ms = None;
    tx.cas_update(
        KIND_SCHEDULED_TASKS,
        id,
        rec.generation,
        &serde_json::to_value(&task)?,
    )?;
    tx.note_scheduled_end(id)?;
    Ok((was, task))
}

impl ArcStore {
    /// Atomically claims the earliest due active scheduled task inside an `IMMEDIATE` transaction.
    ///
    /// `status = "running"` keeps anyone else from claiming it. `next_run_ms` stays at the claimed
    /// occurrence until the run ends, so one a restart cuts off is claimed again as the same
    /// occurrence, whose turn then resumes instead of starting over.
    pub fn claim_due_scheduled_task(
        &self,
        now_ms: u64,
        claim_token: &str,
        one_shot_only: bool,
        skip_ids: &[String],
    ) -> Result<Option<ClaimedScheduledTask>> {
        self.claim_due_scheduled_task_where(now_ms, claim_token, |t| {
            (!one_shot_only || t.one_shot) && !skip_ids.contains(&t.id)
        })
    }

    /// Like [`Self::claim_due_scheduled_task`], but check eligibility against the row
    /// being claimed, in the same transaction. The predicate must not call the store.
    pub fn claim_due_scheduled_task_where(
        &self,
        now_ms: u64,
        claim_token: &str,
        eligible: impl Fn(&ScheduledTask) -> bool,
    ) -> Result<Option<ClaimedScheduledTask>> {
        self.transaction(|tx| {
            let here = remembered(tx)?;
            // A monitor's wake is for the machine whose job or events it watches, and a handed-off
            // job is told of only by the machine it was handed off on. A request for Family is on
            // the machine it was left on and no other, as failed messages are on the one they came
            // in on.
            let watched_elsewhere = |t: &ScheduledTask| {
                let elsewhere = t.machine_id.is_some() && here.is_some() && t.machine_id != here;
                let kept = |kind| matches!(tx.get_record(kind, &t.id), Ok(Some(_)));
                elsewhere
                    && (t.id.starts_with(UNANSWERED_WAKE)
                        || kept(KIND_JOB_MONITORS)
                        || kept(crate::jobs::KIND_HAND_OFFS)
                        || crate::family_requests::reviews_request(tx, &t.id).unwrap_or(true))
            };
            let mut candidates: Vec<(ScheduledTask, u64)> = tx
                .list_records(KIND_SCHEDULED_TASKS)?
                .into_iter()
                .filter_map(parse_task_record)
                .filter(|(t, _)| {
                    t.enabled
                        && t.status == "active"
                        && t.next_run_ms.is_some_and(|next| next <= now_ms)
                        && eligible(t)
                        && !watched_elsewhere(t)
                })
                .collect();
            candidates.sort_by(|(a, _), (b, _)| {
                a.next_run_ms
                    .unwrap_or(u64::MAX)
                    .cmp(&b.next_run_ms.unwrap_or(u64::MAX))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let Some((mut task, generation)) = candidates.into_iter().next() else {
                return Ok(None);
            };
            let previous_last_run_ms = task.last_run_ms;

            task.status = "running".into();
            task.last_run_ms = Some(now_ms);
            task.claim_token = Some(claim_token.to_string());
            task.claimed_at_ms = Some(now_ms);
            tx.cas_update(
                KIND_SCHEDULED_TASKS,
                &task.id,
                generation,
                &serde_json::to_value(&task)?,
            )?;
            Ok(Some(ClaimedScheduledTask {
                task,
                previous_last_run_ms,
                claim_token: claim_token.to_string(),
            }))
        })
    }

    /// Releases a claim without running (used when the run's own session is busy so the
    /// task remains eligible on the next scheduler tick).
    pub fn release_scheduled_task_claim(&self, claimed: &ClaimedScheduledTask) -> Result<bool> {
        self.transaction(|tx| {
            let Some(rec) = tx.get_record(KIND_SCHEDULED_TASKS, &claimed.task.id)? else {
                return Ok(false);
            };
            let mut task: ScheduledTask =
                serde_json::from_value(rec.body).map_err(|e| ArcError::CorruptRow {
                    table: KIND_SCHEDULED_TASKS.into(),
                    id: claimed.task.id.clone(),
                    detail: e.to_string(),
                })?;
            if task.status != "running"
                || task.claim_token.as_deref() != Some(claimed.claim_token.as_str())
            {
                return Ok(false);
            }
            task.status = "active".into();
            task.enabled = true;
            task.last_run_ms = claimed.previous_last_run_ms;
            task.claim_token = None;
            task.claimed_at_ms = None;
            tx.cas_update(
                KIND_SCHEDULED_TASKS,
                &task.id,
                rec.generation,
                &serde_json::to_value(&task)?,
            )?;
            Ok(true)
        })
    }

    /// Finalizes a claimed scheduled task after execution completes.
    pub fn complete_scheduled_task(
        &self,
        id: &str,
        claim_token: &str,
        outcome: &str,
    ) -> Result<Option<ScheduledTask>> {
        self.finish_scheduled_task(id, claim_token, outcome, None)
    }

    /// Replace the waiting receipt and end its claim together. A cancelled or superseded
    /// occurrence must neither change the receipt nor report another failure.
    pub fn finish_handed_reminder(
        &self,
        claim_token: &str,
        receipt: &HabitReceipt,
    ) -> Result<bool> {
        self.finish_scheduled_task(
            &receipt.habit_id,
            claim_token,
            &receipt.outcome,
            Some(receipt),
        )
        .map(|finished| finished.is_some())
    }

    fn finish_scheduled_task(
        &self,
        id: &str,
        claim_token: &str,
        outcome: &str,
        handed: Option<&HabitReceipt>,
    ) -> Result<Option<ScheduledTask>> {
        self.transaction(|tx| {
            let Some(rec) = tx.get_record(KIND_SCHEDULED_TASKS, id)? else {
                return Ok(None);
            };
            let mut task: ScheduledTask =
                serde_json::from_value(rec.body).map_err(|e| ArcError::CorruptRow {
                    table: KIND_SCHEDULED_TASKS.into(),
                    id: id.into(),
                    detail: e.to_string(),
                })?;
            // If cancelled externally while running, respect cancellation.
            if task.status == "cancelled" || task.claim_token.as_deref() != Some(claim_token) {
                return Ok(handed.is_none().then_some(task));
            }
            if let Some(receipt) = handed {
                let key = &receipt.id;
                let mut body = serde_json::to_value(receipt)?;
                if let Some(due) = task.next_run_ms {
                    body["scheduled_key"] = Value::String(format!("scheduled:{}:{due}", task.id));
                }
                if let Some(old) = tx.get_record(KIND_HABIT_RECEIPTS, key)? {
                    if let Some(scheduled_key) = old.body.get("scheduled_key") {
                        body["scheduled_key"] = scheduled_key.clone();
                    }
                    tx.cas_update(KIND_HABIT_RECEIPTS, key, old.generation, &body)?;
                } else {
                    tx.put_record(KIND_HABIT_RECEIPTS, key, &body)?;
                }
            }
            task.claim_token = None;
            task.claimed_at_ms = None;
            if task.one_shot {
                task.enabled = false;
                task.next_run_ms = None;
                task.status = match outcome {
                    "completed" => "completed",
                    "rested" => "rested",
                    "submitted" => "submitted",
                    _ => "failed",
                }
                .into();
            } else {
                task.next_run_ms = ScheduleExpr::parse(&task.schedule)
                    .ok()
                    .and_then(|expr| expr.next_run_after(task.last_run_ms.unwrap_or(0)));
                task.enabled = task.next_run_ms.is_some();
                task.status = if task.enabled {
                    "active"
                } else if outcome == "submitted" {
                    "submitted"
                } else {
                    "completed"
                }
                .into();
            }
            tx.cas_update(
                KIND_SCHEDULED_TASKS,
                id,
                rec.generation,
                &serde_json::to_value(&task)?,
            )?;
            if !task.enabled {
                tx.note_scheduled_end(id)?;
            }
            Ok(Some(task))
        })
    }

    /// Puts a claimed one-shot task back in the queue to run again at `retry_at_ms` (a reminder
    /// whose run ended without delivering it). Returns `false`, changing nothing, when the task
    /// is gone, recurring, or no longer running under `claim_token` (cancelled or taken over
    /// while it ran).
    pub fn retry_scheduled_task(
        &self,
        id: &str,
        claim_token: &str,
        retry_at_ms: u64,
    ) -> Result<bool> {
        self.transaction(|tx| {
            let Some(rec) = tx.get_record(KIND_SCHEDULED_TASKS, id)? else {
                return Ok(false);
            };
            let mut task: ScheduledTask =
                serde_json::from_value(rec.body).map_err(|e| ArcError::CorruptRow {
                    table: KIND_SCHEDULED_TASKS.into(),
                    id: id.into(),
                    detail: e.to_string(),
                })?;
            if !task.one_shot
                || task.status != "running"
                || task.claim_token.as_deref() != Some(claim_token)
            {
                return Ok(false);
            }
            task.status = "active".into();
            task.enabled = true;
            task.next_run_ms = Some(retry_at_ms);
            task.claim_token = None;
            task.claimed_at_ms = None;
            tx.cas_update(
                KIND_SCHEDULED_TASKS,
                id,
                rec.generation,
                &serde_json::to_value(&task)?,
            )?;
            Ok(true)
        })
    }

    /// Reconciles tasks left in `"running"` state by a previous crashed daemon process.
    ///
    /// Each is `"active"` again and due at the occurrence it was claimed for. One with no
    /// occurrence left (claimed by a version that cleared it) is `"interrupted"`.
    pub fn reconcile_interrupted_scheduled_tasks(&self) -> Result<Vec<String>> {
        self.transaction(|tx| {
            let mut reconciled = Vec::new();
            for rec in tx.list_records(KIND_SCHEDULED_TASKS)? {
                let Some((mut task, generation)) = parse_task_record(rec) else {
                    continue;
                };
                if task.status != "running" {
                    continue;
                }
                task.claim_token = None;
                task.claimed_at_ms = None;
                task.enabled = task.next_run_ms.is_some();
                task.status = if task.enabled {
                    "active"
                } else {
                    "interrupted"
                }
                .into();
                tx.cas_update(
                    KIND_SCHEDULED_TASKS,
                    &task.id,
                    generation,
                    &serde_json::to_value(&task)?,
                )?;
                reconciled.push(task.id);
            }
            Ok(reconciled)
        })
    }

    /// Persists one durable execution receipt in `habit_receipts`.
    pub fn record_habit_receipt(&self, receipt: &HabitReceipt) -> Result<u64> {
        self.save_receipt(receipt, None, None, None)
    }

    /// [`Self::record_habit_receipt`] for the run whose turn is `key`. When that turn `finished`,
    /// saving its receipt also closes it, in case the store was too busy to close it before:
    /// left open, a restart would give its key to the habit's next run.
    pub fn record_habit_run(
        &self,
        key: &str,
        receipt: &HabitReceipt,
        finished: bool,
        ended: Option<&Value>,
    ) -> Result<u64> {
        self.save_receipt(receipt, None, finished.then_some(key), ended)
    }

    /// Bind the receipt to the scheduler's actual occurrence, including a resumed
    /// occurrence whose due time moved. Imported receipts do not acquire this evidence.
    /// `finished` closes the turn, as in [`Self::record_habit_run`].
    pub fn record_scheduled_receipt(
        &self,
        key: &str,
        receipt: &HabitReceipt,
        finished: bool,
        ended: Option<&Value>,
    ) -> Result<u64> {
        if receipt.kind != "scheduled_task"
            || !key.rsplit_once(':').is_some_and(|(session, due)| {
                session == format!("scheduled:{}", receipt.habit_id) && due.parse::<u64>().is_ok()
            })
        {
            return Err(ArcError::Invalid {
                what: "scheduled receipt",
                detail: "occurrence does not match task".into(),
            });
        }
        self.save_receipt(receipt, Some(key), finished.then_some(key), ended)
    }

    fn save_receipt(
        &self,
        receipt: &HabitReceipt,
        key: Option<&str>,
        finished: Option<&str>,
        ended: Option<&Value>,
    ) -> Result<u64> {
        validate_id("habit receipt id", &receipt.id)?;
        let mut stored = receipt.clone();
        if stored.day_utc.is_empty() {
            stored.day_utc = day_from_ms(stored.ran_at_ms);
        }
        let mut body = serde_json::to_value(&stored)?;
        if let Some(key) = key {
            body["scheduled_key"] = Value::String(key.to_owned());
        }
        self.transaction(|tx| {
            if let Some(key) = finished {
                crate::journals::complete_if_running(tx, key, ended)?;
            }
            tx.put_record(KIND_HABIT_RECEIPTS, &stored.id, &body)
        })
    }

    /// Reserve a paid follow-up once, including across overlapping ticks or a restart.
    /// An interrupted dispatch keeps its reservation: it may already have spent the turn.
    /// Calls `admit` only for a new paid reservation, inside its write transaction.
    /// The callback must not reenter the store.
    pub fn reserve_habit_turn(
        &self,
        receipt: &HabitReceipt,
        admit: impl FnOnce() -> bool,
    ) -> Result<Option<u64>> {
        validate_id("habit receipt id", &receipt.id)?;
        self.transaction(|tx| {
            if !receipt.paid_turn
                || tx.get_record(KIND_HABIT_RECEIPTS, &receipt.id)?.is_some()
                || !admit()
            {
                return Ok(None);
            }
            tx.put_record(
                KIND_HABIT_RECEIPTS,
                &receipt.id,
                &serde_json::to_value(receipt)?,
            )
            .map(Some)
        })
    }

    /// Lists durable execution receipts from `habit_receipts`, newest first.
    pub fn list_habit_receipts(&self, habit_id: Option<&str>) -> Result<Vec<HabitReceipt>> {
        let mut receipts: Vec<HabitReceipt> = self
            .list(KIND_HABIT_RECEIPTS)?
            .into_iter()
            .filter_map(parse_receipt_record)
            .filter(|r| habit_id.is_none_or(|id| r.habit_id == id))
            .collect();
        receipts.sort_by(|a, b| b.ran_at_ms.cmp(&a.ran_at_ms).then_with(|| b.id.cmp(&a.id)));
        Ok(receipts)
    }

    /// How many runs of `habit_id` a model has refused since one last ended normally, and when the
    /// first was. A run that failed or was stopped early neither counts nor ends the row. `None`
    /// when there is no such refusal.
    pub fn refused_in_a_row(&self, habit_id: &str) -> Result<Option<(usize, u64)>> {
        let mut runs: Vec<(u64, String, Option<String>)> = (self.list(KIND_HABIT_RECEIPTS)?)
            .into_iter()
            .filter_map(|rec| {
                let run = rec.body["scheduled_key"].as_str().map(str::to_owned);
                let receipt = parse_receipt_record(rec).filter(|r| r.habit_id == habit_id)?;
                Some((receipt.ran_at_ms, receipt.outcome, run))
            })
            .collect();
        runs.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
        // A restart can leave one run two receipts.
        let mut counted = std::collections::HashSet::new();
        let (mut refused, mut first) = (0, None);
        for (at, outcome, run) in runs {
            match outcome.as_str() {
                "refused" => {
                    first = Some(at);
                    refused += usize::from(run.is_none_or(|run| counted.insert(run)));
                }
                "failed" | "no_model" | "abandoned" | "timed_out" | "budget_exceeded"
                | "loop_broken" | "cancelled" | "in_progress" => {}
                _ => break,
            }
        }
        Ok(first.map(|first| (refused, first)))
    }

    /// Returns the most recent execution receipt for `habit_id`, if any.
    pub fn latest_habit_receipt(&self, habit_id: &str) -> Result<Option<HabitReceipt>> {
        Ok(self.list_habit_receipts(Some(habit_id))?.into_iter().next())
    }

    /// When a habit last ran and when it runs next, from its record's `cadence`,
    /// `after_activity` and `status`, its receipts, and the time people last messaged the agent.
    pub fn habit_due(&self, rec: &Record, now_ms: u64) -> HabitDue {
        let receipt_last = self
            .list_habit_receipts(Some(&rec.id))
            .ok()
            .and_then(|receipts| receipts.into_iter().find(|r| r.kind == "habit"))
            .map(|r| r.ran_at_ms);
        let last_ms = receipt_last.max(extract_habit_last_run_ms(&rec.body));
        let cadence = extract_habit_schedule_str(&rec.body);
        let after_activity_ms = extract_habit_after_activity_ms(&rec.body);
        let mut due = HabitDue {
            last_ms,
            next_ms: None,
            cadence,
            after_activity_ms,
            invalid_cadence: false,
        };
        if !extract_habit_status(&rec.body).eq_ignore_ascii_case("active") {
            return due;
        }
        let on_cadence = due
            .cadence
            .as_deref()
            .and_then(|c| match ScheduleExpr::parse(c) {
                Ok(expr) if last_ms.is_none() => {
                    let first_due = self
                        .get_record("habit_first_due", &rec.id)
                        .ok()
                        .flatten()
                        .filter(|r| {
                            r.body["cadence"].as_str() == due.cadence.as_deref()
                                || (r.body["cadence"].is_null()
                                    && matches!(expr, ScheduleExpr::Interval { .. }))
                        })
                        .and_then(|r| r.body["at_ms"].as_u64())
                        .unwrap_or(now_ms);
                    expr.habit_next_run_ms(None, first_due)
                }
                Ok(expr) => expr.habit_next_run_ms(last_ms, now_ms),
                Err(_) => {
                    due.invalid_cadence = true;
                    None
                }
            });
        let after_activity = after_activity_ms.and_then(|quiet| {
            let since = last_ms.unwrap_or(now_ms.saturating_sub(ACTIVITY_LOOKBACK_MS));
            self.last_activity_ms(since)
                .ok()
                .flatten()
                .map(|at| at.saturating_add(quiet))
        });
        due.next_ms = match (on_cadence, after_activity) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        due
    }

    /// Keeps the discovery time used to calculate a never-run habit's first occurrence.
    /// Polling and restarts keep it; cadence edits invalidate it.
    pub fn anchor_first_habit_due(&self, now_ms: u64) -> Result<usize> {
        let mut first = Vec::new();
        let mut removed = 0;
        for rec in self.list(KIND_HABITS)? {
            let cadence = extract_habit_schedule_str(&rec.body);
            let previous = self.get_record("habit_first_due", &rec.id)?;
            if previous.as_ref().is_some_and(|r| {
                r.body["cadence"].as_str() == cadence.as_deref()
                    || (r.body["cadence"].is_null()
                        && cadence.as_deref().is_some_and(|c| {
                            matches!(ScheduleExpr::parse(c), Ok(ScheduleExpr::Interval { .. }))
                        }))
            }) {
                continue;
            }
            let due = self.habit_due(&rec, now_ms);
            if due.last_ms.is_none()
                && cadence.as_deref().is_some_and(|c| {
                    matches!(
                        ScheduleExpr::parse(c),
                        Ok(ScheduleExpr::Interval { .. } | ScheduleExpr::Cron(_))
                    )
                })
            {
                first.push((rec.id, cadence));
            } else if let Some(previous) = previous {
                self.delete_record("habit_first_due", &rec.id, previous.generation)?;
                removed += 1;
            }
        }
        if first.is_empty() {
            return Ok(removed);
        }
        self.transaction(|tx| {
            let mut inserted = 0;
            for (id, cadence) in &first {
                if tx
                    .get_record(KIND_HABITS, id)?
                    .is_none_or(|r| extract_habit_schedule_str(&r.body) != *cadence)
                {
                    continue;
                }
                let body = json!({"at_ms": now_ms, "cadence": cadence});
                match tx.get_record("habit_first_due", id)? {
                    Some(previous) => {
                        if previous.body["cadence"].as_str() == cadence.as_deref()
                            || (previous.body["cadence"].is_null()
                                && cadence.as_deref().is_some_and(|c| {
                                    matches!(
                                        ScheduleExpr::parse(c),
                                        Ok(ScheduleExpr::Interval { .. })
                                    )
                                }))
                        {
                            continue;
                        }
                        tx.cas_update("habit_first_due", id, previous.generation, &body)?;
                    }
                    None => {
                        tx.put_record("habit_first_due", id, &body)?;
                    }
                }
                inserted += 1;
            }
            Ok(inserted + removed)
        })
    }

    /// When a person last messaged the agent, or `None` when nobody has. The agent's own work,
    /// other agents and coding sessions go on all day, so they don't count: not on their own
    /// transports, nor when one's message is handed to a person's chat (`relay`). Someone typing
    /// in the CLI looks like a coding session there, so they aren't counted either.
    pub fn last_person_inbound_ms(&self) -> Result<Option<u64>> {
        self.read_transaction(|tx| {
            let at: Option<i64> = tx
                .conn()
                .query_row(
                    "SELECT received_at_ms FROM inbound_journal \
                     WHERE transport NOT IN ('habit', 'scheduler', 'subagent', 'a2a', 'mcp', 'cli') \
                     AND json_type(payload, '$.params.transport_meta.relay') IS NULL \
                     ORDER BY seq DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(at.and_then(|v| u64::try_from(v).ok()))
        })
    }

    /// Each message with words in it that somebody sent the agent after `since_ms`, newest first,
    /// without the words ([`Self::words_of`] has them). One they edited is there once, as edited:
    /// an edit is journaled again with the first wording's time. So is a phone call, by what was
    /// last said on it. Left out is what a coding session sent over MCP or the CLI, what the
    /// agent's own sessions handed to a chat, what another agent passes on for somebody, a file that
    /// came after its message, and what a model refused.
    pub fn written_since(&self, since_ms: u64) -> Result<Vec<Written>> {
        let since = crate::util::to_i64(since_ms, "since_ms")?;
        self.read_transaction(|tx| {
            let mut rows = tx.conn().prepare(&written_sql())?;
            let mut seen = std::collections::HashSet::new();
            let written = rows.query_map([since], |r| {
                let written = Written {
                    key: r.get(0)?,
                    at_ms: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                    transport: r.get(2)?,
                    sender: r.get(3)?,
                    tenant: r.get(4)?,
                    chat: r.get(5)?,
                };
                let message: Option<String> = r.get(6)?;
                let again = message.is_some_and(|id| !seen.insert((written.chat.clone(), id)));
                Ok((!again).then_some(written))
            })?;
            Ok(written
                .filter_map(rusqlite::Result::transpose)
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The words of the message `key`.
    pub fn words_of(&self, key: &str) -> Result<Option<String>> {
        self.read_transaction(|tx| {
            let sql = "SELECT (SELECT group_concat(json_extract(b.value, '$.text'), char(10))
                  FROM json_each(payload, '$.params.content_blocks') b
                  WHERE json_extract(b.value, '$.kind') = 'text')
                FROM inbound_journal WHERE idempotency_key = ?1";
            let words = tx.conn().query_row(sql, [key], |r| r.get(0)).optional()?;
            Ok(words.flatten())
        })
    }

    /// When someone last messaged the agent through a sense after `since_ms`. Those are the
    /// conversations friends observes. Messages over MCP and the CLI are mostly coding sessions,
    /// which can go on all day, so they aren't counted.
    pub fn last_activity_ms(&self, since_ms: u64) -> Result<Option<u64>> {
        let since = crate::util::to_i64(since_ms, "since_ms")?;
        self.read_transaction(|tx| {
            let at: Option<i64> =
                (tx.conn()).query_row(ACTIVITY_SQL, rusqlite::params![since], |r| r.get(0))?;
            Ok(at.and_then(|v| u64::try_from(v).ok()))
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn refusals_count_until_a_run_ends_normally() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let mut at = 0;
        let mut after = |outcome: &str| {
            at += 1;
            let receipt =
                HabitReceipt::new(format!("r{at}"), "h", "habit", at, outcome, 0, "", false);
            store.record_habit_receipt(&receipt).unwrap();
            store.refused_in_a_row("h").unwrap()
        };
        assert_eq!(after("completed"), None);
        assert_eq!(after("refused"), Some((1, 2)));
        for outcome in [
            "in_progress",
            "timed_out",
            "budget_exceeded",
            "loop_broken",
            "cancelled",
        ] {
            assert_eq!(after(outcome), Some((1, 2)), "{outcome}");
        }
        assert_eq!(after("refused"), Some((2, 2)));
        assert_eq!(after("completed"), None);
        assert_eq!(after("refused"), Some((1, 10)));
    }

    #[test]
    fn first_habit_due_is_idempotent_under_concurrent_ticks_and_reanchors_an_edited_cadence() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        store
            .put_record(
                KIND_HABITS,
                "pulse",
                &json!({"cadence": "1h", "status": "active"}),
            )
            .unwrap();
        let barrier = std::sync::Barrier::new(2);
        let changed = std::thread::scope(|threads| {
            let barrier = &barrier;
            let store = &store;
            let first = threads.spawn(move || {
                barrier.wait();
                store.anchor_first_habit_due(1_000).unwrap()
            });
            let second = threads.spawn(move || {
                barrier.wait();
                store.anchor_first_habit_due(1_001).unwrap()
            });
            first.join().unwrap() + second.join().unwrap()
        });
        assert_eq!(changed, 1);
        let first = store
            .get_record("habit_first_due", "pulse")
            .unwrap()
            .unwrap();
        assert_eq!(store.anchor_first_habit_due(2_000).unwrap(), 0);
        assert_eq!(
            store
                .get_record("habit_first_due", "pulse")
                .unwrap()
                .unwrap(),
            first
        );
        let habit = store.get_record(KIND_HABITS, "pulse").unwrap().unwrap();
        store
            .cas_update(
                KIND_HABITS,
                "pulse",
                habit.generation,
                &json!({"cadence":"0 9 * * *","status":"active"}),
            )
            .unwrap();
        assert_eq!(store.anchor_first_habit_due(3_000).unwrap(), 1);
        let edited = store
            .get_record("habit_first_due", "pulse")
            .unwrap()
            .unwrap();
        assert_eq!(edited.body["at_ms"], 3_000);
        assert_eq!(edited.body["cadence"], "0 9 * * *");
        assert_eq!(edited.generation, first.generation + 1);
    }

    #[test]
    fn an_older_build_reads_the_agents_own_task_as_friend() {
        let saved = |trust: &str| {
            let task = json!({"id": "t", "title": "", "prompt": "", "schedule": "", "enabled": true,
                "one_shot": true, "status": "active", "trust": trust});
            let mut task: ScheduledTask = serde_json::from_value(task).unwrap();
            task.next_run_ms = Some(1);
            let saved = serde_json::to_value(&task).unwrap();
            assert_eq!(
                serde_json::from_value::<ScheduledTask>(saved.clone()).unwrap(),
                task
            );
            (saved["trust"].clone(), saved.get("own").cloned())
        };
        assert_eq!(saved("own"), (json!("friend"), Some(json!(true))));
        assert_eq!(saved("friend"), (json!("friend"), None));
        assert_eq!(saved("family"), (json!("family"), None));
    }

    #[test]
    fn a_message_counts_once_from_when_it_was_sent() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let heard = |key: &str, sent: u64, came: u64, text: &str, more: Value| {
            let mut params = json!({"conversation_id": "c", "sender_external_id": "mum",
                "sent_at": sent, "transport_meta": {"message_id": key},
                "content_blocks": [{"kind": "text", "text": text}]});
            for (name, value) in more.as_object().unwrap() {
                params[name] = value.clone();
            }
            let payload = json!({"sense_id": "imessage", "params": params});
            let event = crate::InboundEvent {
                transport: if params["transport_meta"]["call_id"].is_null() {
                    "imessage"
                } else {
                    "voice_pstn"
                },
                idempotency_key: key,
                payload: &payload,
            };
            store.record_inbound(&event, came).unwrap();
        };
        let none = json!({});
        // Both came late, after the limit at 100 in the first of them.
        heard("limit", 100, 500, "no calls", none.clone());
        heard("next", 200, 501, "call me", none.clone());
        let edit = json!({"transport_meta": {"message_id": "next", "edited": true}});
        heard("next-edit", 200, 600, "call me!", edit);
        let edit = json!({"transport_meta": {"message_id": "limit", "edited": true}});
        heard("limit-edit", 100, 601, "no calls!", edit);
        heard("photo", 300, 602, "[attachment]", none);
        let late = json!({"idempotency_key": "late-file:limit:0"});
        heard("late", 301, 603, "what the photo says", late);
        let late = json!({"transport_meta": {"message_id": "limit", "late_transcript": true}});
        heard("transcript", 302, 604, "what the voice note says", late);
        let passed_on =
            json!({"transport_meta": {"message_id": "for-kit", "asked_by": {"name": "Kit"}}});
        heard("for-kit", 303, 605, "Kit asks for the key", passed_on);
        // A call counts once, and not for the phone line's note that the agent rang them.
        let call = |id: u64, direction: Option<&str>| json!({"transport_meta": {"call_id": id, "direction": direction}});
        let rang = "[call connected]";
        heard("they-rang", 610, 610, rang, call(1, Some("inbound")));
        heard("on-the-phone", 615, 615, "it's me", call(1, None));
        let rang = "[call connected: you called mum]";
        heard("you-rang", 620, 620, rang, call(2, Some("outbound")));
        // A sender's clock can run ahead, or say nothing.
        heard("ahead", 9_000, 700, "soon?", json!({}));
        heard("timeless", 0, 701, "hm", json!({}));

        let written = store.written_since(100).unwrap();
        let written: Vec<_> = written.iter().map(|w| (w.key.as_str(), w.at_ms)).collect();
        assert_eq!(
            written,
            [
                ("timeless", 701),
                ("ahead", 700),
                ("on-the-phone", 615),
                ("next-edit", 200)
            ]
        );
        let words = store.words_of("next-edit").unwrap();
        assert_eq!(words.as_deref(), Some("call me!"));
    }

    /// Every turn counts them, so none may be opened, however many there are.
    #[test]
    fn messages_are_counted_from_the_index_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let reads: Vec<String> = store
            .read_transaction(|tx| {
                let sql = format!("EXPLAIN {}", written_sql());
                let mut steps = tx.conn().prepare(&sql)?;
                let called = steps.query_map([1], |r| r.get::<_, Option<String>>(5))?;
                Ok(called
                    .filter_map(rusqlite::Result::transpose)
                    .collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        assert!(
            !reads.iter().any(|step| step.starts_with("json_")),
            "{reads:?}"
        );
    }

    /// A database an older build made has no such index until it is opened.
    #[test]
    fn when_someone_last_messaged_is_found_by_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let drop_index = |tx: &crate::store::Tx<'_>| {
            tx.conn().execute_batch("DROP INDEX inbound_activity")?;
            Ok(())
        };
        store.transaction(drop_index).unwrap();
        drop(store);
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let plan: String = store
            .read_transaction(|tx| {
                let sql = format!("EXPLAIN QUERY PLAN {ACTIVITY_SQL}");
                Ok(tx.conn().query_row(&sql, [1], |r| r.get(3))?)
            })
            .unwrap();
        assert!(plan.contains("USING INDEX inbound_activity"), "{plan}");
    }

    #[test]
    fn a_zoned_cron_keeps_local_time_across_daylight_saving() {
        let at = |s: &str| parse_iso8601_utc_ms(s).unwrap();
        let nine_la = CronExpr::parse("CRON_TZ=America/Los_Angeles 0 9 * * *").unwrap();
        assert_eq!(nine_la.as_str(), "CRON_TZ=America/Los_Angeles 0 9 * * *");
        // 9am PST is 17:00Z; after the 8 March jump, 9am PDT is 16:00Z.
        assert_eq!(
            nine_la.next_after(at("2026-03-07T00:00:00Z")),
            Some(at("2026-03-07T17:00:00Z"))
        );
        assert_eq!(
            nine_la.next_after(at("2026-03-07T18:00:00Z")),
            Some(at("2026-03-08T16:00:00Z"))
        );
        // 2:30am doesn't exist on 8 March in Los Angeles: it runs just after the jump.
        let skipped = CronExpr::parse("CRON_TZ=America/Los_Angeles 30 2 * * *").unwrap();
        assert_eq!(
            skipped.next_after(at("2026-03-08T00:00:00Z")),
            Some(at("2026-03-08T10:30:00Z"))
        );
        // Clocks go back at 2am on 1 November: from the second 1:05am (PST, 09:05Z), the next
        // five-minute mark is 1:10am PST, not a time already past in the first hour.
        let often = CronExpr::parse("CRON_TZ=America/Los_Angeles */5 * * * *").unwrap();
        assert_eq!(
            often.next_after(at("2026-11-01T09:05:00Z")),
            Some(at("2026-11-01T09:10:00Z"))
        );
        assert_eq!(
            often.next_after(at("2026-11-01T08:05:00Z")),
            Some(at("2026-11-01T08:10:00Z"))
        );
        assert!(CronExpr::parse("CRON_TZ=Mars/Olympus 0 9 * * *").is_err());
        assert!(ScheduleExpr::parse("CRON_TZ=Europe/London 0 4 * * *").is_ok());
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn iso8601_utc_parse_and_format_roundtrip_and_offsets() {
        let ms = parse_iso8601_utc_ms("2026-12-10T17:00:00Z").unwrap();
        assert_eq!(format_iso8601_utc(ms), "2026-12-10T17:00:00Z");
        let dt = utc_from_ms(ms);
        assert_eq!(
            (
                dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, dt.dow
            ),
            (2026, 12, 10, 17, 0, 0, 4) // Thursday
        );

        // Fractional seconds and non-UTC offsets normalize cleanly to UTC.
        let with_ms = parse_iso8601_utc_ms("2026-12-10T17:00:00.250Z").unwrap();
        assert_eq!(with_ms, ms + 250);
        let with_offset = parse_iso8601_utc_ms("2026-12-10T12:00:00-05:00").unwrap();
        assert_eq!(with_offset, ms);
        let no_secs = parse_iso8601_utc_ms("2026-12-10T17:00Z").unwrap();
        assert_eq!(no_secs, ms);

        // Leap day valid in 2028, invalid in 2026.
        assert!(parse_iso8601_utc_ms("2028-02-29T00:00:00Z").is_ok());
        assert!(parse_iso8601_utc_ms("2026-02-29T00:00:00Z").is_err());
        assert!(parse_iso8601_utc_ms("2026-13-01T00:00:00Z").is_err());
        assert!(parse_iso8601_utc_ms("2026-12-10T25:00:00Z").is_err());
        assert!(parse_iso8601_utc_ms("2026-12-10T17:00:00").is_err());
        assert!(parse_iso8601_utc_ms("1969-12-31T23:59:59Z").is_err());
    }

    #[test]
    fn interval_parser_handles_habit_frontmatter_and_shorthands() {
        assert_eq!(parse_interval_ms("30m"), Some(30 * MS_PER_MINUTE));
        assert_eq!(parse_interval_ms("2h"), Some(2 * MS_PER_HOUR));
        assert_eq!(parse_interval_ms("1d"), Some(MS_PER_DAY));
        assert_eq!(parse_interval_ms("1w"), Some(7 * MS_PER_DAY));
        assert_eq!(parse_interval_ms("every 15m"), Some(15 * MS_PER_MINUTE));
        assert_eq!(parse_interval_ms("every:45m"), Some(45 * MS_PER_MINUTE));
        assert_eq!(
            parse_interval_ms("every_minutes:10"),
            Some(10 * MS_PER_MINUTE)
        );
        assert_eq!(parse_interval_ms("hourly"), Some(MS_PER_HOUR));
        assert_eq!(parse_interval_ms("daily"), Some(MS_PER_DAY));
        assert_eq!(parse_interval_ms("weekly"), Some(7 * MS_PER_DAY));
        assert_eq!(parse_interval_ms("0m"), None);
        assert_eq!(parse_interval_ms("-5m"), None);
        assert_eq!(parse_interval_ms("not-a-cadence"), None);
    }

    #[test]
    fn cron_evaluator_handles_steps_ranges_lists_names_weekdays_and_leap_years() {
        // Every 15 minutes.
        let c = CronExpr::parse("*/15 * * * *").unwrap();
        let t0 = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();
        assert_eq!(
            format_iso8601_utc(c.next_after(t0).unwrap()),
            "2026-12-10T10:15:00Z"
        );
        // Sub-minute timestamp at 10:14:59 advances to 10:15:00.
        let t1 = parse_iso8601_utc_ms("2026-12-10T10:14:59Z").unwrap();
        assert_eq!(
            format_iso8601_utc(c.next_after(t1).unwrap()),
            "2026-12-10T10:15:00Z"
        );

        // Weekdays at 09:30 UTC (2026-12-11 is Friday -> next is Monday 2026-12-14).
        let weekdays = CronExpr::parse("30 9 * * MON-FRI").unwrap();
        let fri_after = parse_iso8601_utc_ms("2026-12-11T09:30:00Z").unwrap();
        assert_eq!(
            format_iso8601_utc(weekdays.next_after(fri_after).unwrap()),
            "2026-12-14T09:30:00Z"
        );

        // Sunday as both 0 and 7 (2026-12-13 is Sunday).
        let sun7 = CronExpr::parse("0 8 * * 7").unwrap();
        let sun0 = CronExpr::parse("0 8 * * 0").unwrap();
        let sat = parse_iso8601_utc_ms("2026-12-12T12:00:00Z").unwrap();
        assert_eq!(sun7.next_after(sat), sun0.next_after(sat));
        assert_eq!(
            format_iso8601_utc(sun7.next_after(sat).unwrap()),
            "2026-12-13T08:00:00Z"
        );

        // Vixie cron OR semantics when BOTH dom and dow are restricted:
        // "0 9 15 * 1" matches EITHER the 15th OR any Monday!
        // Starting Thursday 2026-12-10T10:00:00Z -> next Monday is Dec 14, then Dec 15 (Tuesday)!
        let vixie = CronExpr::parse("0 9 15 * 1").unwrap();
        let thu = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();
        let first = vixie.next_after(thu).unwrap();
        assert_eq!(format_iso8601_utc(first), "2026-12-14T09:00:00Z");
        let second = vixie.next_after(first).unwrap();
        assert_eq!(format_iso8601_utc(second), "2026-12-15T09:00:00Z");

        // Month names + list + range-step + year rollover.
        let complex = CronExpr::parse("5,35 22-23/1 31 DEC *").unwrap();
        let dec31 = parse_iso8601_utc_ms("2026-12-31T23:35:00Z").unwrap();
        assert_eq!(
            format_iso8601_utc(complex.next_after(dec31).unwrap()),
            "2027-12-31T22:05:00Z"
        );

        // Leap day jump across 4 years (2026 -> 2028) and 8 years across century (2096 -> 2104).
        let leap = CronExpr::parse("0 0 29 FEB *").unwrap();
        let y2026 = parse_iso8601_utc_ms("2026-03-01T00:00:00Z").unwrap();
        assert_eq!(
            format_iso8601_utc(leap.next_after(y2026).unwrap()),
            "2028-02-29T00:00:00Z"
        );
        let y2096 = parse_iso8601_utc_ms("2096-03-01T00:00:00Z").unwrap();
        assert_eq!(
            format_iso8601_utc(leap.next_after(y2096).unwrap()),
            "2104-02-29T00:00:00Z"
        );

        // Impossible date (Feb 31) returns None cleanly without hanging.
        let impossible = CronExpr::parse("0 0 31 2 *").unwrap();
        assert_eq!(impossible.next_after(y2026), None);

        // Invalid cron syntax rejected.
        assert!(CronExpr::parse("* * * *").is_err());
        assert!(CronExpr::parse("60 * * * *").is_err());
        assert!(CronExpr::parse("* 24 * * *").is_err());
        assert!(CronExpr::parse("* * 0 * *").is_err());
        assert!(CronExpr::parse("* * * 13 *").is_err());
        assert!(CronExpr::parse("* * * * 8").is_err());
        assert!(CronExpr::parse("*/0 * * * *").is_err());
        assert!(CronExpr::parse("10-5 * * * *").is_err());
    }

    #[test]
    fn schedule_expr_and_habit_next_run_semantics() {
        let now = parse_iso8601_utc_ms("2026-12-10T09:05:00Z").unwrap();
        let cron = ScheduleExpr::parse("0 9 * * *").unwrap();
        // Never run before, today's 09:00 already passed -> due immediately at today 09:00.
        assert_eq!(
            format_iso8601_utc(cron.habit_next_run_ms(None, now).unwrap()),
            "2026-12-10T09:00:00Z"
        );
        // After running at 09:05 -> next is tomorrow 09:00.
        assert_eq!(
            format_iso8601_utc(cron.habit_next_run_ms(Some(now), now).unwrap()),
            "2026-12-11T09:00:00Z"
        );
        // Before 09:00 with no prior run -> waits until today 09:00.
        let early = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
        assert_eq!(
            format_iso8601_utc(cron.habit_next_run_ms(None, early).unwrap()),
            "2026-12-10T09:00:00Z"
        );

        let hb_body = json!({
            "frontmatter": {"schedule": "15m", "status": "active", "lastRun": "2026-12-10T08:00:00Z"}
        });
        assert_eq!(extract_habit_schedule_str(&hb_body).as_deref(), Some("15m"));
        assert_eq!(extract_habit_status(&hb_body), "active");
        assert_eq!(extract_habit_last_run_ms(&hb_body), Some(early));
    }

    #[test]
    fn scheduled_tasks_due_claim_is_idempotent_and_crash_safe() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let t0 = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();

        let one_shot = ScheduledTask {
            id: "rem-1".into(),
            title: "Call Alice".into(),
            prompt: "Remind me to call Alice".into(),
            schedule: format_iso8601_utc(t0),
            next_run_ms: Some(t0),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: Some("teams".into()),
            target_conversation_id: Some("conv-1".into()),
            created_by_session: Some("cli".into()),
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0 - 60_000),
            trust: Some("family".into()),
            machine_id: None,
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for: None,
        };
        store.create_scheduled_task(&one_shot).unwrap();

        let recurring = ScheduledTask {
            id: "rec-1".into(),
            title: "Hourly check".into(),
            prompt: "Check build status".into(),
            schedule: "1h".into(),
            next_run_ms: Some(t0 + 1_000),
            last_run_ms: None,
            enabled: true,
            one_shot: false,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: Some("cli".into()),
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0 - 60_000),
            trust: Some("friend".into()),
            machine_id: None,
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for: None,
        };
        store.create_scheduled_task(&recurring).unwrap();

        // Claim at t0: gets rem-1 first; second claim at t0 gets None (rec-1 not due until t0+1000).
        let c1 = store
            .claim_due_scheduled_task(t0, "claim-a", false, &[])
            .unwrap()
            .unwrap();
        assert_eq!(c1.task.id, "rem-1");
        assert_eq!(c1.task.status, "running");
        assert!(
            store
                .claim_due_scheduled_task(t0, "claim-b", false, &[])
                .unwrap()
                .is_none()
        );

        // A restart before it completes: it is due again, as the same occurrence.
        let reconciled = store.reconcile_interrupted_scheduled_tasks().unwrap();
        assert_eq!(reconciled, vec!["rem-1"]);
        let after = store.get_scheduled_task("rem-1").unwrap().unwrap().body;
        assert_eq!(after.status, "active");
        let again = store
            .claim_due_scheduled_task(t0, "claim-c", false, &[])
            .unwrap()
            .unwrap();
        assert_eq!(again.task.next_run_ms, c1.task.next_run_ms);
        store
            .complete_scheduled_task("rem-1", "claim-c", "completed")
            .unwrap();
        assert!(
            store
                .claim_due_scheduled_task(t0, "claim-c", false, &[])
                .unwrap()
                .is_none()
        );

        // A recurring task keeps its occurrence until the run ends, then moves to the next.
        let c2 = store
            .claim_due_scheduled_task(t0 + 1_000, "claim-d", false, &[])
            .unwrap()
            .unwrap();
        assert_eq!(c2.task.id, "rec-1");
        assert_eq!(c2.task.next_run_ms, Some(t0 + 1_000));
        let rec2 = store.reconcile_interrupted_scheduled_tasks().unwrap();
        assert_eq!(rec2, vec!["rec-1"]);
        let resumed = store
            .claim_due_scheduled_task(t0 + 2_000, "claim-e", false, &[])
            .unwrap()
            .unwrap();
        assert_eq!(resumed.task.next_run_ms, Some(t0 + 1_000));
        let done = store
            .complete_scheduled_task("rec-1", "claim-e", "completed")
            .unwrap()
            .unwrap();
        assert_eq!(done.next_run_ms, Some(t0 + 2_000 + MS_PER_HOUR));
        assert!(
            store
                .claim_due_scheduled_task(t0 + 3_000, "claim-e", false, &[])
                .unwrap()
                .is_none()
        );
        // Fires again at the next hour.
        let c3 = store
            .claim_due_scheduled_task(t0 + 2_000 + MS_PER_HOUR, "claim-f", false, &[])
            .unwrap()
            .unwrap();
        assert_eq!(c3.task.id, "rec-1");
        store
            .complete_scheduled_task("rec-1", "claim-f", "completed")
            .unwrap();
        let cancelled = store.cancel_scheduled_task("rec-1").unwrap();
        assert!(!cancelled.enabled);
        assert_eq!(cancelled.status, "cancelled");

        // One an older version claimed has no occurrence left to go back to, and says so.
        let mut old = one_shot;
        old.id = "old-1".into();
        old.status = "running".into();
        old.next_run_ms = None;
        store.create_scheduled_task(&old).unwrap();
        store.reconcile_interrupted_scheduled_tasks().unwrap();
        let old = store.get_scheduled_task("old-1").unwrap().unwrap().body;
        assert_eq!((old.status.as_str(), old.enabled), ("interrupted", false));
    }

    #[test]
    fn a_claimed_one_shot_retries_only_while_its_claim_holds() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let t0 = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();
        let task = |id: &str, one_shot: bool| ScheduledTask {
            id: id.into(),
            title: "Stretch".into(),
            prompt: "Remind me to stretch".into(),
            schedule: if one_shot {
                format_iso8601_utc(t0)
            } else {
                "1h".into()
            },
            next_run_ms: Some(t0),
            last_run_ms: None,
            enabled: true,
            one_shot,
            target_sense: Some("teams".into()),
            target_conversation_id: Some("conv-1".into()),
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0),
            trust: None,
            machine_id: None,
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for: None,
        };
        store.create_scheduled_task(&task("rem-1", true)).unwrap();

        // Unknown task or a claim it doesn't hold: nothing changes.
        assert!(
            !store
                .retry_scheduled_task("missing", "claim-a", t0)
                .unwrap()
        );
        let claimed = store
            .claim_due_scheduled_task(t0, "claim-a", false, &[])
            .unwrap()
            .unwrap();
        assert!(!store.retry_scheduled_task("rem-1", "claim-x", t0).unwrap());
        assert_eq!(
            store
                .get_scheduled_task("rem-1")
                .unwrap()
                .unwrap()
                .body
                .status,
            "running"
        );

        // Its own claim puts it back in the queue for the retry time, and only then.
        let retry_at = t0 + 60_000;
        assert!(
            store
                .retry_scheduled_task("rem-1", &claimed.claim_token, retry_at)
                .unwrap()
        );
        let queued = store.get_scheduled_task("rem-1").unwrap().unwrap().body;
        assert_eq!(queued.status, "active");
        assert!(queued.enabled);
        assert_eq!(queued.next_run_ms, Some(retry_at));
        assert_eq!(queued.claim_token, None);
        assert!(
            store
                .claim_due_scheduled_task(retry_at - 1, "claim-b", false, &[])
                .unwrap()
                .is_none()
        );
        let again = store
            .claim_due_scheduled_task(retry_at, "claim-b", false, &[])
            .unwrap()
            .unwrap();
        assert_eq!(again.task.id, "rem-1");

        // Cancelled while it ran: an explicit skip, never put back.
        store.cancel_scheduled_task("rem-1").unwrap();
        assert!(
            !store
                .retry_scheduled_task("rem-1", &again.claim_token, retry_at + 60_000)
                .unwrap()
        );
        assert_eq!(
            store
                .get_scheduled_task("rem-1")
                .unwrap()
                .unwrap()
                .body
                .status,
            "cancelled"
        );

        // A recurring task keeps its own cadence instead.
        store.create_scheduled_task(&task("rec-1", false)).unwrap();
        let recurring = store
            .claim_due_scheduled_task(t0, "claim-c", false, &[])
            .unwrap()
            .unwrap();
        assert_eq!(recurring.task.id, "rec-1");
        assert!(
            !store
                .retry_scheduled_task("rec-1", "claim-c", t0 + 60_000)
                .unwrap()
        );
    }

    #[test]
    fn a_finished_runs_receipt_closes_only_a_turn_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for (id, finished, started, expected) in [
            ("done", true, true, "completed"),
            ("unfinished", false, true, "running"),
            ("waiting", true, false, "pending"),
        ] {
            let key = format!("scheduled:{id}:1");
            let event = crate::InboundEvent {
                idempotency_key: &key,
                transport: "scheduler",
                payload: &json!({}),
            };
            store.record_inbound(&event, 1).unwrap();
            if started {
                store.begin_turn(&key, 3, 1).unwrap();
            }
            let receipt = HabitReceipt::new(id, id, "scheduled_task", 1, "completed", 1, "", true);
            store
                .record_scheduled_receipt(&key, &receipt, finished, None)
                .unwrap();
            let turn = store.turn_attempt(&key).unwrap().unwrap();
            assert_eq!(turn.status.as_str(), expected, "{id}");
        }
    }

    #[test]
    fn a_runs_receipt_and_its_closed_turn_are_saved_together_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let key = "habit:pulse:1";
        let event = crate::InboundEvent {
            idempotency_key: key,
            transport: "scheduler",
            payload: &json!({}),
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn(key, 3, 1).unwrap();
        let receipt = HabitReceipt::new("rcpt", "pulse", "habit", 1, "completed", 1, "", true);
        // A second receipt with the same id is refused after the turn was closed.
        store.record_habit_receipt(&receipt).unwrap();
        assert!(store.record_habit_run(key, &receipt, true, None).is_err());
        let turn = store.turn_attempt(key).unwrap().unwrap();
        assert_eq!(turn.status.as_str(), "running");
    }

    #[test]
    fn a_runs_receipt_preserves_early_ending_and_settles_failed_messages_it_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for (index, status) in ["loop_broken", "budget_exceeded", "timed_out"]
            .into_iter()
            .enumerate()
        {
            let failed = format!("failed:{index}");
            store
                .record_inbound(
                    &crate::InboundEvent {
                        idempotency_key: &failed,
                        transport: "cli",
                        payload: &json!({}),
                    },
                    1,
                )
                .unwrap();
            store.begin_turn(&failed, 3, 1).unwrap();
            store.fail_turn(&failed, "interrupted", 3).unwrap();
            let key = format!("scheduled:early-{index}:1");
            store
                .record_inbound(
                    &crate::InboundEvent {
                        idempotency_key: &key,
                        transport: "scheduler",
                        payload: &json!({"read_failed": [&failed]}),
                    },
                    1,
                )
                .unwrap();
            store.begin_turn(&key, 3, 1).unwrap();
            let ended = json!({"status": status, "text": "not finished"});
            let receipt = HabitReceipt::new(
                format!("rcpt-{index}"),
                format!("early-{index}"),
                "scheduled_task",
                1,
                status,
                1,
                "not finished",
                true,
            );
            store
                .record_scheduled_receipt(&key, &receipt, true, Some(&ended))
                .unwrap();
            assert_eq!(store.ended_early(&key).unwrap(), Some(ended));
            assert_eq!(
                store.turn_attempt(&failed).unwrap().unwrap().status,
                crate::TurnStatus::Abandoned
            );
        }
    }

    #[test]
    fn habit_receipts_are_kept_and_listed() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let day1 = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
        let day2 = parse_iso8601_utc_ms("2026-12-11T08:00:00Z").unwrap();

        store
            .record_habit_receipt(&HabitReceipt::new(
                "rcpt-1",
                "morning-check",
                "habit",
                day1,
                "completed",
                2,
                "All clear",
                true,
            ))
            .unwrap();
        store
            .record_habit_receipt(&HabitReceipt::new(
                "rcpt-2",
                "morning-check",
                "habit",
                day1 + 60_000,
                "skipped",
                0,
                "Deferred",
                false,
            ))
            .unwrap();
        store
            .record_habit_receipt(&HabitReceipt::new(
                "rcpt-3",
                "evening-review",
                "habit",
                day1 + 120_000,
                "completed",
                1,
                "Done",
                true,
            ))
            .unwrap();
        store
            .record_habit_receipt(&HabitReceipt::new(
                "rcpt-4",
                "morning-check",
                "habit",
                day2,
                "completed",
                1,
                "Next day",
                true,
            ))
            .unwrap();

        let latest = store
            .latest_habit_receipt("morning-check")
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, "rcpt-4");
    }

    /// Only the machine the messages came in on has them, so any other would find none and end it.
    #[test]
    fn a_wake_for_failed_messages_stays_with_the_machine_they_came_in_on() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        store.set_machine("kitchen").unwrap();
        for id in [format!("{UNANSWERED_WAKE}1"), "wake-1".into()] {
            let task = store.wake_task(id, "Wake".into(), "Look.".into(), "family", 1_000);
            store.create_local_task(&task, None).unwrap();
        }
        store.set_machine("studio").unwrap();
        let claim = || store.claim_due_scheduled_task(1_000, "claim", false, &[]);
        assert_eq!(claim().unwrap().unwrap().task.id, "wake-1");
        assert!(claim().unwrap().is_none());
        store.set_machine("kitchen").unwrap();
        assert_eq!(claim().unwrap().unwrap().task.id, "unanswered-1");
    }
}
