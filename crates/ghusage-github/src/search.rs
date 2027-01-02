//! Discovery through the REST search API, working around the 1000-result
//! cap by continuing from the last result or by splitting the period.

use std::collections::HashSet;

use futures::StreamExt;

use ghusage_core::coverage::CoverageStatus;
use ghusage_core::model::{
    ActivityEvent, Actor, EventId, EventMeta, EventType, Repository, Source, Visibility,
};
use ghusage_core::time::Period;
use jiff::Timestamp;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde_json::Value;

use crate::http::{Transport, into_array, page_of, parse_time, with_page};
use crate::pull_request::RestUser;
use crate::repos::RestRepo;
use crate::search_queue::{SearchRank, SearchTurn};
use crate::{ApiError, CommitRecord, CommitSearchScope, Fetched, IssueKind, IssueRef};

/// GitHub returns at most this many results per search query.
const SEARCH_CAP: u64 = 1000;

/// Longest run of `-repo:` qualifiers added to a commit search. GitHub
/// applied 4,300 characters of them when tried; it documents no limit.
const MAX_EXCLUSIONS_LEN: usize = 4000;

/// Results per search page (the most GitHub allows).
const PER_PAGE: u64 = 100;

/// Whole seconds `[lo, hi)` searched as `lo..hi-1` (bounds are inclusive),
/// or, when `open`, every second from `lo` on searched as `>=lo`; `hi` then
/// only says where to split the range.
#[derive(Debug, Clone, Copy)]
struct Range {
    lo: i64,
    hi: i64,
    open: bool,
}

impl Range {
    fn of(period: Period) -> Self {
        let lo = period.start.as_second();
        let hi = if period.end.subsec_nanosecond() > 0 {
            period.end.as_second() + 1
        } else {
            period.end.as_second()
        };
        Self {
            lo,
            hi: hi.max(lo + 1),
            open: false,
        }
    }

    /// Every second from `since` on, split at the current time first.
    ///
    /// The split point comes from the system clock, not from the time a
    /// caller treats as "now" (such as the start of a sync): it only decides
    /// where a range with too many results is cut, and the range stays
    /// open either way, so nothing is missed. When `since` is later than the
    /// system clock, the range is one second wide and cannot be split.
    fn since(since: Timestamp) -> Self {
        let lo = since.as_second();
        Self {
            lo,
            hi: (Timestamp::now().as_second() + 1).max(lo + 1),
            open: true,
        }
    }

    /// Whether both halves would hold at least one second.
    const fn can_split(self) -> bool {
        self.hi - self.lo > 1
    }

    /// The earlier and the later half. Only the later half of an open
    /// range stays open.
    const fn halves(self) -> (Self, Self) {
        let mid = self.lo + (self.hi - self.lo) / 2;
        (
            Self {
                lo: self.lo,
                hi: mid,
                open: false,
            },
            Self { lo: mid, ..self },
        )
    }

    fn qualifier(self) -> String {
        if self.open {
            format!(">={}", iso(self.lo))
        } else {
            format!("{}..{}", iso(self.lo), iso(self.hi - 1))
        }
    }
}

fn iso(secs: i64) -> String {
    Timestamp::from_second(secs)
        .map(|t| t.strftime("%Y-%m-%dT%H:%M:%S%.f%:z").to_string())
        .unwrap_or_default()
}

/// Extra attempts for a search page that GitHub reports as incomplete.
const INCOMPLETE_RETRIES: u32 = 2;

/// Fetches one search page. GitHub marks a page `incomplete_results` when
/// the search timed out on its side, which happens more often while several
/// pages are requested at once; such a page is fetched again after a short
/// wait, and only a page that stays incomplete is reported as such.
async fn get_page(
    t: &Transport,
    url: &reqwest::Url,
    turn: SearchTurn,
) -> Result<(Value, HeaderMap), ApiError> {
    let mut page = t.get_search(url, turn).await?;
    for attempt in 1..=INCOMPLETE_RETRIES {
        if page.0.get("incomplete_results").and_then(Value::as_bool) != Some(true) {
            break;
        }
        tokio::time::sleep(t.backoff(attempt)).await;
        page = t.get_search(url, turn).await?;
    }
    Ok(page)
}

