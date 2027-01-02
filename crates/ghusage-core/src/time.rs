//! Periods, time zones and calendar buckets backed by Jiff.

use jiff::{SignedDuration, Timestamp, ToSpan, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};
use std::fmt;

/// A time zone used to interpret report dates and calendar buckets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zone(pub TimeZone);

impl Zone {
    /// Creates the UTC time zone.
    #[must_use]
    pub const fn utc() -> Self {
        Self(TimeZone::UTC)
    }

    /// Parses an IANA time zone name.
    ///
    /// # Errors
    ///
    /// Returns [`TimeError::UnknownZone`] when the name is not recognized.
    pub fn parse(name: &str) -> Result<Self, TimeError> {
        TimeZone::get(name.trim())
            .map(Self)
            .map_err(|_| TimeError::UnknownZone(name.to_string()))
    }

    /// Resolves an explicit zone, the `TZ` environment variable, or the system zone.
    ///
    /// # Errors
    ///
    /// Returns an error only when the explicitly supplied zone is unknown.
    pub fn resolve(explicit: Option<&str>) -> Result<Self, TimeError> {
        if let Some(name) = explicit {
            return Self::parse(name);
        }
        if let Ok(tz) = std::env::var("TZ")
            && let Ok(z) = Self::parse(tz.trim_start_matches(':'))
        {
            return Ok(z);
        }
        if let Ok(name) = iana_time_zone::get_timezone()
            && let Ok(z) = Self::parse(&name)
        {
            return Ok(z);
        }
        Ok(Self::utc())
    }

    /// Returns the IANA name, or `UTC` when the zone has no IANA name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.0.iana_name().unwrap_or("UTC")
    }

    /// Returns the date whose day, from [`Zone::start_of_day`] up to the next
    /// day's start, contains the instant.
    ///
    /// This is the wall-clock date except in a fold across midnight, where the
    /// repeated end of the previous day lies after the next day has begun.
    #[must_use]
    pub fn local_date(&self, t: Timestamp) -> Date {
        let date = self.0.to_datetime(t).date();
        match date.tomorrow() {
            Ok(next) if self.start_of_day(next) <= t => next,
            _ => date,
        }
    }

    /// Jiff's compatible disambiguation advances through a midnight gap and
    /// selects the earlier occurrence in a fold.
    ///
    /// # Panics
    ///
    /// Panics if the date cannot be represented in this time zone.
    #[must_use]
    pub fn start_of_day(&self, date: Date) -> Timestamp {
        self.try_start_of_day(date).expect("valid calendar date")
    }

    fn try_start_of_day(&self, date: Date) -> Option<Timestamp> {
        self.0
            .to_ambiguous_timestamp(date.to_datetime(jiff::civil::Time::midnight()))
            .compatible()
            .ok()
    }

    /// Formats an instant using a Jiff strftime pattern in this zone.
    #[must_use]
    pub fn format(&self, t: Timestamp, fmt: &str) -> String {
        t.to_zoned_datetime(self.0.clone())
            .strftime(fmt)
            .to_string()
    }

    /// Formats an instant as RFC 3339 with this zone's offset.
    #[must_use]
    pub fn rfc3339(&self, t: Timestamp) -> String {
        self.format(t, "%Y-%m-%dT%H:%M:%S%.f%:z")
    }
}

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Errors produced while resolving time zones and period boundaries.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimeError {
    /// The requested time zone name is not recognized.
    #[error("unknown time zone: {0}")]
    UnknownZone(String),
    /// A period boundary could not be parsed.
    #[error(
        "invalid date or time: {0} (use YYYY-MM-DD, RFC 3339, today, yesterday, or Nd/Nw/Nm/Ny)"
    )]
    InvalidBound(String),
    /// The start of a period is not before its end.
    #[error("empty period: start {start} is not before end {end}")]
    EmptyPeriod {
        /// Supplied start boundary.
        start: String,
        /// Supplied end boundary.
        end: String,
    },
}

