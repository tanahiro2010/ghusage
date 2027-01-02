//! Commit and issue discovery through the search API.

use crate::common::*;
use ghusage_core::coverage::CoverageStatus;
use ghusage_core::model::{ActorKind, EventId, EventType, Source, Visibility};
use ghusage_github::{ApiError, CommitSearchScope, IssueKind};
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param, query_param_contains, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LOGIN: &str = "alice";

fn widget() -> Value {
    rest_repo("R_widget", "acme", "Organization", "widget", false, false)
}

fn gadget() -> Value {
    rest_repo("R_gadget", "alice", "User", "gadget", true, false)
}

/// The query sent for a period given as inclusive whole-second bounds.
fn commit_q(lo: &str, hi: &str) -> String {
    format!("author:{LOGIN} committer-date:{lo}..{hi}")
}

const JAN1: &str = "2024-01-01T00:00:00+00:00";
const JAN1_END: &str = "2024-01-01T23:59:59+00:00";

fn jan1() -> ghusage_core::time::Period {
    period("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z")
}

/// Mounts the first page of a search (no `page` parameter).
async fn first_page(
    server: &MockServer,
    endpoint: &str,
    q: &str,
    body: Value,
    link: Option<String>,
) {
    let mut r = ResponseTemplate::new(200).set_body_json(body);
    if let Some(l) = link {
        r = r.insert_header("link", l.as_str());
    }
    Mock::given(method("GET"))
        .and(path(format!("/search/{endpoint}")))
        .and(query_param("q", q))
        .and(query_param("per_page", "100"))
        .and(query_param_is_missing("page"))
        .respond_with(r)
        .mount(server)
        .await;
}

/// Mounts page `n` (reached through a `Link` header naming `marker`).
async fn later_page(
    server: &MockServer,
    endpoint: &str,
    marker: &str,
    n: u32,
    body: Value,
    link: Option<String>,
) {
    let mut r = ResponseTemplate::new(200).set_body_json(body);
    if let Some(l) = link {
        r = r.insert_header("link", l.as_str());
    }
    Mock::given(method("GET"))
        .and(path(format!("/search/{endpoint}")))
        .and(query_param("marker", marker))
        .and(query_param("page", n.to_string()))
        .respond_with(r)
        .mount(server)
        .await;
}

fn link_to(server: &MockServer, endpoint: &str, marker: &str, n: u32) -> String {
    next_link(
        server,
        &format!("/search/{endpoint}?marker={marker}&per_page=100&page={n}"),
    )
}

fn commits_on_jan1(repo: &Value, from: u64, count: u64) -> Vec<Value> {
    (from..from + count)
        .map(|i| {
            let t = format!(
                "2024-01-01T{:02}:{:02}:{:02}Z",
                (i / 3600) % 24,
                (i / 60) % 60,
                i % 60
            );
            search_commit(repo, &sha(i), Some(LOGIN), &t, &t, 1)
        })
        .collect()
}

#[tokio::test]
async fn empty_results_are_complete() {
    let server = MockServer::start().await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(0, false, vec![]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.items, Vec::new());
    assert_eq!(r.status, CoverageStatus::Complete);
    assert_eq!(r.reason, None);
}

