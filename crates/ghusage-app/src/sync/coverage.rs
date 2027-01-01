/// Filters coverage records for the current sync mode.
///
/// Records from a
/// public-only sync do not cover private data, so they are ignored unless
/// the current mode is public-only too. Commit records without
/// older generations are ignored and fetched again.
#[must_use]
pub fn applicable_coverage(records: Vec<CoverageRecord>, public_only: bool) -> Vec<CoverageRecord> {
    records
        .into_iter()
        .filter(|r| public_only || r.scope.visibility == CoverageVisibility::All)
        .filter(|r| match r.kind {
            DataKind::Commits => r.scope.generation == CoverageGeneration::CommitsListingSearchV1,
            DataKind::PullRequests => r.scope.generation == CoverageGeneration::PullRequestsV2,
            DataKind::Issues => r.scope.generation == CoverageGeneration::IssuesV1,
        })
        .collect()
}

/// Ranges of `kind` that need fetching for `period`.
#[must_use]
pub fn ranges_to_fetch(
    records: &[CoverageRecord],
    kind: DataKind,
    opts: &SyncOptions,
) -> Vec<Period> {
    if opts.full {
        return vec![opts.period];
    }
    let overlap = match kind {
        DataKind::Commits => opts.overlap,
        DataKind::PullRequests | DataKind::Issues => opts.updated_overlap,
    };
    let summary = coverage::summarize(records, kind, opts.period.start, opts.period.end);
    widen_and_merge(
        summary.gaps().map(|g| (g.start, g.end)),
        opts.period.start,
        |start| start - overlap,
    )
    .into_iter()
    .filter_map(|(s, e)| Period::new(s, e).ok())
    .collect()
}

/// Moves each gap's start back with `widen`, but not before `floor`, then
/// sorts the ranges and joins those that overlap or touch.
fn widen_and_merge<T: Ord + Copy>(
    gaps: impl Iterator<Item = (T, T)>,
    floor: T,
    widen: impl Fn(T) -> T,
) -> Vec<(T, T)> {
    let mut ranges: Vec<(T, T)> = gaps
        .map(|(start, end)| (widen(start).max(floor), end))
        .collect();
    ranges.sort();
    let mut merged: Vec<(T, T)> = Vec::new();
    for (s, e) in ranges {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

#[cfg(test)]
mod range_tests {
    use super::*;
    use ghusage_core::time::{Zone, parse_bound};

    // Known bug: a period starting less than the overlap after
    // `Timestamp::MIN` panics instead of being clipped to the period.
    #[test]
    #[should_panic(expected = "subtracting signed duration from timestamp overflowed")]
    fn a_period_at_the_earliest_timestamp_panics() {
        let now: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
        let since = "-009999-01-02T01:59:59Z";
        let start = parse_bound(since, &Zone::utc(), false, now).unwrap();
        let opts = SyncOptions::new(Period::new(start, now).unwrap(), now);
        drop(ranges_to_fetch(&[], DataKind::Commits, &opts));
    }
}

#[cfg(kani)]
mod range_proofs {
    use super::*;

    // One harness per gap count: a symbolic count makes the sort far too
    // expensive for the solver.
    fn check<const N: usize>() {
        let start: u8 = kani::any();
        let end: u8 = kani::any();
        let overlap: u8 = kani::any();
        let gaps: [(u8, u8); N] = kani::any();
        for (s, e) in gaps {
            kani::assume(start <= s && s < e && e <= end);
        }

        let ranges = widen_and_merge(gaps.into_iter(), start, |s| s.saturating_sub(overlap));

        for (s, e) in gaps {
            assert!(ranges.iter().any(|r| r.0 <= s && e <= r.1));
        }
        for &(s, e) in &ranges {
            assert!(start <= s && s < e && e <= end);
        }
        for pair in ranges.windows(2) {
            assert!(pair[0].1 < pair[1].0);
        }
        kani::cover!(ranges.len() == N);
        kani::cover!(N > 1 && ranges.len() == 1);
        kani::cover!(N > 1 && gaps[1].0 < gaps[0].0 && ranges.len() == 1);
    }

    #[kani::proof]
    #[kani::unwind(3)]
    fn ranges_of_one_gap() {
        check::<1>();
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn ranges_of_two_gaps() {
        check::<2>();
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn ranges_of_three_gaps() {
        check::<3>();
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn ranges_of_four_gaps() {
        check::<4>();
    }
}