/// Where the search of a range over the cap goes on after its first
/// [`SEARCH_CAP`] results.
enum Continuation {
    /// From this second on: every result before it was returned.
    From(i64),
    /// The returned results all fall in the range's first second, which
    /// holds more than the search can return.
    CrowdedFirstSecond,
    /// The results do not say where the rest start; split the range.
    Halves,
}

/// Decides how to go on after the results of `range`, given by `keys`: the
/// sort keys of the results that have one, in the order returned. Results
/// are sorted ascending by the key, which must be the field the range
/// filters on, at whole-second precision. The search returns at most `cap`
/// results per query.
fn continuation(keys: &[i64], range: Range, cap: u64) -> Continuation {
    let in_order = keys.windows(2).all(|w| w[0] <= w[1]);
    let in_range = keys.iter().all(|k| (range.lo..range.hi).contains(k));
    match keys.last() {
        Some(&last) if in_order && in_range && last > range.lo => Continuation::From(last),
        Some(_) if in_order && in_range && u64::try_from(keys.len()).is_ok_and(|n| n >= cap) => {
            Continuation::CrowdedFirstSecond
        }
        _ => Continuation::Halves,
    }
}

/// The parts of `range`, which can be split, that are still to be searched,
/// in the order to push them on the stack: the one to search first is last.
const fn remaining(next: &Continuation, range: Range) -> [Option<Range>; 2] {
    match *next {
        Continuation::From(lo) => [Some(Range { lo, ..range }), None],
        Continuation::CrowdedFirstSecond => [
            Some(Range {
                lo: range.lo + 1,
                ..range
            }),
            None,
        ],
        Continuation::Halves => {
            let (earlier, later) = range.halves();
            [Some(later), Some(earlier)]
        }
    }
}