#[tokio::test]
async fn single_commit_is_normalized() {
    let server = MockServer::start().await;
    let item = search_commit(
        &widget(),
        &sha(1),
        Some(LOGIN),
        "2024-01-01T08:00:00.000+09:00",
        "2024-01-01T12:30:00.000+09:00",
        1,
    );
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(1, false, vec![item]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    assert_eq!(r.items.len(), 1);
    let rec = &r.items[0];
    assert_eq!(rec.repository.id, "R_widget");
    assert_eq!(rec.repository.owner, "acme");
    assert_eq!(rec.repository.name, "widget");
    assert_eq!(rec.repository.owner_kind, ActorKind::Organization);
    assert_eq!(rec.repository.visibility, Visibility::Public);
    assert!(!rec.repository.is_fork);
    assert_eq!(rec.repository.viewer_permission, None);
    let e = &rec.event;
    assert_eq!(e.event_id, EventId::commit("R_widget", &sha(1)));
    assert_eq!(e.event_type, EventType::CommitAuthored);
    assert_eq!(e.actor.login.as_deref(), Some(LOGIN));
    assert_eq!(e.actor.id.as_deref(), Some("U_alice"));
    assert_eq!(e.actor.kind, ActorKind::User);
    // Committer date (converted to UTC) is the event time; author date is kept.
    assert_eq!(e.occurred_at, ts("2024-01-01T03:30:00Z"));
    assert_eq!(e.meta.author_date(), Some(ts("2023-12-31T23:00:00Z")));
    assert_eq!(e.meta.sha(), Some(sha(1).as_str()));
    assert_eq!(e.meta.is_merge_commit, Some(false));
    assert_eq!(
        e.meta.committer().as_ref().and_then(|c| c.login.as_deref()),
        Some("web-flow")
    );
    assert_eq!(e.source, Source::Search);
    assert_eq!(e.entity_id, sha(1));
    assert_eq!(e.parent_pr_id, None);
    assert_eq!(e.repository_id, "R_widget");
    assert_eq!(e.coverage, CoverageStatus::Complete);
    assert_eq!(
        e.url.as_deref(),
        Some(format!("https://github.com/acme/widget/commit/{}", sha(1)).as_str())
    );
}

#[tokio::test]
async fn merge_commit_is_identified() {
    let server = MockServer::start().await;
    let items = vec![
        search_commit(
            &widget(),
            &sha(1),
            Some(LOGIN),
            "2024-01-01T01:00:00Z",
            "2024-01-01T01:00:00Z",
            2,
        ),
        search_commit(
            &widget(),
            &sha(2),
            Some(LOGIN),
            "2024-01-01T02:00:00Z",
            "2024-01-01T02:00:00Z",
            1,
        ),
    ];
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(2, false, items),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    let merge: Vec<_> = r
        .items
        .iter()
        .map(|c| c.event.meta.is_merge_commit)
        .collect();
    assert_eq!(merge, vec![Some(true), Some(false)]);
}

#[tokio::test]
async fn two_hundred_fifty_commits_over_three_pages() {
    let server = MockServer::start().await;
    let all = commits_on_jan1(&widget(), 0, 250);
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(250, false, all[0..100].to_vec()),
        Some(link_to(&server, "commits", "m", 2)),
    )
    .await;
    later_page(
        &server,
        "commits",
        "m",
        2,
        search_page(250, false, all[100..200].to_vec()),
        Some(link_to(&server, "commits", "m", 3)),
    )
    .await;
    later_page(
        &server,
        "commits",
        "m",
        3,
        search_page(250, false, all[200..250].to_vec()),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    assert_eq!(r.items.len(), 250);
    let ids: std::collections::HashSet<_> =
        r.items.iter().map(|c| c.event.event_id.clone()).collect();
    assert_eq!(ids.len(), 250);
}

#[tokio::test]
async fn a_short_page_with_a_next_link_is_followed() {
    let server = MockServer::start().await;
    let all = commits_on_jan1(&widget(), 0, 30);
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(30, false, all[0..10].to_vec()),
        Some(link_to(&server, "commits", "s", 2)),
    )
    .await;
    later_page(
        &server,
        "commits",
        "s",
        2,
        search_page(30, false, all[10..30].to_vec()),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.items.len(), 30);
}

#[tokio::test]
async fn a_full_page_without_a_next_link_ends_pagination() {
    let server = MockServer::start().await;
    let all = commits_on_jan1(&widget(), 0, 100);
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(100, false, all),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.items.len(), 100);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn duplicate_sha_across_pages_is_counted_once() {
    let server = MockServer::start().await;
    let c1 = search_commit(
        &widget(),
        &sha(7),
        Some(LOGIN),
        "2024-01-01T01:00:00Z",
        "2024-01-01T01:00:00Z",
        1,
    );
    let c2 = search_commit(
        &widget(),
        &sha(8),
        Some(LOGIN),
        "2024-01-01T02:00:00Z",
        "2024-01-01T02:00:00Z",
        1,
    );
    // The same commit appears again on the second page (results shifted).
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(3, false, vec![c1.clone(), c2]),
        Some(link_to(&server, "commits", "d", 2)),
    )
    .await;
    later_page(
        &server,
        "commits",
        "d",
        2,
        search_page(3, false, vec![c1]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.items.len(), 2);
}

