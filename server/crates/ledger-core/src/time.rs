//! Instants, UTC days and report ranges, at the millisecond precision clients send.

use std::fmt;

use chrono::{DateTime, Days, NaiveDate, NaiveTime, SecondsFormat, Utc};
use serde::{Serialize, Serializer};

pub const MILLIS_PER_DAY: i64 = 86_400_000;

/// A UTC instant truncated to whole milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(DateTime<Utc>);

impl Timestamp {
    /// `None` outside the range a calendar date can express.
    pub fn from_millis(millis: i64) -> Option<Self> {
        DateTime::from_timestamp_millis(millis).map(Self)
    }

    /// Accepts RFC 3339 with any offset, as the agent and `price set --from` send it.
    pub fn parse_rfc3339(text: &str) -> Option<Self> {
        let parsed = DateTime::parse_from_rfc3339(text).ok()?;
        Self::from_millis(parsed.timestamp_millis())
    }

    pub fn millis(self) -> i64 {
        self.0.timestamp_millis()
    }

    /// `2026-11-03T10:00:00.000Z`, the format every API response uses.
    pub fn to_iso(self) -> String {
        self.0.to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    pub fn day(self) -> Day {
        Day(self.0.date_naive())
    }

    pub fn checked_add_millis(self, millis: i64) -> Option<Self> {
        self.millis().checked_add(millis).and_then(Self::from_millis)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_iso())
    }
}

/// A calendar day in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Day(NaiveDate);

impl Day {
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Option<Self> {
        NaiveDate::from_ymd_opt(year, month, day).map(Self)
    }

    /// `YYYY-MM-DD`; a date that does not exist, such as `2026-02-30`, is refused.
    pub fn parse(text: &str) -> Option<Self> {
        let well_formed = text.len() == 10 && text.bytes().enumerate().all(|(i, b)| matches!(i, 4 | 7) == (b == b'-'));
        well_formed.then(|| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok().map(Self)).flatten()
    }

    pub fn start(self) -> Timestamp {
        Timestamp(self.0.and_time(NaiveTime::MIN).and_utc())
    }

    pub fn next(self) -> Option<Self> {
        self.0.checked_add_days(Days::new(1)).map(Self)
    }
}

impl fmt::Display for Day {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.format("%Y-%m-%d"))
    }
}

impl Serialize for Day {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// A half-open report range `[from, to)` with `from` strictly before `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    from: Timestamp,
    to: Timestamp,
}

impl TimeRange {
    /// `None` for an empty or inverted range, which the API answers with 400.
    pub fn new(from: Timestamp, to: Timestamp) -> Option<Self> {
        (from < to).then_some(Self { from, to })
    }

    pub fn from(self) -> Timestamp {
        self.from
    }

    pub fn to(self) -> Timestamp {
        self.to
    }

    pub fn contains(self, at: Timestamp) -> bool {
        self.from <= at && at < self.to
    }

    /// A rolled-up day is reported whole when any part of it falls in the range.
    pub fn overlaps_day(self, day: Day) -> bool {
        let start = day.start();
        start < self.to && start.millis() + MILLIS_PER_DAY > self.from.millis()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offsets_and_formats_utc_milliseconds() {
        let at = Timestamp::parse_rfc3339("2026-11-03T12:00:00.5+02:00").unwrap();
        assert_eq!(at.to_iso(), "2026-11-03T10:00:00.500Z");
        assert_eq!(at.day().to_string(), "2026-11-03");
        assert_eq!(Timestamp::parse_rfc3339("2026-11-03"), None);
        assert_eq!(Timestamp::parse_rfc3339("yesterday"), None);
    }

    #[test]
    fn refuses_days_that_do_not_exist() {
        assert_eq!(Day::parse("2026-02-30"), None);
        assert_eq!(Day::parse("2026-2-3"), None);
        assert_eq!(Day::parse("2026-11-04").map(|d| d.to_string()).as_deref(), Some("2026-11-04"));
    }

    #[test]
    fn ranges_are_half_open_and_count_overlapping_days_whole() {
        let day = Day::from_ymd(2026, 11, 3).unwrap();
        let noon = day.start().checked_add_millis(12 * 3_600_000).unwrap();
        let one = noon.checked_add_millis(3_600_000).unwrap();
        assert!(TimeRange::new(noon, noon).is_none());
        assert!(TimeRange::new(one, noon).is_none());
        let range = TimeRange::new(noon, one).unwrap();
        assert!(range.contains(noon) && !range.contains(one));
        assert!(range.overlaps_day(day));
        assert!(!range.overlaps_day(day.next().unwrap()));
        let next_midnight = TimeRange::new(day.next().unwrap().start(), day.next().unwrap().next().unwrap().start());
        assert!(!next_midnight.unwrap().overlaps_day(day));
    }
}
