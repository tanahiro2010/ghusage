//! Only one search request is in flight at a time, retries included, while
//! REST and GraphQL requests still run concurrently beside it.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use ghusage_github::IssueKind;
use serde_json::json;
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const LOGIN: &str = "alice";
/// How long every response takes.
const DELAY: Duration = Duration::from_millis(300);
const REQUESTS: usize = 4;

/// Records when each request arrived, then answers with `response` after
/// [`DELAY`].
struct Recorded {
    response: ResponseTemplate,
    arrivals: Arc<Mutex<Vec<(Instant, String)>>>,
}

impl Respond for Recorded {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        self.arrivals
            .lock()
            .unwrap()
            .push((Instant::now(), req.url.path().to_string()));
        self.response.clone().set_delay(DELAY)
    }
}

fn arrivals_of(arrivals: &[(Instant, String)], prefix: &str) -> Vec<Instant> {
    let mut at: Vec<_> = arrivals
        .iter()
        .filter(|(_, p)| p.starts_with(prefix))
        .map(|(at, _)| *at)
        .collect();
    at.sort();
    at
}

#[tokio::test(flavor = "multi_thread")]
async fn one_search_at_a_time_beside_concurrent_rest_and_graphql() {
    let server = MockServer::start().await;
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    let mount = |matcher, response| {
        Mock::given(matcher).respond_with(Recorded {
            response,
            arrivals: arrivals.clone(),
        })
    };
    mount(
        path_regex("^/search/(commits|issues)$"),
        ResponseTemplate::new(200).set_body_json(search_page(0, false, Vec::new())),
    )
    .mount(&server)
    .await;
    mount(
        path_regex("^/users/[a-z]+$"),
        ResponseTemplate::new(200).set_body_json(rest_user("octocat", "U_octo", "User")),
    )
    .mount(&server)
    .await;
    let repo = gql_repo("R_widget", user("acme"), "widget", "PUBLIC", false);
    mount(
        path_regex("^/graphql$"),
        ResponseTemplate::new(200).set_body_json(gql_data(json!({ "repository": repo }))),
    )
    .mount(&server)
    .await;
    let client = Arc::new(client_with(&server, |c| c.concurrency = 16));
    let jan1 = period("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");

    let mut tasks = Vec::new();
    for _ in 0..REQUESTS {
        let c = client.clone();
        tasks.push(tokio::spawn(async move {
            c.search_issues(
                &format!("involves:{LOGIN}"),
                IssueKind::PullRequest,
                jan1.start,
                false,
            )
            .await
            .map(|_| ())
        }));
        let c = client.clone();
        tasks.push(tokio::spawn(async move {
            c.search_commits(LOGIN, jan1, false).await.map(|_| ())
        }));
        let c = client.clone();
        tasks.push(tokio::spawn(
            async move { c.user("octocat").await.map(|_| ()) },
        ));
        let c = client.clone();
        tasks.push(tokio::spawn(async move {
            c.repository("acme", "widget").await.map(|_| ())
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }

    let arrivals = arrivals.lock().unwrap().clone();
    let searches = arrivals_of(&arrivals, "/search/");
    assert_eq!(searches.len(), REQUESTS * 2);
    for pair in searches.windows(2) {
        assert!(
            pair[1] - pair[0] >= DELAY,
            "a search was sent while another was in flight: {:?}",
            pair[1] - pair[0]
        );
    }
    for prefix in ["/users/", "/graphql"] {
        let at = arrivals_of(&arrivals, prefix);
        assert_eq!(at.len(), REQUESTS);
        assert!(
            at[REQUESTS - 1] - at[0] < DELAY / 2,
            "{prefix} requests did not run concurrently: {:?}",
            at[REQUESTS - 1] - at[0]
        );
    }
    assert_eq!(client.stats().requests, (REQUESTS * 4) as u64);
}

/// Answers the first [`REQUESTS`] searches with a used-up `core` limit,
/// then like [`Recorded`]; records the arrivals of the answered ones.
struct LimitedAsCore {
    ok: ResponseTemplate,
    limited: Arc<Mutex<usize>>,
    arrivals: Arc<Mutex<Vec<(Instant, String)>>>,
}

impl Respond for LimitedAsCore {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let mut limited = self.limited.lock().unwrap();
        if *limited < REQUESTS {
            *limited += 1;
            let reset = jiff::Timestamp::now().as_second() + 1;
            return ResponseTemplate::new(403)
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset.to_string().as_str())
                .insert_header("x-ratelimit-resource", "core")
                .set_body_json(json!({ "message": "API rate limit exceeded for user ID 1." }));
        }
        drop(limited);
        self.arrivals
            .lock()
            .unwrap()
            .push((Instant::now(), req.url.path().to_string()));
        self.ok.clone().set_delay(DELAY)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_retried_after_a_core_limit_stay_one_at_a_time() {
    let server = MockServer::start().await;
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    Mock::given(path_regex("^/search/issues$"))
        .respond_with(LimitedAsCore {
            ok: ResponseTemplate::new(200).set_body_json(search_page(0, false, Vec::new())),
            limited: Arc::new(Mutex::new(0)),
            arrivals: arrivals.clone(),
        })
        .mount(&server)
        .await;
    let client = Arc::new(client_with(&server, |c| {
        c.concurrency = 16;
        c.max_attempts = 5;
        c.backoff_base = Duration::from_millis(20);
    }));
    let jan1 = period("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");

    let mut tasks = Vec::new();
    for _ in 0..REQUESTS {
        let c = client.clone();
        tasks.push(tokio::spawn(async move {
            c.search_issues(
                &format!("involves:{LOGIN}"),
                IssueKind::PullRequest,
                jan1.start,
                false,
            )
            .await
            .map(|_| ())
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }

    // The retries waited at the core gate, and still went out one at a time.
    let arrivals = arrivals.lock().unwrap().clone();
    let searches = arrivals_of(&arrivals, "/search/");
    assert_eq!(searches.len(), REQUESTS);
    for pair in searches.windows(2) {
        assert!(
            pair[1] - pair[0] >= DELAY,
            "a retried search was sent while another was in flight: {:?}",
            pair[1] - pair[0]
        );
    }
    assert_eq!(client.stats().rate_limit_waits, REQUESTS as u64);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_search_is_not_held_up_by_other_requests() {
    let server = MockServer::start().await;
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    Mock::given(path_regex("^/search/issues$"))
        .respond_with(Recorded {
            response: ResponseTemplate::new(200).set_body_json(search_page(0, false, Vec::new())),
            arrivals: arrivals.clone(),
        })
        .mount(&server)
        .await;
    let slow = DELAY * 4;
    Mock::given(path_regex("^/users/[a-z]+$"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(rest_user("octocat", "U_octo", "User"))
                .set_delay(slow),
        )
        .mount(&server)
        .await;
    let client = Arc::new(client_with(&server, |c| c.concurrency = 2));
    let jan1 = period("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");

    let start = Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let c = client.clone();
        tasks.push(tokio::spawn(
            async move { c.user("octocat").await.map(|_| ()) },
        ));
    }
    tokio::time::sleep(DELAY / 3).await;
    client
        .search_issues(
            &format!("involves:{LOGIN}"),
            IssueKind::PullRequest,
            jan1.start,
            false,
        )
        .await
        .unwrap();
    let searched = start.elapsed();
    for task in tasks {
        task.await.unwrap().unwrap();
    }

    assert!(
        searched < slow,
        "the search waited for the other requests: {searched:?}"
    );
    assert_eq!(arrivals.lock().unwrap().len(), 1);
}

/// Records the query of each search when it arrives, then answers with an
/// empty page after [`DELAY`].
struct RecordedQueries(Arc<Mutex<Vec<String>>>);

impl Respond for RecordedQueries {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let q = req
            .url
            .query_pairs()
            .find(|(k, _)| k == "q")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        self.0.lock().unwrap().push(q);
        ResponseTemplate::new(200)
            .set_body_json(search_page(0, false, Vec::new()))
            .set_delay(DELAY)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pull_request_searches_go_before_waiting_issue_and_commit_searches() {
    let server = MockServer::start().await;
    let queries = Arc::new(Mutex::new(Vec::new()));
    Mock::given(path_regex("^/search/(commits|issues)$"))
        .respond_with(RecordedQueries(queries.clone()))
        .mount(&server)
        .await;
    let client = Arc::new(client_with(&server, |c| c.concurrency = 16));
    let jan1 = period("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");

    let search = |q: &'static str, kind| {
        let c = client.clone();
        tokio::spawn(async move {
            c.search_issues(q, kind, jan1.start, false)
                .await
                .map(|_| ())
        })
    };
    let mut tasks = vec![search("first", IssueKind::Issue)];
    // Each waits behind the first search, in this order.
    tokio::time::sleep(DELAY / 6).await;
    let c = client.clone();
    tasks.push(tokio::spawn(async move {
        c.search_commits(LOGIN, jan1, false).await.map(|_| ())
    }));
    tokio::time::sleep(DELAY / 6).await;
    tasks.push(search("involves:alice", IssueKind::Issue));
    tokio::time::sleep(DELAY / 6).await;
    tasks.push(search("involves:alice", IssueKind::PullRequest));
    tokio::time::sleep(DELAY / 6).await;
    tasks.push(search("reviewed-by:alice", IssueKind::PullRequest));
    for task in tasks {
        task.await.unwrap().unwrap();
    }

    let order: Vec<String> = queries
        .lock()
        .unwrap()
        .iter()
        .map(|q| q.split(" updated:").next().unwrap().to_string())
        .collect();
    assert_eq!(order.len(), 5);
    assert_eq!(order[0], "first is:issue");
    assert_eq!(order[1], "involves:alice is:pr");
    assert_eq!(order[2], "reviewed-by:alice is:pr");
    assert_eq!(order[3], "involves:alice is:issue");
    assert!(order[4].starts_with("author:alice"), "{order:?}");
}
