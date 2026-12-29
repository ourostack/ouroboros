//! The days memory is kept by: the owner's, so what is written on Tuesday evening in Los Angeles
//! is Tuesday's, though UTC already has Wednesday.

use crate::util::is_day;
use jiff::civil::{Date, Time};
use jiff::{Timestamp, ToSpan, tz::TimeZone};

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
        let at = at.unwrap_or(Timestamp::MAX);
        self.0.to_datetime(at).date()
    }

    /// The day a time falls on, as `YYYY-MM-DD`.
    pub fn day(&self, at_ms: u64) -> String {
        self.date(at_ms).to_string()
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

fn day_named(text: &str) -> Option<Date> {
    let day = text.get(..10).filter(|day| is_day(day))?;
    day.parse().ok()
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