#[tokio::test]
async fn same_sha_in_two_repositories_is_kept_separately() {
    let server = MockServer::start().await;
    let fork = rest_repo("R_fork", "alice", "User", "widget", false, true);
    let items = vec![
        search_commit(
            &widget(),
            &sha(5),
            Some(LOGIN),
            "2024-01-01T01:00:00Z",
            "2024-01-01T01:00:00Z",
            1,
        ),
        search_commit(
            &fork,
            &sha(5),
            Some(LOGIN),
            "2024-01-01T01:00:00Z",
            "2024-01-01T01:00:00Z",
            1,
        ),
    ];
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(2, false, items),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.items.len(), 2);
    let mut repos: Vec<_> = r.items.iter().map(|c| c.repository.id.as_str()).collect();
    repos.sort_unstable();
    assert_eq!(repos, vec!["R_fork", "R_widget"]);
    let fork_rec = r
        .items
        .iter()
        .find(|c| c.repository.id == "R_fork")
        .unwrap();
    assert!(fork_rec.repository.is_fork);
    assert_eq!(fork_rec.repository.owner_kind, ActorKind::User);
}

/// Mounts every page of one search query: the first page and, through
/// `Link` headers naming `marker`, the pages after it. When given, page
/// `incomplete` always reports incomplete results.
async fn mount_search(
    server: &MockServer,
    q: &str,
    marker: &str,
    total: u64,
    items: &[Value],
    incomplete: Option<u32>,
) {
    let pages: Vec<&[Value]> = items.chunks(100).collect();
    let last = u32::try_from(pages.len()).unwrap();
    for (i, page) in pages.into_iter().enumerate() {
        let n = u32::try_from(i).unwrap() + 1;
        let body = search_page(total, incomplete == Some(n), page.to_vec());
        let link = (n < last).then(|| link_to(server, "commits", marker, n + 1));
        if n == 1 {
            first_page(server, "commits", q, body, link).await;
        } else {
            later_page(server, "commits", marker, n, body, link).await;
        }
    }
}

/// `q` of every search request, in the order they were received.
async fn queries(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| !r.url.query().unwrap_or("").contains("marker="))
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "q")
                .map(|(_, v)| v.into_owned())
        })
        .collect()
}

#[tokio::test]
async fn more_than_1000_results_continue_from_the_last_committer_date() {
    // One commit per second from 00:00:00. The first query returns the
    // first 1000 (up to 00:16:39); the next one starts at that second, so
    // the commit there comes back again and is counted once.
    let server = MockServer::start().await;
    let all = commits_on_jan1(&widget(), 0, 1450);
    mount_search(
        &server,
        &commit_q(JAN1, JAN1_END),
        "first",
        1450,
        &all[0..1000],
        None,
    )
    .await;
    mount_search(
        &server,
        &commit_q("2024-01-01T00:16:39+00:00", JAN1_END),
        "rest",
        451,
        &all[999..1450],
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete, "{:?}", r.reason);
    assert_eq!(r.items.len(), 1450);
    let ids: std::collections::HashSet<_> =
        r.items.iter().map(|c| c.event.event_id.clone()).collect();
    assert_eq!(ids.len(), 1450);
    // 10 pages for the first 1000 and 5 for the remaining 451: no request
    // is spent only on learning how many results a range has.
    assert_eq!(server.received_requests().await.unwrap().len(), 15);
    assert_eq!(
        queries(&server).await,
        vec![
            commit_q(JAN1, JAN1_END),
            commit_q("2024-01-01T00:16:39+00:00", JAN1_END)
        ]
    );
    // Every query ghusage builds (the later pages follow GitHub's links).
    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs.iter()
            .map(|r| r.url.query().unwrap_or(""))
            .filter(|q| !q.contains("marker="))
            .all(|q| q.contains("sort=committer-date") && q.contains("order=asc"))
    );
}

#[tokio::test]
async fn exactly_1000_results_need_no_second_query() {
    let server = MockServer::start().await;
    let all = commits_on_jan1(&widget(), 0, 1000);
    mount_search(&server, &commit_q(JAN1, JAN1_END), "all", 1000, &all, None).await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete, "{:?}", r.reason);
    assert_eq!(r.items.len(), 1000);
    assert_eq!(server.received_requests().await.unwrap().len(), 10);
}

