//! The days memory is kept by: the owner's, so what is written on Tuesday evening in Los Angeles
//! is Tuesday's, though UTC already has Wednesday.

use crate::util::is_day;
use jiff::civil::{Date, DateTime, Time};
use jiff::{Timestamp, ToSpan, tz::TimeZone};

const HOUR_MS: u64 = 3_600_000;

/// When something was written, and the day it is kept under. The day is where its writer was then,
/// so in the owner's zone today the time can fall on the day before or after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Filed {
    pub at_ms: u64,
    pub day: Date,
}

/// Turns times into days, and days into times, in one time zone. UTC until told otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Calendar(TimeZone);

impl Default for Calendar {
    fn default() -> Self {
        Self::new(TimeZone::UTC)
    }
}

impl Calendar {
    pub fn new(zone: TimeZone) -> Self {
        Self(zone)
    }

    pub(crate) fn date(&self, at_ms: u64) -> Date {
        let at = i64::try_from(at_ms).ok();
        let at = at.and_then(|ms| Timestamp::from_millisecond(ms).ok());
        // A time past the calendar's last day falls on it.
        at.map_or(Date::MAX, |at| self.0.to_datetime(at).date())
    }

    /// The day a time falls on, as `YYYY-MM-DD`.
    pub fn day(&self, at_ms: u64) -> String {
        self.date(at_ms).to_string()
    }

    pub fn written(&self, at_ms: u64) -> Filed {
        let day = self.date(at_ms);
        Filed { at_ms, day }
    }

    /// When a text that starts with a day or a time says it was written. A time with a zone is that
    /// moment; a day, or a time without one, keeps the day it says.
    pub(crate) fn stamped(&self, text: &str) -> Option<Filed> {
        let day = day_named(text)?;
        let end = text.find(|c: char| !(c.is_ascii_digit() || "TZ:.+-".contains(c)));
        let stamp = text.get(..end.unwrap_or(text.len()))?;
        let stamp = stamp.trim_end_matches(|c: char| !(c.is_ascii_digit() || c == 'Z'));
        if let Ok(at) = stamp.parse::<Timestamp>() {
            let at_ms = u64::try_from(at.as_millisecond()).ok()?;
            return Some(self.written(at_ms));
        }
        let time = stamp.parse::<DateTime>().map(|said| said.time());
        let at_ms = self.at(day, time.unwrap_or(Time::midnight()))?;
        Some(Filed { at_ms, day })
    }

    /// When the day `text` starts with begins, if it starts with one.
    pub fn start(&self, text: &str) -> Option<u64> {
        self.at(day_named(text)?, Time::midnight())
    }

    /// The last millisecond of the day `text` starts with: a clock change makes some days longer.
    pub fn end(&self, text: &str) -> Option<u64> {
        let next = day_named(text)?.checked_add(1.day()).ok()?;
        self.at(next, Time::midnight())?.checked_sub(1)
    }

    pub(crate) fn noon(&self, text: &str) -> Option<u64> {
        self.at(day_named(text)?, Time::constant(12, 0, 0, 0))
    }

    /// A time skipped by a clock change is the first one after it.
    fn at(&self, day: Date, time: Time) -> Option<u64> {
        let at = self.0.to_timestamp(day.to_datetime(time)).ok()?;
        u64::try_from(at.as_millisecond()).ok()
    }
}

pub(crate) fn day_named(text: &str) -> Option<Date> {
    let day = text.get(..10).filter(|day| is_day(day))?;
    day.parse().ok()
}

/// Whether `day` had begun anywhere in the world at `at_ms`: its first zone is 14 hours ahead of UTC.
pub(crate) fn began_somewhere(day: Date, at_ms: u64) -> bool {
    day <= Calendar::default().date(at_ms.saturating_add(14 * HOUR_MS))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;

    #[test]
    fn a_day_is_as_long_as_the_clocks_make_it() {
        let la = Calendar::new(TimeZone::get("America/Los_Angeles").unwrap());
        for (day, hours) in [("2026-03-08", 23), ("2026-06-09", 24), ("2026-11-01", 25)] {
            let (start, end) = (la.start(day).unwrap(), la.end(day).unwrap());
            assert_eq!(end + 1 - start, hours * HOUR, "{day}");
            for at in [start, la.noon(day).unwrap(), end] {
                assert_eq!(la.day(at), day);
            }
            assert!(la.day(start - 1).as_str() < day && la.day(end + 1).as_str() > day);
        }
        // Midnight itself is skipped here, so the day starts at one.
        let havana = Calendar::new(TimeZone::get("America/Havana").unwrap());
        assert_eq!(
            havana.day(havana.start("2026-03-08").unwrap()),
            "2026-03-08"
        );
    }

    #[test]
    fn a_stamp_keeps_the_day_it_says_and_a_zone_is_a_moment() {
        // Wednesday 10 June 2026, 01:00 in UTC: Tuesday evening in Los Angeles.
        let at = 1_781_053_200_000;
        for (zone, day, midnight) in [
            ("America/Los_Angeles", "2026-06-09", at + 6 * HOUR),
            ("Asia/Tokyo", "2026-06-10", at - 10 * HOUR),
        ] {
            let calendar = Calendar::new(TimeZone::get(zone).unwrap());
            for moment in [
                "2026-06-10T01:00:00.000Z",
                "2026-06-10T01:00Z: rang",
                "2026-06-10T03:00:00+02:00 rang",
                "2026-06-10T01:00:00Z** rang",
                "2026-06-10T01:00:00Z] rang",
                "2026-06-10T01:00Z - rang",
                "2026-06-10T01:00Z—rang",
            ] {
                let said = calendar.stamped(moment).unwrap();
                assert_eq!(
                    (said.at_ms, said.day.to_string().as_str()),
                    (at, day),
                    "{moment}"
                );
            }
            for (local, hours) in [
                ("2026-06-10", 0),
                ("2026-06-10: rang", 0),
                ("2026-06-10** rang", 0),
                ("2026-06-10-visit", 0),
                ("2026-06-10T03:00:00 rang", 3),
                ("2026-06-10T03:00", 3),
            ] {
                let said = calendar.stamped(local).unwrap();
                assert_eq!(said.at_ms, midnight + hours * HOUR, "{local}");
                assert_eq!(said.day.to_string(), "2026-06-10", "{local}");
            }
        }
    }

    #[test]
    fn a_day_begins_first_fourteen_hours_before_utc() {
        let day = day_named("2026-06-10").unwrap();
        let noon = Calendar::default().noon("2026-06-10").unwrap();
        assert!(!began_somewhere(day, noon - 26 * HOUR - 1));
        assert!(began_somewhere(day, noon - 26 * HOUR));
        assert!(began_somewhere(day, u64::MAX) && !began_somewhere(day, 0));
    }

    #[test]
    fn only_a_real_day_is_one() {
        let utc = Calendar::default();
        assert_eq!(utc.start("2026-01-01 and more"), Some(1_767_225_600_000));
        for text in [
            "2026-13-01",
            "2026-02-30",
            "2026-1-1",
            "",
            "20260101xx",
            "1960-01-01",
        ] {
            assert_eq!(utc.start(text), None, "{text}");
        }
        assert_eq!(utc.day(0), "1970-01-01");
        assert!(!utc.day(u64::MAX).is_empty());
    }
}
