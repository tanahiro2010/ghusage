//! How much of a period a sync has yet to fetch, and whether that is enough
//! to ask before the sync starts.

use std::collections::BTreeSet;

use ghusage_core::coverage::{self, CoverageRecord, DataKind};
use ghusage_core::time::{Period, Zone};
use jiff::Timestamp;
use jiff::civil::Date;

use crate::error::{AppError, Result};
use crate::session::{self, SessionConfig};
use crate::{paths, sync};

/// A sync with more days than this not fetched yet asks before it starts.
pub const THRESHOLD_DAYS: u64 = 90;

/// Requests assumed per day not fetched yet. A 30-day first sync of an
/// active account (83 pull requests, 690 commits, 19 issues) sent 279
/// requests, about 10 a day.
pub const REQUESTS_PER_DAY: u64 = 10;

/// The days of a period that a sync has yet to fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LargeSync {
    /// First local date not fetched yet.
    pub first: Date,
    /// Last local date not fetched yet.
    pub last: Date,
    /// Local dates not fetched yet; days already fetched in between are
    /// not counted.
    pub days: u64,
}

impl LargeSync {
    /// [`REQUESTS_PER_DAY`] for each day, rounded up to a hundred.
    #[must_use]
    pub const fn estimated_requests(&self) -> u64 {
        self.days.saturating_mul(REQUESTS_PER_DAY).div_ceil(100) * 100
    }
}

/// The days of `period` that no data kind has completely fetched yet (all
/// of them with `full`), when there are more than [`THRESHOLD_DAYS`]. Time
/// after `now` has nothing to fetch yet and is not counted.
#[must_use]
pub fn unfetched(
    records: &[CoverageRecord],
    period: Period,
    full: bool,
    zone: &Zone,
    now: Timestamp,
) -> Option<LargeSync> {
    let gaps: Vec<Period> = if full {
        vec![period]
    } else {
        DataKind::ALL
            .iter()
            .flat_map(|k| {
                coverage::summarize(records, *k, period.start, period.end)
                    .gaps()
                    .filter_map(|g| Period::new(g.start, g.end).ok())
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let mut dates = BTreeSet::new();
    for gap in gaps {
        let Ok(gap) = Period::new(gap.start, gap.end.min(now)) else {
            continue;
        };
        let (mut day, last) = gap.local_dates(zone);
        while day <= last {
            dates.insert(day);
            let Ok(next) = day.tomorrow() else { break };
            day = next;
        }
    }
    let days = dates.len() as u64;
    if days <= THRESHOLD_DAYS {
        return None;
    }
    Some(LargeSync {
        first: *dates.first()?,
        last: *dates.last()?,
        days,
    })
}

/// [`unfetched`] for the cache of `cfg`, read without contacting GitHub.
/// Nothing cached means nothing fetched; a missing cache is not created.
pub fn check(
    cfg: &SessionConfig,
    period: Period,
    full: bool,
    zone: &Zone,
) -> Result<Option<LargeSync>> {
    let cached = cfg.no_cache
        || paths::resolve_data_dir(cfg.data_dir.clone())
            .is_some_and(|d| paths::db_path(&d.path).is_file());
    let records = if cached {
        let (store, _) = session::open_store(cfg)?;
        match sync::cached_subject(&store, cfg.user.as_deref()) {
            Ok((subject, _)) => {
                sync::applicable_coverage(store.coverage(&subject.login)?, cfg.public_only)
            }
            Err(AppError::Other(_)) => Vec::new(),
            Err(e) => return Err(e),
        }
    } else {
        Vec::new()
    };
    Ok(unfetched(&records, period, full, zone, Timestamp::now()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghusage_core::coverage::{
        CoverageGeneration, CoverageScope, CoverageStatus, CoverageVisibility,
    };

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn now() -> Timestamp {
        at("2025-01-01T00:00:00Z")
    }

    fn period(start: &str, end: &str) -> Period {
        Period::new(at(start), at(end)).unwrap()
    }

    fn complete(kind: DataKind, start: &str, end: &str) -> CoverageRecord {
        CoverageRecord {
            kind,
            start: at(start),
            end: at(end),
            status: CoverageStatus::Complete,
            scope: CoverageScope {
                visibility: CoverageVisibility::All,
                generation: CoverageGeneration::PullRequestsV2,
            },
            description: String::new(),
            reason: None,
            recorded_at: at(end),
        }
    }

    #[test]
    fn a_first_sync_over_ninety_days_is_large() {
        let p = period("2024-01-01T00:00:00Z", "2024-04-01T00:00:00Z");
        let large = unfetched(&[], p, false, &Zone::utc(), now()).unwrap();
        assert_eq!(large.days, 91);
        assert_eq!(large.first.to_string(), "2024-01-01");
        assert_eq!(large.last.to_string(), "2024-03-31");
        assert_eq!(large.estimated_requests(), 1000);
    }

    #[test]
    fn ninety_days_are_not_large() {
        let p = period("2024-01-01T00:00:00Z", "2024-03-31T00:00:00Z");
        assert_eq!(unfetched(&[], p, false, &Zone::utc(), now()), None);
    }

    #[test]
    fn days_every_kind_fetched_are_not_counted() {
        let p = period("2024-01-01T00:00:00Z", "2024-07-01T00:00:00Z");
        let fetched: Vec<CoverageRecord> = DataKind::ALL
            .iter()
            .map(|k| complete(*k, "2024-02-01T00:00:00Z", "2024-07-01T00:00:00Z"))
            .collect();
        assert_eq!(unfetched(&fetched, p, false, &Zone::utc(), now()), None);
        // Missing for one kind is still missing.
        let large = unfetched(&fetched[1..], p, false, &Zone::utc(), now()).unwrap();
        assert_eq!(large.days, 182);
        // `--full` fetches everything again.
        let large = unfetched(&fetched, p, true, &Zone::utc(), now()).unwrap();
        assert_eq!(large.days, 182);
    }

    #[test]
    fn days_are_local_dates() {
        // 90 days in UTC touch 91 dates in Tokyo.
        let p = period("2024-01-01T00:00:00Z", "2024-03-31T00:00:00Z");
        assert_eq!(unfetched(&[], p, false, &Zone::utc(), now()), None);
        let tokyo = Zone::parse("Asia/Tokyo").unwrap();
        let large = unfetched(&[], p, false, &tokyo, now()).unwrap();
        assert_eq!(large.days, 91);
        assert_eq!(large.last.to_string(), "2024-03-31");
    }

    #[test]
    fn days_that_have_not_happened_are_not_counted() {
        let p = period("2024-01-01T00:00:00Z", "2030-01-01T00:00:00Z");
        let fetched: Vec<CoverageRecord> = DataKind::ALL
            .iter()
            .map(|k| complete(*k, "2024-01-01T00:00:00Z", "2024-12-31T12:00:00Z"))
            .collect();
        assert_eq!(unfetched(&fetched, p, false, &Zone::utc(), now()), None);
        // `--full` fetches up to today again.
        let large = unfetched(&fetched, p, true, &Zone::utc(), now()).unwrap();
        assert_eq!(large.days, 366);
        assert_eq!(large.last.to_string(), "2024-12-31");
    }
}
