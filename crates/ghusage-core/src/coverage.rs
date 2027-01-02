//! Data coverage: how completely a kind of data was fetched for a time range.
//!
//! Incomplete fetches are never reported as complete. A `Complete` record
//! always carries a scope describing exactly what was fetched.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Completeness state of a fetched data range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageStatus {
    /// All records in the requested range were fetched.
    Complete,
    /// Some, but not all, of the requested range was fetched.
    Partial,
    /// The source does not provide this kind of data.
    NotAvailable,
    /// No sync has fetched this range yet.
    NotYetSynced,
    /// The stored status is not recognized.
    Unknown,
}

impl CoverageStatus {
    /// Returns the stable serialized status name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::NotAvailable => "not_available",
            Self::NotYetSynced => "not_yet_synced",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a serialized status name, returning `Unknown` for other values.
    #[must_use]
    pub fn parse(s: &str) -> Self {
        match s {
            "complete" => Self::Complete,
            "partial" => Self::Partial,
            "not_available" => Self::NotAvailable,
            "not_yet_synced" => Self::NotYetSynced,
            _ => Self::Unknown,
        }
    }

    /// Whether every part of the range is known to be covered.
    #[must_use]
    pub fn is_complete(self) -> bool {
        self == Self::Complete
    }

    /// Combines statuses of parts into the status of the whole. The whole is
    /// complete only when every part is complete.
    pub fn combine<I: IntoIterator<Item = Self>>(parts: I) -> Self {
        let mut iter = parts.into_iter();
        let Some(first) = iter.next() else {
            return Self::NotYetSynced;
        };
        let mut all_same = true;
        for s in iter {
            if s != first {
                all_same = false;
            }
        }
        if all_same { first } else { Self::Partial }
    }
}

/// A kind of data whose coverage is tracked per time range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataKind {
    /// Commits authored by the subject.
    Commits,
    /// Pull requests involving the subject and their internal activity.
    PullRequests,
    /// Issues involving the subject.
    Issues,
}

/// Visibility scope of a synchronization generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageVisibility {
    /// Data fetched from all repositories available to the account.
    All,
    /// Data fetched from public repositories only.
    PublicOnly,
}

/// Fetch implementation used to produce a coverage record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageGeneration {
    /// A legacy scope whose completeness cannot be established.
    LegacyUnusable,
    /// Commit data fetched using the listing and search strategy.
    CommitsListingSearchV1,
    /// Pull request data found only through `involves:` and `reviewed-by:`
    /// searches, before merged pull requests in the subject's own
    /// repositories were searched as well. No longer covers a period.
    PullRequestsV1,
    /// Pull request data fetched using the current sync strategy.
    PullRequestsV2,
    /// Issue data fetched using the current sync strategy.
    IssuesV1,
}

/// Repository visibility and fetch generation associated with coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CoverageScope {
    /// Whether the sync included private repositories.
    pub visibility: CoverageVisibility,
    /// The versioned fetch strategy used by the sync.
    pub generation: CoverageGeneration,
}

impl CoverageScope {
    /// Returns the stable scope label stored in the cache.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match (self.visibility, self.generation) {
            (CoverageVisibility::All, CoverageGeneration::LegacyUnusable) => "legacy_unusable",
            (CoverageVisibility::PublicOnly, CoverageGeneration::LegacyUnusable) => {
                "legacy_unusable_public_only"
            }
            (CoverageVisibility::All, CoverageGeneration::CommitsListingSearchV1) => "commits_v1",
            (CoverageVisibility::PublicOnly, CoverageGeneration::CommitsListingSearchV1) => {
                "commits_v1_public_only"
            }
            (CoverageVisibility::All, CoverageGeneration::PullRequestsV1) => "pull_requests_v1",
            (CoverageVisibility::PublicOnly, CoverageGeneration::PullRequestsV1) => {
                "pull_requests_v1_public_only"
            }
            (CoverageVisibility::All, CoverageGeneration::PullRequestsV2) => "pull_requests_v2",
            (CoverageVisibility::PublicOnly, CoverageGeneration::PullRequestsV2) => {
                "pull_requests_v2_public_only"
            }
            (CoverageVisibility::All, CoverageGeneration::IssuesV1) => "issues_v1",
            (CoverageVisibility::PublicOnly, CoverageGeneration::IssuesV1) => {
                "issues_v1_public_only"
            }
        }
    }
}