#[tokio::test]
async fn a_second_with_more_than_1000_commits_is_partial_and_the_search_goes_on() {
    // The first query ends at 00:16:39. The next one, from that second, is
    // 1000 commits all in that second: only those are available, so the
    // result is partial, and the search continues from the next second.
    let server = MockServer::start().await;
    let first = commits_on_jan1(&widget(), 0, 1000);
    let same_second: Vec<Value> = (999..1999)
        .map(|i| {
            let t = "2024-01-01T00:16:39Z";
            search_commit(&widget(), &sha(i), Some(LOGIN), t, t, 1)
        })
        .collect();
    let after = vec![search_commit(
        &widget(),
        &sha(5000),
        Some(LOGIN),
        "2024-01-01T05:00:00Z",
        "2024-01-01T05:00:00Z",
        1,
    )];
    mount_search(&server, &commit_q(JAN1, JAN1_END), "a", 2200, &first, None).await;
    mount_search(
        &server,
        &commit_q("2024-01-01T00:16:39+00:00", JAN1_END),
        "b",
        1201,
        &same_second,
        None,
    )
    .await;
    mount_search(
        &server,
        &commit_q("2024-01-01T00:16:40+00:00", JAN1_END),
        "c",
        1,
        &after,
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Partial);
    let reason = r.reason.unwrap();
    assert!(
        reason.contains("one-second range 2024-01-01T00:16:39+00:00"),
        "{reason}"
    );
    // 999 before the crowded second, 1000 in it, 1 after.
    assert_eq!(r.items.len(), 2000);
    assert_eq!(server.received_requests().await.unwrap().len(), 21);
}

#[tokio::test]
async fn an_incomplete_page_while_continuing_is_partial() {
    // Page 10 of the first query stays incomplete. The search still goes
    // on from its last commit, and the gap is recorded.
    let server = MockServer::start().await;
    let all = commits_on_jan1(&widget(), 0, 1100);
    mount_search(
        &server,
        &commit_q(JAN1, JAN1_END),
        "i",
        1100,
        &all[0..1000],
        Some(10),
    )
    .await;
    mount_search(
        &server,
        &commit_q("2024-01-01T00:16:39+00:00", JAN1_END),
        "j",
        101,
        &all[999..1100],
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Partial);
    assert!(r.reason.unwrap().contains("incomplete"));
    assert_eq!(r.items.len(), 1100);
}

#[tokio::test]
async fn results_out_of_committer_date_order_fall_back_to_halving_the_period() {
    // If the results are not in ascending committer-date order, the last
    // one does not say where the rest start, so the period is split in
    // halves instead.
    let server = MockServer::start().await;
    let mut first = commits_on_jan1(&widget(), 0, 1000);
    first.swap(500, 999);
    mount_search(&server, &commit_q(JAN1, JAN1_END), "u", 1001, &first, None).await;
    let morning = commits_on_jan1(&widget(), 0, 1001);
    mount_search(
        &server,
        &commit_q(JAN1, "2024-01-01T11:59:59+00:00"),
        "am",
        1001,
        &morning[0..1000],
        None,
    )
    .await;
    mount_search(
        &server,
        &commit_q("2024-01-01T00:16:39+00:00", "2024-01-01T11:59:59+00:00"),
        "am2",
        2,
        &morning[999..1001],
        None,
    )
    .await;
    mount_search(
        &server,
        &commit_q("2024-01-01T12:00:00+00:00", JAN1_END),
        "pm",
        0,
        &[],
        None,
    )
    .await;
    first_page(
        &server,
        "commits",
        &commit_q("2024-01-01T12:00:00+00:00", JAN1_END),
        search_page(0, false, vec![]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete, "{:?}", r.reason);
    assert_eq!(r.items.len(), 1001);
}

#[tokio::test]
async fn results_over_the_cap_that_do_not_arrive_fall_back_to_halving_the_period() {
    // The total is over the cap but the page holds no results, so there
    // is no last committer date to continue from.
    let server = MockServer::start().await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(1500, false, vec![]),
        None,
    )
    .await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, "2024-01-01T11:59:59+00:00"),
        search_page(1, false, commits_on_jan1(&widget(), 0, 1)),
        None,
    )
    .await;
    first_page(
        &server,
        "commits",
        &commit_q("2024-01-01T12:00:00+00:00", JAN1_END),
        search_page(0, false, vec![]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete, "{:?}", r.reason);
    assert_eq!(r.items.len(), 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn split_floor_reached_is_partial() {
    let server = MockServer::start().await;
    let p = period("2024-01-01T00:00:00Z", "2024-01-01T00:00:01Z");
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1),
        search_page(1200, false, commits_on_jan1(&widget(), 0, 1)),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, p, false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Partial);
    assert!(r.reason.unwrap().contains("1200"));
    assert_eq!(r.items.len(), 1);
}