/// A half-open interval between two instants.
/// Calendar unit used to partition a period into report buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Period {
    /// Inclusive start instant.
    pub start: Timestamp,
    /// Exclusive end instant.
    pub end: Timestamp,
}

impl Period {
    /// Creates a non-empty half-open time period.
    ///
    /// # Errors
    ///
    /// Returns [`TimeError::EmptyPeriod`] when `start` is not before `end`.
    pub fn new(start: Timestamp, end: Timestamp) -> Result<Self, TimeError> {
        if start >= end {
            return Err(TimeError::EmptyPeriod {
                start: start.to_string(),
                end: end.to_string(),
            });
        }
        Ok(Self { start, end })
    }
    /// Whether the instant lies inside this half-open interval.
    #[must_use]
    pub fn contains(&self, t: Timestamp) -> bool {
        self.start <= t && t < self.end
    }
    /// Whether this interval shares any instants with another interval.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.start < other.end && other.start < self.end
    }
    /// Returns the elapsed duration of this interval.
    #[must_use]
    pub fn duration(&self) -> SignedDuration {
        self.end.duration_since(self.start)
    }
    /// Returns the first and last local date covered by the period.
    ///
    /// # Panics
    ///
    /// Panics if subtracting one nanosecond from the end is out of range.
    #[must_use]
    pub fn local_dates(&self, zone: &Zone) -> (Date, Date) {
        let last = self
            .end
            .checked_sub(SignedDuration::from_nanos(1))
            .expect("period end is representable");
        (zone.local_date(self.start), zone.local_date(last))
    }
}

/// The starts of the local days around a period, for finding the
/// [`Zone::local_date`] of many instants without converting each one.
#[derive(Debug, Clone)]
pub struct DayIndex {
    zone: Zone,
    starts: Vec<Timestamp>,
    dates: Vec<Date>,
}

impl DayIndex {
    /// Indexes the local days of the period, with one extra day on each side.
    #[must_use]
    pub fn new(zone: &Zone, period: Period) -> Self {
        let (first, last) = period.local_dates(zone);
        let first = first.yesterday().unwrap_or(first);
        let last = last.tomorrow().and_then(Date::tomorrow).unwrap_or(last);
        let mut starts = Vec::new();
        let mut dates = Vec::new();
        let mut date = first;
        while date <= last {
            let Some(start) = zone.try_start_of_day(date) else {
                break;
            };
            starts.push(start);
            dates.push(date);
            match date.tomorrow() {
                Ok(next) => date = next,
                Err(_) => break,
            }
        }
        Self {
            zone: zone.clone(),
            starts,
            dates,
        }
    }

    /// Returns the same date as [`Zone::local_date`].
    #[must_use]
    pub fn local_date(&self, t: Timestamp) -> Date {
        enclosing(&self.starts, &t).map_or_else(|| self.zone.local_date(t), |i| self.dates[i - 1])
    }
}

/// For ascending `starts`, returns `i` with `starts[i - 1] <= t < starts[i]`,
/// or `None` when `t` lies outside them.
fn enclosing<T: Ord>(starts: &[T], t: &T) -> Option<usize> {
    let i = starts.partition_point(|start| start <= t);
    (i != 0 && i != starts.len()).then_some(i)
}

/// Calendar unit used to partition a period into report buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Granularity {
    /// One calendar day per bucket.
    Day,
    /// One ISO week per bucket.
    Week,
    /// One calendar month per bucket.
    Month,
    /// One calendar year per bucket.
    Year,
}