impl From<&str> for CoverageScope {
    fn from(_: &str) -> Self {
        Self {
            visibility: CoverageVisibility::All,
            generation: CoverageGeneration::LegacyUnusable,
        }
    }
}

impl DataKind {
    /// All coverage kinds in stable declaration order.
    pub const ALL: [Self; 3] = [Self::Commits, Self::PullRequests, Self::Issues];

    /// Returns the stable serialized data kind name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Commits => "commits",
            Self::PullRequests => "pull_requests",
            Self::Issues => "issues",
        }
    }

    /// Parses a serialized data kind name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "commits" => Some(Self::Commits),
            "pull_requests" => Some(Self::PullRequests),
            "issues" => Some(Self::Issues),
            _ => None,
        }
    }
}

/// Coverage for one data kind over `[start, end)`, recorded by a sync run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageRecord {
    /// Kind of data covered by this record.
    pub kind: DataKind,
    /// Inclusive beginning of the covered range.
    pub start: Timestamp,
    /// Exclusive end of the covered range.
    pub end: Timestamp,
    /// Result of fetching the range.
    pub status: CoverageStatus,
    /// Repository visibility and fetch generation for this record.
    pub scope: CoverageScope,
    /// Human-readable explanation retained for reports and legacy cache rows.
    #[serde(default, skip_serializing)]
    pub description: String,
    /// Why the status is not complete, when applicable.
    /// Explanation for an incomplete or unavailable result, when known.
    pub reason: Option<String>,
    /// Time at which this coverage result was recorded.
    pub recorded_at: Timestamp,
}

/// A contiguous part of a requested range with a single status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageSegment {
    /// Inclusive beginning of this segment.
    pub start: Timestamp,
    /// Exclusive end of this segment.
    pub end: Timestamp,
    /// Coverage state throughout this segment.
    pub status: CoverageStatus,
    /// Explanation for this segment's status, when known.
    pub reason: Option<String>,
}

/// Coverage of one data kind for a requested range.
/// Coverage for one data kind across a requested time range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageSummary {
    /// Kind of data summarized.
    pub kind: DataKind,
    /// Combined status over the requested range.
    pub status: CoverageStatus,
    /// Distinct scopes represented in the range.
    pub scopes: Vec<String>,
    /// Ordered segments partitioning the requested range.
    pub segments: Vec<CoverageSegment>,
}

impl CoverageSummary {
    /// Segments that are not complete.
    pub fn gaps(&self) -> impl Iterator<Item = &CoverageSegment> {
        self.segments.iter().filter(|s| !s.status.is_complete())
    }
}

/// Whether the non-empty record range `[from, to)` overlaps `[start, end)`.
fn overlaps<T: Ord>(from: T, to: T, start: T, end: T) -> bool {
    from < end && to > start && from < to
}

/// Splits `[start, end)` into segments of equal value. `span` returns a
/// record's `(start, end, recorded_at)`, and `decide` receives the most
/// recently recorded records covering a segment, or none.
fn summarize_points<R, T: Ord + Copy, V: PartialEq>(
    records: &[R],
    start: T,
    end: T,
    span: impl Fn(&R) -> (T, T, T),
    decide: impl Fn(&[&R]) -> V,
) -> Vec<(T, T, V)> {
    let mut segments: Vec<(T, T, V)> = Vec::with_capacity(2 * records.len() + 1);
    let mut latest = Vec::with_capacity(records.len());
    let (mut a, last) = (start.min(end), start.max(end));
    while a < last {
        let b = next_segment(records, a, start, end, &span, &mut latest);
        let value = decide(&latest);
        match segments.last_mut() {
            Some(previous) if previous.2 == value && previous.1 == a => previous.1 = b,
            _ => segments.push((a, b, value)),
        }
        a = b;
    }
    segments
}