/// Runs a search over `range`, working around the cap for ranges whose
/// total exceeds it.
///
/// With a `sort_key` (results sorted ascending by the field the range
/// filters on), the first [`SEARCH_CAP`] results are read and the search
/// continues with a new query from the second of the last one; that second
/// is searched again, so results in it are returned twice and deduplicated
/// by the caller. Without one, the range is split in halves. The earlier
/// part is searched first, so an item updated again while an open range is
/// searched moves to a part that is still to come.
///
/// Each result is passed to `read` as its page arrives, so the JSON of the
/// results is not kept until the whole period is searched, and the results
/// of each page are passed to `on_page` in the order the pages are returned
/// (results of a range split in halves are left out). Returns why the
/// results may be incomplete.
///
/// Every page is sent in one turn of `rank` (see [`SearchTurn`]).
async fn search<T>(
    t: &Transport,
    rank: SearchRank,
    endpoint: &str,
    sort: &str,
    sort_key: Option<fn(&Value) -> Option<i64>>,
    range: Range,
    build_query: impl Fn(&str) -> String,
    read: impl Fn(Value) -> T,
    mut on_page: impl FnMut(Vec<T>),
) -> Result<Vec<String>, ApiError> {
    let mut reasons = Vec::new();
    let turn = t.search_turn(rank);
    let mut stack = vec![range];
    while let Some(range) = stack.pop() {
        let q = build_query(&range.qualifier());
        let first = t.rest_url(
            &["search", endpoint],
            &[
                ("q", q.as_str()),
                ("sort", sort),
                ("order", "asc"),
                ("per_page", "100"),
            ],
        );
        let (value, headers) = get_page(t, &first, turn).await?;
        let total = value
            .get("total_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                ApiError::InvalidResponse("search response without total_count".into())
            })?;
        let splittable = total > SEARCH_CAP && range.can_split();
        if splittable && sort_key.is_none() {
            let (earlier, later) = range.halves();
            // Later half pushed first so the earlier half is processed first.
            stack.push(later);
            stack.push(earlier);
            continue;
        }
        if total > SEARCH_CAP && !splittable {
            reasons.push(format!(
                "{total} results in the one-second range {}; only the first {SEARCH_CAP} are available",
                range.qualifier()
            ));
        }
        let mut incomplete = false;
        let mut keys = Vec::new();
        let mut seen_urls = HashSet::from([first.to_string()]);
        let mut take = |mut value: Value| -> Result<(), ApiError> {
            if value.get("incomplete_results").and_then(Value::as_bool) == Some(true) {
                incomplete = true;
            }
            let page = value
                .get_mut("items")
                .map(Value::take)
                .and_then(into_array)
                .ok_or_else(|| ApiError::InvalidResponse("search response without items".into()))?;
            let mut items = Vec::with_capacity(page.len());
            for item in page {
                if let Some(key) = sort_key.and_then(|sort_key| sort_key(&item)) {
                    keys.push(key);
                }
                items.push(read(item));
            }
            on_page(items);
            Ok(())
        };
        take(value)?;
        // The total says how many pages there are. The rest are fetched at
        // once (the transport limits how many run at the same time) from
        // the first page's `next` link with only its page number changed,
        // and each is read as soon as the pages before it are.
        let pages = total.min(SEARCH_CAP).div_ceil(PER_PAGE);
        let mut last_headers = headers;
        let template = t.next_link(&last_headers)?;
        let mut fetched_up_to = if let Some(next) = template.filter(|u| page_of(u) == Some(2))
            && pages > 1
        {
            let mut fetched = futures::stream::iter((2..=pages).map(|n| {
                let url = with_page(&next, n);
                async move {
                    let page = get_page(t, &url, turn).await;
                    (url, page)
                }
            }))
            .buffered(usize::try_from(pages).unwrap_or(usize::MAX));
            while let Some((url, page)) = fetched.next().await {
                let (value, headers) = page?;
                seen_urls.insert(url.to_string());
                take(value)?;
                last_headers = headers;
            }
            pages
        } else {
            1
        };
        // Results added while paging can leave more behind the last page.
        // A `next` link to a page already fetched ends the paging.
        while let Some(next) = t.next_link(&last_headers)? {
            match page_of(&next) {
                Some(n) if n <= fetched_up_to => break,
                Some(n) => fetched_up_to = n,
                None => {}
            }
            if !seen_urls.insert(next.to_string()) {
                return Err(ApiError::InvalidResponse(
                    "search pagination did not terminate".into(),
                ));
            }
            let (value, headers) = get_page(t, &next, turn).await?;
            take(value)?;
            last_headers = headers;
        }
        if incomplete {
            reasons.push(format!(
                "GitHub reported incomplete search results for {}",
                range.qualifier()
            ));
        }
        if sort_key.is_some() && splittable {
            let next = continuation(&keys, range, SEARCH_CAP);
            if matches!(next, Continuation::CrowdedFirstSecond) {
                let second = Range {
                    hi: range.lo + 1,
                    open: false,
                    ..range
                };
                reasons.push(format!(
                    "more than {SEARCH_CAP} results may fall in the one-second range {}; only the first {SEARCH_CAP} are available",
                    second.qualifier()
                ));
            }
            stack.extend(remaining(&next, range).into_iter().flatten());
        }
    }
    Ok(reasons)
}