impl Granularity {
    /// Returns the bucket's first date.
    ///
    /// # Panics
    ///
    /// Panics when the bucket start would be outside Jiff's supported date range.
    #[must_use]
    pub fn bucket_start(self, date: Date) -> Date {
        match self {
            Self::Day => date,
            Self::Week => date
                .checked_sub(i64::from(date.weekday().to_monday_zero_offset()).days())
                .expect("date in range"),
            Self::Month => Date::new(date.year(), date.month(), 1).expect("day 1 exists"),
            Self::Year => Date::new(date.year(), 1, 1).expect("January 1 exists"),
        }
    }
    /// Returns the first date after the bucket.
    ///
    /// # Panics
    ///
    /// Panics when the next bucket would be outside Jiff's supported date range.
    #[must_use]
    pub fn next(self, start: Date) -> Date {
        match self {
            Self::Day => start.checked_add(1.days()).expect("date in range"),
            Self::Week => start.checked_add(7.days()).expect("date in range"),
            Self::Month => start.checked_add(1.months()).expect("date in range"),
            Self::Year => start.checked_add(1.years()).expect("date in range"),
        }
    }
    /// Formats the bucket start as a day, ISO week, month, or year label.
    #[must_use]
    pub fn label(self, start: Date) -> String {
        match self {
            Self::Day => start.strftime("%Y-%m-%d").to_string(),
            Self::Week => {
                let w = start.iso_week_date();
                format!("{}-W{:02}", w.year(), w.week())
            }
            Self::Month => start.strftime("%Y-%m").to_string(),
            Self::Year => start.strftime("%Y").to_string(),
        }
    }
}

/// A calendar bucket clipped to the requested period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bucket {
    /// Local date identifying the calendar bucket.
    pub key: Date,
    /// Human-readable bucket label.
    pub label: String,
    /// Inclusive instant at the start of the clipped bucket.
    pub start: Timestamp,
    /// Exclusive instant at the end of the clipped bucket.
    pub end: Timestamp,
}

/// Splits a period into calendar buckets in the selected time zone.
#[must_use]
pub fn buckets(period: Period, zone: &Zone, gran: Granularity) -> Vec<Bucket> {
    let (first, _) = period.local_dates(zone);
    let mut key = gran.bucket_start(first);
    let mut out = Vec::new();
    loop {
        let next = gran.next(key);
        let b_start = zone.start_of_day(key).max(period.start);
        let b_end = zone.start_of_day(next).min(period.end);
        if b_start >= period.end {
            break;
        }
        if b_start < b_end {
            out.push(Bucket {
                key,
                label: gran.label(key),
                start: b_start,
                end: b_end,
            });
        }
        key = next;
    }
    out
}

/// Returns the calendar bucket key for an instant.
#[must_use]
pub fn bucket_key(t: Timestamp, zone: &Zone, gran: Granularity) -> Date {
    gran.bucket_start(zone.local_date(t))
}

/// Parses a timestamp, calendar date, relative date, or duration bound.
///
/// # Errors
///
/// Returns [`TimeError::InvalidBound`] when the input cannot be resolved.
pub fn parse_bound(
    s: &str,
    zone: &Zone,
    is_end: bool,
    now: Timestamp,
) -> Result<Timestamp, TimeError> {
    let s = s.trim();
    let err = || TimeError::InvalidBound(s.to_string());
    if let Ok(t) = s.parse::<Timestamp>() {
        return Ok(t);
    }
    let today = zone.local_date(now);
    let date = if s.eq_ignore_ascii_case("today") {
        Some(today)
    } else if s.eq_ignore_ascii_case("yesterday") {
        Some(today.checked_sub(1.days()).map_err(|_| err())?)
    } else {
        s.parse::<Date>().ok()
    };
    if let Some(d) = date {
        let d = if is_end {
            d.checked_add(1.days()).map_err(|_| err())?
        } else {
            d
        };
        return Ok(zone.start_of_day(d));
    }
    if is_end || s.len() < 2 {
        return Err(err());
    }
    let (num, unit) = s.split_at(s.len() - 1);
    let n: i64 = num.parse().map_err(|_| err())?;
    if n <= 0 {
        return Err(err());
    }
    let start = match unit {
        "d" => today.checked_sub((n - 1).days()),
        "w" => Granularity::Week
            .bucket_start(today)
            .checked_sub((7 * (n - 1)).days()),
        "m" => Granularity::Month
            .bucket_start(today)
            .checked_sub((n - 1).months()),
        "y" => Granularity::Year
            .bucket_start(today)
            .checked_sub((n - 1).years()),
        _ => return Err(err()),
    }
    .map_err(|_| err())?;
    Ok(zone.start_of_day(start))
}