/// Returns where the segment starting at `a` ends, which is the next record
/// boundary, and leaves the most recently recorded records covering it in
/// `latest`.
fn next_segment<'r, R, T: Ord + Copy>(
    records: &'r [R],
    a: T,
    start: T,
    end: T,
    span: impl Fn(&R) -> (T, T, T),
    latest: &mut Vec<&'r R>,
) -> T {
    // One pass in a plain loop: sorting all the boundaries or chaining
    // iterators is too costly for the model checker.
    let mut b = start.max(end);
    let mut latest_at = None;
    latest.clear();
    for r in records {
        let (from, to, at) = span(r);
        if !overlaps(from, to, start, end) {
            continue;
        }
        for bound in [from.max(start), to.min(end)] {
            if bound > a {
                b = b.min(bound);
            }
        }
        // Records recorded at the same instant that disagree are all kept
        // (never complete), so the result does not depend on record order.
        if from > a || to <= a || latest_at.is_some_and(|newest| at < newest) {
            continue;
        }
        if latest_at != Some(at) {
            latest.clear();
            latest_at = Some(at);
        }
        latest.push(r);
    }
    b
}

/// Combined status of the segments of `[start, end)`.
fn overall_status<T: Ord>(
    start: T,
    end: T,
    segments: impl Iterator<Item = CoverageStatus>,
) -> CoverageStatus {
    if start >= end {
        CoverageStatus::Complete
    } else {
        CoverageStatus::combine(segments)
    }
}