#[tokio::test]
async fn incomplete_results_are_partial() {
    let server = MockServer::start().await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(5, true, commits_on_jan1(&widget(), 0, 5)),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Partial);
    assert!(r.reason.unwrap().contains("incomplete"));
    assert_eq!(r.items.len(), 5);
}

#[tokio::test]
async fn a_page_reported_incomplete_once_is_fetched_again() {
    // GitHub times out a search now and then; the retry returns the full
    // page, so the result is complete.
    let server = MockServer::start().await;
    let items = commits_on_jan1(&widget(), 0, 5);
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .and(query_param("q", commit_q(JAN1, JAN1_END).as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(
            5,
            true,
            items[0..2].to_vec(),
        )))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(5, false, items.clone()),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    assert_eq!(r.items.len(), 5);
}

#[tokio::test]
async fn unreadable_items_make_the_result_partial() {
    let server = MockServer::start().await;
    let mut broken = search_commit(
        &widget(),
        &sha(2),
        Some(LOGIN),
        "2024-01-01T01:00:00Z",
        "2024-01-01T01:00:00Z",
        1,
    );
    broken["repository"] = Value::Null;
    let mut no_date = search_commit(
        &widget(),
        &sha(3),
        Some(LOGIN),
        "2024-01-01T01:00:00Z",
        "2024-01-01T01:00:00Z",
        1,
    );
    no_date["commit"]["committer"] = Value::Null;
    let ok = search_commit(
        &widget(),
        &sha(1),
        Some(LOGIN),
        "2024-01-01T01:00:00Z",
        "2024-01-01T01:00:00Z",
        1,
    );
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(3, false, vec![ok, broken, no_date]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.items.len(), 1);
    assert_eq!(r.status, CoverageStatus::Partial);
}