/// Resolves a report period from optional user supplied boundaries.
///
/// # Errors
///
/// Returns a time error when either boundary is invalid or the period is empty.
pub fn resolve_period(
    since: Option<&str>,
    until: Option<&str>,
    default_since: &str,
    zone: &Zone,
    now: Timestamp,
) -> Result<Period, TimeError> {
    let start = parse_bound(since.unwrap_or(default_since), zone, false, now)?;
    let end = match until {
        Some(u) => parse_bound(u, zone, true, now)?,
        None => now,
    };
    Period::new(start, end)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn utc(s: &str) -> Timestamp {
        s.parse().unwrap()
    }
    fn date(s: &str) -> Date {
        s.parse().unwrap()
    }
    #[test]
    fn tokyo_day_boundary() {
        let z = Zone::parse("Asia/Tokyo").unwrap();
        assert_eq!(
            z.local_date(utc("2026-11-20T14:59:59Z")),
            date("2026-11-20")
        );
        assert_eq!(
            z.local_date(utc("2026-11-20T15:00:00Z")),
            date("2026-11-21")
        );
        assert_eq!(
            z.start_of_day(date("2026-11-21")),
            utc("2026-11-20T15:00:00Z")
        );
    }
    #[test]
    fn dst_days_have_23_and_25_hours() {
        let z = Zone::parse("America/New_York").unwrap();
        let p = Period::new(
            z.start_of_day(date("2026-03-07")),
            z.start_of_day(date("2026-03-10")),
        )
        .unwrap();
        let hours: Vec<i64> = buckets(p, &z, Granularity::Day)
            .iter()
            .map(|b| b.end.duration_since(b.start).as_secs() / 3600)
            .collect();
        assert_eq!(hours, vec![24, 23, 24]);
        let p = Period::new(
            z.start_of_day(date("2026-10-31")),
            z.start_of_day(date("2026-11-03")),
        )
        .unwrap();
        let hours: Vec<i64> = buckets(p, &z, Granularity::Day)
            .iter()
            .map(|b| b.end.duration_since(b.start).as_secs() / 3600)
            .collect();
        assert_eq!(hours, vec![24, 25, 24]);
    }
    #[test]
    fn parse_bounds() {
        let now = utc("2026-11-21T03:00:00Z");
        let z = Zone::parse("Asia/Tokyo").unwrap();
        assert_eq!(
            parse_bound("2026-11-01", &z, false, now).unwrap(),
            utc("2026-10-31T15:00:00Z")
        );
        assert_eq!(
            parse_bound("7d", &z, false, now).unwrap(),
            utc("2026-11-14T15:00:00Z")
        );
        assert!(parse_bound("7d", &z, true, now).is_err());
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn enclosing_finds_the_interval_of_ascending_starts() {
        let all: [i64; 5] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= all.len());
        let starts = &all[..len];
        // Equal neighbours occur when a zone skips a whole day.
        kani::assume(starts.is_sorted());
        let t: i64 = kani::any();

        match enclosing(starts, &t) {
            Some(i) => {
                assert!(i >= 1 && i < len);
                assert!(starts[i - 1] <= t && t < starts[i]);
            }
            None => assert!(len == 0 || t < starts[0] || t >= starts[len - 1]),
        }
        kani::cover!(enclosing(starts, &t).is_some());
        kani::cover!(len == all.len() && enclosing(starts, &t).is_none());
        kani::cover!(len >= 3 && starts[1] == starts[2] && enclosing(starts, &t) == Some(3));
    }
}