/// Computes coverage of `kind` over `[start, end)`. For every instant the
/// most recently recorded record wins; instants with no record are
/// `NotYetSynced`.
#[must_use]
pub fn summarize(
    records: &[CoverageRecord],
    kind: DataKind,
    start: Timestamp,
    end: Timestamp,
) -> CoverageSummary {
    let mut relevant: Vec<&CoverageRecord> = records
        .iter()
        .filter(|r| r.kind == kind && overlaps(r.start, r.end, start, end))
        .collect();
    relevant.sort_by_key(|r| r.recorded_at);

    let segments: Vec<CoverageSegment> = summarize_points(
        &relevant,
        start,
        end,
        |r| (r.start, r.end, r.recorded_at),
        |latest| {
            let status = CoverageStatus::combine(latest.iter().map(|r| r.status));
            let mut reasons: Vec<String> = latest.iter().filter_map(|r| r.reason.clone()).collect();
            reasons.sort();
            reasons.dedup();
            (status, (!reasons.is_empty()).then(|| reasons.join("; ")))
        },
    )
    .into_iter()
    .map(|(start, end, (status, reason))| CoverageSegment {
        start,
        end,
        status,
        reason,
    })
    .collect();

    let status = overall_status(start, end, segments.iter().map(|s| s.status));
    let mut scopes: Vec<String> = relevant.iter().map(|r| r.description.clone()).collect();
    scopes.sort();
    scopes.dedup();
    CoverageSummary {
        kind,
        status,
        scopes,
        segments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(d: u32) -> Timestamp {
        format!("2026-01-{d:02}T00:00:00Z").parse().unwrap()
    }

    fn rec(s: u32, e: u32, status: CoverageStatus, at: u32) -> CoverageRecord {
        CoverageRecord {
            kind: DataKind::Commits,
            start: t(s),
            end: t(e),
            status,
            scope: "commits".into(),
            description: "commits".into(),
            reason: None,
            recorded_at: t(at),
        }
    }

    #[test]
    fn empty_is_not_yet_synced() {
        let s = summarize(&[], DataKind::Commits, t(1), t(5));
        assert_eq!(s.status, CoverageStatus::NotYetSynced);
        assert_eq!(s.segments.len(), 1);
    }

    #[test]
    fn full_complete_cover_is_complete() {
        let r = [rec(1, 10, CoverageStatus::Complete, 10)];
        assert_eq!(
            summarize(&r, DataKind::Commits, t(2), t(5)).status,
            CoverageStatus::Complete
        );
    }

    #[test]
    fn gap_makes_partial() {
        let r = [
            rec(1, 3, CoverageStatus::Complete, 10),
            rec(4, 10, CoverageStatus::Complete, 10),
        ];
        let s = summarize(&r, DataKind::Commits, t(1), t(10));
        assert_eq!(s.status, CoverageStatus::Partial);
        let gaps: Vec<_> = s.gaps().collect();
        assert_eq!(gaps.len(), 1);
        assert_eq!((gaps[0].start, gaps[0].end), (t(3), t(4)));
        assert_eq!(gaps[0].status, CoverageStatus::NotYetSynced);
    }

    #[test]
    fn latest_record_wins() {
        let r = [
            rec(1, 10, CoverageStatus::Partial, 5),
            rec(1, 10, CoverageStatus::Complete, 6),
        ];
        assert_eq!(
            summarize(&r, DataKind::Commits, t(1), t(10)).status,
            CoverageStatus::Complete
        );
        let r = [
            rec(1, 10, CoverageStatus::Complete, 5),
            rec(3, 4, CoverageStatus::Partial, 6),
        ];
        assert_eq!(
            summarize(&r, DataKind::Commits, t(1), t(10)).status,
            CoverageStatus::Partial
        );
    }

    #[test]
    fn other_kinds_ignored() {
        let mut r = rec(1, 10, CoverageStatus::Complete, 5);
        r.kind = DataKind::Issues;
        assert_eq!(
            summarize(&[r], DataKind::Commits, t(1), t(10)).status,
            CoverageStatus::NotYetSynced
        );
    }

    #[test]
    fn combine_rules() {
        use CoverageStatus::*;
        assert_eq!(CoverageStatus::combine([Complete, Complete]), Complete);
        assert_eq!(CoverageStatus::combine([Complete, NotYetSynced]), Partial);
        assert_eq!(CoverageStatus::combine([NotAvailable]), NotAvailable);
        assert_eq!(CoverageStatus::combine([]), NotYetSynced);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    fn any_status() -> CoverageStatus {
        match kani::any::<u8>() {
            0 => CoverageStatus::Complete,
            1 => CoverageStatus::Partial,
            2 => CoverageStatus::NotAvailable,
            3 => CoverageStatus::NotYetSynced,
            _ => CoverageStatus::Unknown,
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn combine_complete_iff_nonempty_and_all_complete() {
        let parts = [any_status(), any_status(), any_status()];
        let len: usize = kani::any();
        kani::assume(len <= parts.len());
        let parts = &parts[..len];

        let combined = CoverageStatus::combine(parts.iter().copied());
        let all_complete = parts.iter().all(|s| s.is_complete());

        assert_eq!(combined.is_complete(), !parts.is_empty() && all_complete);
        kani::cover!(combined.is_complete());
        kani::cover!(parts.is_empty());
        kani::cover!(!parts.is_empty() && !combined.is_complete());
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn combine_ignores_order_of_three_parts() {
        let [a, b, c] = [any_status(), any_status(), any_status()];
        let combined = CoverageStatus::combine([a, b, c]);

        // These two swaps generate every permutation of three parts.
        assert_eq!(CoverageStatus::combine([b, a, c]), combined);
        assert_eq!(CoverageStatus::combine([a, c, b]), combined);
        kani::cover!(a != b && b != c && a != c);
    }

    const MAX_RECORDS: usize = 3;

    #[derive(Clone, Copy)]
    struct Record {
        start: u8,
        end: u8,
        at: u8,
        status: CoverageStatus,
    }

    // A record with `start >= end` is ignored, so a fixed-size array also
    // stands for every shorter record list.
    fn any_records<const N: usize>() -> [Record; N] {
        [(); N].map(|()| Record {
            start: kani::any(),
            end: kani::any(),
            at: kani::any(),
            status: any_status(),
        })
    }

    fn span(r: &Record) -> (u8, u8, u8) {
        (r.start, r.end, r.at)
    }

    fn decide(latest: &[&Record]) -> CoverageStatus {
        CoverageStatus::combine(latest.iter().map(|r| r.status))
    }

    /// Any step of the `summarize_points` loop: the segment starting at `a`.
    fn step(records: &[Record], a: u8, start: u8, end: u8) -> (u8, CoverageStatus) {
        let mut latest = Vec::with_capacity(records.len());
        let b = next_segment(records, a, start, end, span, &mut latest);
        (b, decide(&latest))
    }

    /// What the status of `point` must be, stated without the kernel.
    fn expected_status(records: &[Record], point: u8) -> CoverageStatus {
        let mut latest_at = None;
        for r in records {
            if r.start <= point && point < r.end {
                latest_at = latest_at.max(Some(r.at));
            }
        }
        let mut expected = None;
        for r in records {
            if r.start <= point && point < r.end && Some(r.at) == latest_at {
                expected = match expected {
                    None => Some(r.status),
                    Some(status) if status == r.status => Some(status),
                    Some(_) => Some(CoverageStatus::Partial),
                };
            }
        }
        expected.unwrap_or(CoverageStatus::NotYetSynced)
    }

    // The loop starts at `start` and stops at `end`, so by induction this
    // makes the segments a partition of `[start, end)` for any record values.
    // A reversed range is excluded: `[1, 0)` yields one segment `[0, 1)`.
    // Callers of `summarize` pass periods, which are ordered.
    #[kani::proof]
    #[kani::unwind(5)]
    fn each_step_advances_within_the_range() {
        let records: [Record; MAX_RECORDS] = any_records();
        let (start, end, a): (u8, u8, u8) = (kani::any(), kani::any(), kani::any());
        kani::assume(start <= a && a < end);

        let (b, _) = step(&records, a, start, end);

        assert!(a < b && b <= end);
        kani::cover!(b < end);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn point_status_is_decided_by_latest_covering_records() {
        let records: [Record; MAX_RECORDS] = any_records();
        let (start, end, a, point): (u8, u8, u8, u8) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        kani::assume(start <= a && a <= point && point < end);

        let (b, status) = step(&records, a, start, end);
        kani::assume(point < b);

        assert_eq!(status, expected_status(&records, point));
        kani::cover!(status.is_complete() && a < point);
        kani::cover!(status == CoverageStatus::Partial);
    }

    // Equal steps for any `a` mean equal segments, and adjacent swaps generate
    // every permutation.
    #[kani::proof]
    #[kani::unwind(5)]
    fn steps_ignore_record_order() {
        let mut records: [Record; MAX_RECORDS] = any_records();
        let (start, end, a): (u8, u8, u8) = (kani::any(), kani::any(), kani::any());
        kani::assume(start <= a && a < end);
        let swapped: usize = kani::any();
        kani::assume(swapped < MAX_RECORDS - 1);

        let before = step(&records, a, start, end);
        records.swap(swapped, swapped + 1);
        let after = step(&records, a, start, end);

        assert_eq!(before, after);
        kani::cover!(before.1.is_complete() && swapped == 1);
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn overall_complete_only_if_every_segment_is_complete() {
        // Three records have at most six boundaries inside the period.
        let segments = [(); 2 * MAX_RECORDS + 1].map(|()| any_status());
        let len: usize = kani::any();
        kani::assume(len <= segments.len());
        let segments = &segments[..len];
        let (start, end): (u8, u8) = (kani::any(), kani::any());
        kani::assume(start < end);

        let overall = overall_status(start, end, segments.iter().copied());

        if overall.is_complete() {
            assert!(segments.iter().all(|s| s.is_complete()));
        }
        kani::cover!(overall.is_complete());
        kani::cover!(!overall.is_complete());
    }

    // The whole kernel, merging included, as far as the solver gets.
    #[kani::proof]
    #[kani::unwind(4)]
    fn whole_kernel_with_one_record() {
        let records: [Record; 1] = any_records();
        let (start, end, point): (u8, u8, u8) = (kani::any(), kani::any(), kani::any());
        kani::assume(start <= end);

        let segments = summarize_points(&records, start, end, span, decide);

        let mut covered_to = start;
        for &(a, b, status) in &segments {
            assert_eq!(a, covered_to);
            assert!(a < b);
            if a <= point && point < b {
                assert_eq!(status, expected_status(&records, point));
            }
            covered_to = b;
        }
        assert_eq!(covered_to, end);
        kani::cover!(segments.len() == 3);
    }
}