#[tokio::test]
async fn a_result_of_the_wrong_shape_makes_the_commit_search_partial() {
    let server = MockServer::start().await;
    let ok = search_commit(
        &widget(),
        &sha(1),
        Some(LOGIN),
        "2024-01-01T01:00:00Z",
        "2024-01-01T01:00:00Z",
        1,
    );
    let mut wrong_type = ok.clone();
    wrong_type["sha"] = json!(42);
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(2, false, vec![ok, wrong_type]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.items.len(), 1);
    assert_eq!(r.status, CoverageStatus::Partial);
    let reason = r.reason.unwrap();
    assert!(
        reason.contains("1 commit search result(s) could not be read"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_result_whose_repository_cannot_be_read_makes_the_commit_search_partial() {
    let server = MockServer::start().await;
    let ok = search_commit(
        &widget(),
        &sha(1),
        Some(LOGIN),
        "2024-01-01T01:00:00Z",
        "2024-01-01T01:00:00Z",
        1,
    );
    let mut no_repository = search_commit(
        &widget(),
        &sha(2),
        Some(LOGIN),
        "2024-01-01T02:00:00Z",
        "2024-01-01T02:00:00Z",
        1,
    );
    no_repository["repository"]["node_id"] = Value::Null;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(2, false, vec![ok, no_repository]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.items.len(), 1);
    assert_eq!(r.status, CoverageStatus::Partial);
    let reason = r.reason.unwrap();
    assert!(
        reason.contains("1 commit search result(s) could not be read"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_result_without_a_committer_date_does_not_stop_the_search_from_continuing() {
    // The 501st result has no committer date, so it has no place in the
    // order. The search still goes on from the last result that has one,
    // and the unreadable result makes the outcome partial.
    let server = MockServer::start().await;
    let mut all = commits_on_jan1(&widget(), 0, 1450);
    all[500]["commit"]["committer"] = Value::Null;
    mount_search(
        &server,
        &commit_q(JAN1, JAN1_END),
        "first",
        1450,
        &all[0..1000],
        None,
    )
    .await;
    mount_search(
        &server,
        &commit_q("2024-01-01T00:16:39+00:00", JAN1_END),
        "rest",
        451,
        &all[999..1450],
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(
        queries(&server).await,
        vec![
            commit_q(JAN1, JAN1_END),
            commit_q("2024-01-01T00:16:39+00:00", JAN1_END)
        ]
    );
    assert_eq!(r.items.len(), 1449);
    assert_eq!(r.status, CoverageStatus::Partial);
    let reason = r.reason.unwrap();
    assert!(
        reason.contains("1 commit search result(s) could not be read"),
        "{reason}"
    );
}

#[tokio::test]
async fn search_items_that_are_not_an_array_are_an_error() {
    let server = MockServer::start().await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        json!({ "total_count": 1, "incomplete_results": false, "items": {} }),
        None,
    )
    .await;
    let err = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::InvalidResponse(_)), "{err:?}");
}

#[tokio::test]
async fn commit_without_linked_user_has_unknown_actor() {
    let server = MockServer::start().await;
    let item = search_commit(
        &widget(),
        &sha(1),
        None,
        "2024-01-01T01:00:00Z",
        "2024-01-01T01:00:00Z",
        1,
    );
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(1, false, vec![item]),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert!(r.items[0].event.actor.is_unknown());
}

#[tokio::test]
async fn public_only_restricts_the_query_and_drops_private_repositories() {
    let server = MockServer::start().await;
    let items = vec![
        search_commit(
            &widget(),
            &sha(1),
            Some(LOGIN),
            "2024-01-01T01:00:00Z",
            "2024-01-01T01:00:00Z",
            1,
        ),
        search_commit(
            &gadget(),
            &sha(2),
            Some(LOGIN),
            "2024-01-01T02:00:00Z",
            "2024-01-01T02:00:00Z",
            1,
        ),
    ];
    first_page(
        &server,
        "commits",
        &format!("{} is:public", commit_q(JAN1, JAN1_END)),
        search_page(2, false, items),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), true)
        .await
        .unwrap();
    assert_eq!(r.items.len(), 1);
    assert_eq!(r.items[0].repository.id, "R_widget");
}

#[tokio::test]
async fn failure_mid_pagination_is_an_error() {
    let server = MockServer::start().await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(150, false, commits_on_jan1(&widget(), 0, 100)),
        Some(link_to(&server, "commits", "f", 2)),
    )
    .await;
    Mock::given(path("/search/commits"))
        .and(query_param("marker", "f"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let err = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::Http { status: 502, .. }), "{err:?}");
}

#[tokio::test]
async fn pagination_link_to_another_host_is_refused() {
    let server = MockServer::start().await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(150, false, commits_on_jan1(&widget(), 0, 100)),
        Some("<https://evil.example.com/search/commits?page=2>; rel=\"next\"".to_string()),
    )
    .await;
    let err = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::InvalidResponse(_)), "{err:?}");
}

fn issue_q(kind: &str) -> String {
    format!("involves:{LOGIN} {kind} updated:>={JAN1}")
}

#[tokio::test]
async fn issue_search_never_returns_pull_requests() {
    let server = MockServer::start().await;
    let items = vec![
        search_issue("acme", "widget", 1, "I_1", false, "2024-01-01T05:00:00Z"),
        // GitHub would not return this for is:issue, but if it does it is dropped.
        search_issue("acme", "widget", 2, "PR_2", true, "2024-01-01T06:00:00Z"),
    ];
    first_page(
        &server,
        "issues",
        &issue_q("is:issue"),
        search_page(2, false, items),
        None,
    )
    .await;
    let r = client(&server)
        .search_issues(
            &format!("involves:{LOGIN}"),
            IssueKind::Issue,
            jan1().start,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.items.len(), 1);
    let i = &r.items[0];
    assert_eq!(i.node_id, "I_1");
    assert_eq!(i.kind, IssueKind::Issue);
    assert_eq!(
        (i.owner.as_str(), i.name.as_str(), i.number),
        ("acme", "widget", 1)
    );
    assert_eq!(i.updated_at, ts("2024-01-01T05:00:00Z"));
}