/// A commit as returned by commit search and by the commits list endpoint
/// (the latter without `repository`).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SearchCommit {
    sha: Option<String>,
    html_url: Option<String>,
    commit: Option<CommitDetail>,
    author: Option<RestUser>,
    committer: Option<RestUser>,
    parents: Option<Vec<Value>>,
    repository: Option<RestRepo>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CommitDetail {
    message: Option<String>,
    author: Option<GitSignature>,
    committer: Option<GitSignature>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GitSignature {
    date: Option<String>,
}

pub(crate) fn finish<T>(items: T, reasons: Vec<String>) -> Fetched<T> {
    if reasons.is_empty() {
        Fetched {
            items,
            status: CoverageStatus::Complete,
            reason: None,
        }
    } else {
        Fetched {
            items,
            status: CoverageStatus::Partial,
            reason: Some(reasons.join("; ")),
        }
    }
}

/// The `-repo:` qualifiers of the repositories from the start of `excluded`
/// that fit in [`MAX_EXCLUSIONS_LEN`].
fn exclusion_qualifiers(excluded: &[String]) -> String {
    let mut qualifiers = String::new();
    for name in excluded {
        let qualifier = format!(" -repo:{name}");
        if qualifiers.len() + qualifier.len() > MAX_EXCLUSIONS_LEN {
            break;
        }
        qualifiers.push_str(&qualifier);
    }
    qualifiers
}

pub(crate) async fn commits(
    t: &Transport,
    author_login: &str,
    period: Period,
    public_only: bool,
    scope: CommitSearchScope,
    excluded: &[String],
) -> Result<Fetched<Vec<CommitRecord>>, ApiError> {
    let visibility = if public_only { " is:public" } else { "" };
    let owner = match scope {
        CommitSearchScope::All => String::new(),
        CommitSearchScope::OthersRepositories => format!(" -user:{author_login}"),
        CommitSearchScope::OwnRepositories => format!(" user:{author_login}"),
    };
    let mut exclusions = exclusion_qualifiers(excluded);
    let (items, mut reasons) = loop {
        let mut items = Vec::new();
        let searched = search(
            t,
            SearchRank::Commits,
            "commits",
            "committer-date",
            Some(committer_second),
            Range::of(period),
            |range| {
                format!(
                    "author:{author_login} committer-date:{range}{owner}{exclusions}{visibility}"
                )
            },
            |v| serde_json::from_value::<SearchCommit>(v).ok(),
            |page| items.extend(page),
        )
        .await;
        match searched {
            Err(ApiError::Http { status: 422, .. }) if !exclusions.is_empty() => {
                exclusions.clear();
            }
            searched => break (items, searched?),
        }
    };
    let now = Timestamp::now();
    let mut seen = HashSet::new();
    let mut records = Vec::new();
    let mut bad = 0usize;
    for item in items {
        let Some(item) = item else {
            bad += 1;
            continue;
        };
        let Some(repository) = item.repository.as_ref().and_then(RestRepo::to_repository) else {
            bad += 1;
            continue;
        };
        let Some(record) = commit_record(item, repository, now, Source::Search) else {
            bad += 1;
            continue;
        };
        if public_only && record.repository.visibility != Visibility::Public {
            continue;
        }
        if !period.contains(record.event.occurred_at) {
            continue;
        }
        if seen.insert(record.event.event_id.clone()) {
            records.push(record);
        }
    }
    if bad > 0 {
        reasons.push(format!("{bad} commit search result(s) could not be read"));
    }
    records.sort_by(|a, b| {
        (a.event.occurred_at, &a.event.event_id).cmp(&(b.event.occurred_at, &b.event.event_id))
    });
    Ok(finish(records, reasons))
}

/// The committer date of a commit search result, in whole seconds: the
/// field commit search sorts by and filters on with `committer-date:`.
fn committer_second(item: &Value) -> Option<i64> {
    item.pointer("/commit/committer/date")
        .and_then(Value::as_str)
        .and_then(parse_time)
        .map(Timestamp::as_second)
}

/// Normalizes a commit of `repository` into a `CommitAuthored` record.
pub(crate) fn commit_record(
    item: SearchCommit,
    repository: Repository,
    now: Timestamp,
    source: Source,
) -> Option<CommitRecord> {
    let sha = item.sha.clone()?;
    let detail = item.commit.as_ref()?;
    let committed_at = detail
        .committer
        .as_ref()
        .and_then(|c| c.date.as_deref())
        .and_then(parse_time)?;
    let author_date = detail
        .author
        .as_ref()
        .and_then(|a| a.date.as_deref())
        .and_then(parse_time);
    let actor = item
        .author
        .as_ref()
        .map_or_else(Actor::unknown, RestUser::actor);
    let committer = item
        .committer
        .as_ref()
        .map(RestUser::actor)
        .filter(|a| !a.is_unknown());
    let mut meta = EventMeta::default();
    meta.is_merge_commit = item.parents.as_ref().map(|p| p.len() > 1);
    meta.set_sha(Some(sha.clone()));
    meta.set_author_date(author_date);
    meta.set_committer(committer);
    meta.set_message_headline(
        detail
            .message
            .as_deref()
            .map(ghusage_core::commit::headline)
            .filter(|h| !h.is_empty())
            .map(|h| crate::http::truncate(h, 300)),
    );
    let event = ActivityEvent {
        event_id: EventId::commit(&repository.id, &sha),
        event_type: EventType::CommitAuthored,
        actor,
        repository_id: repository.id.clone(),
        entity_id: sha,
        parent_pr_id: None,
        occurred_at: committed_at,
        observed_at: now,
        source,
        url: item.html_url.clone(),
        meta,
        coverage: CoverageStatus::Complete,
    };
    Some(CommitRecord { repository, event })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SearchIssue {
    node_id: Option<String>,
    number: Option<u64>,
    repository_url: Option<String>,
    updated_at: Option<String>,
    pull_request: Option<Value>,
}

/// Like [`crate::GitHubClient::search_issues`]; the new results of each
/// page are also passed to `on_page` as the page arrives.
pub(crate) async fn issues(
    t: &Transport,
    qualifiers: &str,
    kind: IssueKind,
    since: Timestamp,
    public_only: bool,
    mut on_page: impl FnMut(&[IssueRef]),
) -> Result<Fetched<Vec<IssueRef>>, ApiError> {
    let kind_q = match kind {
        IssueKind::PullRequest => "is:pr",
        IssueKind::Issue => "is:issue",
    };
    let visibility = if public_only { " is:public" } else { "" };
    let qualifiers = qualifiers.trim();
    let rank = match kind {
        IssueKind::PullRequest => SearchRank::PullRequests,
        IssueKind::Issue => SearchRank::Issues,
    };
    let mut seen = HashSet::new();
    let mut refs = Vec::new();
    let mut bad = 0usize;
    let mut reasons = search(
        t,
        rank,
        "issues",
        "created",
        None,
        Range::since(since),
        |range| {
            format!("{qualifiers} {kind_q} updated:{range}{visibility}")
                .trim()
                .to_string()
        },
        |v| serde_json::from_value::<SearchIssue>(v).ok(),
        |page| {
            let first_new = refs.len();
            for item in page {
                let Some(item) = item else {
                    bad += 1;
                    continue;
                };
                if item.kind() != kind {
                    continue;
                }
                match item.into_ref() {
                    Some(r) => {
                        if seen.insert(r.node_id.clone()) {
                            refs.push(r);
                        }
                    }
                    None => bad += 1,
                }
            }
            if refs.len() > first_new {
                on_page(&refs[first_new..]);
            }
        },
    )
    .await?;
    if bad > 0 {
        reasons.push(format!("{bad} issue search result(s) could not be read"));
    }
    refs.sort_by(|a, b| (a.updated_at, &a.node_id).cmp(&(b.updated_at, &b.node_id)));
    Ok(finish(refs, reasons))
}

impl SearchIssue {
    fn kind(&self) -> IssueKind {
        if self.pull_request.as_ref().is_some_and(|p| !p.is_null()) {
            IssueKind::PullRequest
        } else {
            IssueKind::Issue
        }
    }

    /// `None` when a field is missing or cannot be read.
    fn into_ref(self) -> Option<IssueRef> {
        let kind = self.kind();
        let (owner, name) = owner_name(self.repository_url.as_deref()?)?;
        Some(IssueRef {
            node_id: self.node_id?,
            owner,
            name,
            number: self.number?,
            kind,
            updated_at: self.updated_at.as_deref().and_then(parse_time)?,
        })
    }
}

/// `owner` and `name` from `https://api.github.com/repos/{owner}/{name}`.
fn owner_name(repository_url: &str) -> Option<(String, String)> {
    let mut parts = repository_url.trim_end_matches('/').rsplit('/');
    let name = parts.next()?.to_string();
    let owner = parts.next()?.to_string();
    if parts.next()? != "repos" || owner.is_empty() || name.is_empty() {
        return None;
    }
    Some((owner, name))
}

/// Bounded proofs that every range the search goes on with is a strictly
/// narrower part of the one it came from, so the search ends.
#[cfg(kani)]
mod proofs {
    use super::*;

    const MAX_KEYS: usize = 5;
    const MAX_CAP: u64 = 3;

    /// A range as [`Range::of`] and [`Range::since`] build them.
    fn any_range() -> Range {
        let (lo, hi, open) = (kani::any(), kani::any(), kani::any());
        let (min, max) = (Timestamp::MIN.as_second(), Timestamp::MAX.as_second());
        kani::assume(min <= lo && lo <= max);
        kani::assume(lo < hi && hi <= max + 1);
        Range { lo, hi, open }
    }

    /// Whether the search of `range` asks for the second `at`.
    fn asks_for(range: Range, at: i64) -> bool {
        range.lo <= at && (range.open || at < range.hi)
    }

    fn assert_narrower_part(child: Range, parent: Range) {
        assert!(parent.lo <= child.lo && child.lo < child.hi && child.hi <= parent.hi);
        assert!(child.hi - child.lo < parent.hi - parent.lo);
        // Only a part reaching the parent's end may stay open.
        assert!(child.open == (parent.open && child.hi == parent.hi));
    }

    #[kani::proof]
    fn halves_partition_the_range() {
        let range = any_range();
        kani::assume(range.can_split());
        let (earlier, later) = range.halves();
        assert_narrower_part(earlier, range);
        assert_narrower_part(later, range);
        assert!(earlier.lo == range.lo && earlier.hi == later.lo && later.hi == range.hi);
        assert!(!earlier.open && later.open == range.open);
        let at: i64 = kani::any();
        assert!(asks_for(range, at) == (asks_for(earlier, at) || asks_for(later, at)));
        assert!(!(asks_for(earlier, at) && asks_for(later, at)));
        kani::cover!(range.open);
        kani::cover!(!range.open);
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn search_goes_on_with_narrower_parts() {
        let range = any_range();
        kani::assume(range.can_split());
        let all_keys: [i64; MAX_KEYS] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= MAX_KEYS);
        let keys = &all_keys[..len];
        let cap: u64 = kani::any();
        kani::assume(1 <= cap && cap <= MAX_CAP);

        let next = continuation(keys, range, cap);
        let parts = remaining(&next, range);
        for part in parts.into_iter().flatten() {
            assert_narrower_part(part, range);
        }
        let at: i64 = kani::any();
        kani::assume(asks_for(range, at));
        let asked_again = parts.into_iter().flatten().any(|part| asks_for(part, at));
        match next {
            Continuation::From(lo) => {
                assert!(keys.last() == Some(&lo));
                assert!(keys.windows(2).all(|w| w[0] <= w[1]));
                assert!(keys.iter().all(|k| (range.lo..range.hi).contains(k)));
                // Only seconds before the last result are left out.
                assert!(asked_again == (at >= lo));
            }
            Continuation::CrowdedFirstSecond => {
                assert!(len as u64 >= cap);
                assert!(keys.iter().all(|&k| k == range.lo));
                assert!(asked_again == (at != range.lo));
            }
            Continuation::Halves => assert!(asked_again),
        }
        kani::cover!(matches!(next, Continuation::From(_)) && len == MAX_KEYS);
        kani::cover!(matches!(next, Continuation::CrowdedFirstSecond));
        kani::cover!(matches!(next, Continuation::Halves) && len > 0);
        kani::cover!(range.open && matches!(next, Continuation::From(_)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_cover_whole_seconds_inclusively() {
        let p = Period::new(
            "2024-01-01T00:00:00Z".parse().unwrap(),
            "2024-01-02T00:00:00Z".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(
            Range::of(p).qualifier(),
            "2024-01-01T00:00:00+00:00..2024-01-01T23:59:59+00:00"
        );
    }

    #[test]
    fn open_ranges_have_no_upper_bound_and_split_into_a_closed_and_an_open_half() {
        let r = Range {
            lo: ts("2024-01-01T00:00:00Z"),
            hi: ts("2024-01-03T00:00:00Z"),
            open: true,
        };
        assert_eq!(r.qualifier(), ">=2024-01-01T00:00:00+00:00");
        let (earlier, later) = r.halves();
        assert_eq!(
            earlier.qualifier(),
            "2024-01-01T00:00:00+00:00..2024-01-01T23:59:59+00:00"
        );
        assert_eq!(later.qualifier(), ">=2024-01-02T00:00:00+00:00");
        let (_, closed) = Range { open: false, ..r }.halves();
        assert_eq!(
            closed.qualifier(),
            "2024-01-02T00:00:00+00:00..2024-01-02T23:59:59+00:00"
        );
    }

    fn ts(s: &str) -> i64 {
        s.parse::<Timestamp>().unwrap().as_second()
    }

    #[test]
    fn owner_and_name_from_repository_url() {
        assert_eq!(
            owner_name("https://api.github.com/repos/octo/hello"),
            Some(("octo".into(), "hello".into()))
        );
        assert_eq!(owner_name("https://api.github.com/octo/hello"), None);
    }
}