#[tokio::test]
async fn a_result_of_the_wrong_shape_makes_the_issue_search_partial() {
    let server = MockServer::start().await;
    let mut wrong_type = search_issue("acme", "widget", 3, "PR_3", true, "2024-01-01T07:00:00Z");
    wrong_type["number"] = json!("three");
    let items = vec![
        search_issue("acme", "widget", 2, "PR_2", true, "2024-01-01T06:00:00Z"),
        wrong_type,
    ];
    first_page(
        &server,
        "issues",
        &issue_q("is:pr"),
        search_page(2, false, items),
        None,
    )
    .await;
    let r = client(&server)
        .search_issues(
            &format!("involves:{LOGIN}"),
            IssueKind::PullRequest,
            jan1().start,
            false,
        )
        .await
        .unwrap();
    let ids: Vec<_> = r.items.iter().map(|i| i.node_id.as_str()).collect();
    assert_eq!(ids, vec!["PR_2"]);
    assert_eq!(r.status, CoverageStatus::Partial);
    let reason = r.reason.unwrap();
    assert!(
        reason.contains("1 issue search result(s) could not be read"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_result_missing_a_required_field_makes_the_issue_search_partial() {
    let server = MockServer::start().await;
    let mut no_node_id = search_issue("acme", "widget", 3, "PR_3", true, "2024-01-01T07:00:00Z");
    no_node_id["node_id"] = Value::Null;
    let mut no_updated_at = search_issue("acme", "widget", 4, "PR_4", true, "2024-01-01T08:00:00Z");
    no_updated_at.as_object_mut().unwrap().remove("updated_at");
    let items = vec![
        search_issue("acme", "widget", 2, "PR_2", true, "2024-01-01T06:00:00Z"),
        no_node_id,
        no_updated_at,
    ];
    first_page(
        &server,
        "issues",
        &issue_q("is:pr"),
        search_page(3, false, items),
        None,
    )
    .await;
    let r = client(&server)
        .search_issues(
            &format!("involves:{LOGIN}"),
            IssueKind::PullRequest,
            jan1().start,
            false,
        )
        .await
        .unwrap();
    let ids: Vec<_> = r.items.iter().map(|i| i.node_id.as_str()).collect();
    assert_eq!(ids, vec!["PR_2"]);
    assert_eq!(r.status, CoverageStatus::Partial);
    let reason = r.reason.unwrap();
    assert!(
        reason.contains("2 issue search result(s) could not be read"),
        "{reason}"
    );
}

#[tokio::test]
async fn pull_request_search_returns_pull_requests() {
    let server = MockServer::start().await;
    let items = vec![
        search_issue("acme", "widget", 2, "PR_2", true, "2024-01-01T06:00:00Z"),
        search_issue("other", "repo", 9, "PR_9", true, "2024-01-01T07:00:00Z"),
    ];
    first_page(
        &server,
        "issues",
        &format!("{} is:public", issue_q("is:pr")),
        search_page(2, false, items),
        None,
    )
    .await;
    let r = client(&server)
        .search_issues(
            &format!("involves:{LOGIN}"),
            IssueKind::PullRequest,
            jan1().start,
            true,
        )
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    let ids: Vec<_> = r.items.iter().map(|i| i.node_id.as_str()).collect();
    assert_eq!(ids, vec!["PR_2", "PR_9"]);
    assert!(r.items.iter().all(|i| i.kind == IssueKind::PullRequest));
}

#[tokio::test]
async fn issue_search_over_1000_splits_and_deduplicates() {
    let server = MockServer::start().await;
    // Everything updated since January 1 is more than one query returns.
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param("q", issue_q("is:pr")))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(1001, false, vec![])))
        .with_priority(1)
        .mount(&server)
        .await;
    // The earlier half ends where the later one starts; only the later half
    // stays without an upper bound.
    let a = search_issue("acme", "widget", 1, "PR_1", true, "2024-01-01T05:00:00Z");
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param_contains(
            "q",
            format!("involves:{LOGIN} is:pr updated:{JAN1}.."),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(
            1,
            false,
            vec![a.clone()],
        )))
        .with_priority(2)
        .mount(&server)
        .await;
    // The same PR shows up in the later half too (it was updated again).
    let mut a2 = a.clone();
    a2["updated_at"] = json!("2024-01-02T05:00:00Z");
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param_contains(
            "q",
            format!("involves:{LOGIN} is:pr updated:>="),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(1, false, vec![a2])))
        .with_priority(3)
        .mount(&server)
        .await;
    let r = client(&server)
        .search_issues(
            &format!("involves:{LOGIN}"),
            IssueKind::PullRequest,
            jan1().start,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.items.len(), 1);
    assert_eq!(r.status, CoverageStatus::Complete);
    let queries: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "q")
                .map(|(_, v)| v.into_owned())
        })
        .collect();
    assert_eq!(queries.len(), 3, "{queries:?}");
    assert_eq!(queries[0], issue_q("is:pr"));
    let earlier_end = queries[1]
        .strip_prefix(&format!("involves:{LOGIN} is:pr updated:{JAN1}.."))
        .unwrap_or_else(|| panic!("{queries:?}"));
    let later_start = queries[2]
        .strip_prefix(&format!("involves:{LOGIN} is:pr updated:>="))
        .unwrap_or_else(|| panic!("{queries:?}"));
    let earlier_end: jiff::Timestamp = earlier_end.parse().unwrap();
    let later_start: jiff::Timestamp = later_start.parse().unwrap();
    assert_eq!(later_start.as_second(), earlier_end.as_second() + 1);
}

#[tokio::test]
async fn results_added_while_paging_are_still_fetched() {
    // The first page says 150 results (two pages), but by the time page 2 is
    // read a third page exists and page 2 links to it.
    let server = MockServer::start().await;
    let all = commits_on_jan1(&widget(), 0, 250);
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(150, false, all[0..100].to_vec()),
        Some(link_to(&server, "commits", "g", 2)),
    )
    .await;
    later_page(
        &server,
        "commits",
        "g",
        2,
        search_page(250, false, all[100..200].to_vec()),
        Some(link_to(&server, "commits", "g", 3)),
    )
    .await;
    later_page(
        &server,
        "commits",
        "g",
        3,
        search_page(250, false, all[200..250].to_vec()),
        None,
    )
    .await;
    let r = client(&server)
        .search_commits(LOGIN, jan1(), false)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    assert_eq!(r.items.len(), 250);
}

async fn search_excluding(server: &MockServer, excluded: &[String]) -> Vec<String> {
    let r = client(server)
        .search_commits_in(LOGIN, jan1(), false, CommitSearchScope::All, excluded)
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    queries(server).await
}

#[tokio::test]
async fn excluded_repositories_are_left_out_of_every_query_of_the_search() {
    let excluding = |lo, hi| format!("{} -repo:acme/widget -repo:acme/tool", commit_q(lo, hi));
    let all = commits_on_jan1(&gadget(), 0, 1451);
    let server = MockServer::start().await;
    mount_search(
        &server,
        &excluding(JAN1, JAN1_END),
        "a",
        1451,
        &all[0..1000],
        None,
    )
    .await;
    let rest = excluding("2024-01-01T00:16:39+00:00", JAN1_END);
    mount_search(&server, &rest, "b", 452, &all[999..], None).await;
    let excluded = ["acme/widget".to_owned(), "acme/tool".to_owned()];
    let sent = search_excluding(&server, &excluded).await;
    assert_eq!(sent, [excluding(JAN1, JAN1_END), rest]);
}

#[tokio::test]
async fn a_rejected_query_is_sent_again_without_exclusions() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .and(query_param_contains("q", "-repo:"))
        .respond_with(ResponseTemplate::new(422))
        .expect(1)
        .mount(&server)
        .await;
    first_page(
        &server,
        "commits",
        &commit_q(JAN1, JAN1_END),
        search_page(0, false, vec![]),
        None,
    )
    .await;
    let sent = search_excluding(&server, &["acme/widget".to_owned()]).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1], commit_q(JAN1, JAN1_END));
}

#[tokio::test]
async fn only_the_first_exclusions_that_fit_in_the_query_are_sent() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_page(0, false, vec![])))
        .mount(&server)
        .await;
    let excluded: Vec<String> = (0..300)
        .map(|i| format!("acme/repository-{i:03}"))
        .collect();
    let sent = search_excluding(&server, &excluded).await;
    let q = &sent[0];
    assert!(q.contains(" -repo:acme/repository-000 "), "{q}");
    assert!(!q.contains("repository-299"), "{q}");
    assert!((3900..4100).contains(&q.len()), "{}", q.len());
}
