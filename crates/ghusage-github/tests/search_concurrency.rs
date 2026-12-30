//! At most two search requests are in flight at a time, retries included,
//! while REST and GraphQL requests still run concurrently beside them. Once
//! a search has a second page or hits a secondary rate limit, searches go
//! one at a time.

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

fn assert_at_most_two_at_once(searches: &[Instant]) {
    for three in searches.windows(3) {
        assert!(
            three[2] - three[0] >= DELAY,
            "a search was sent while two others were in flight: {:?}",
            three[2] - three[0]
        );
    }
}

fn assert_one_at_a_time(searches: &[Instant]) {
    for pair in searches.windows(2) {
        assert!(
            pair[1] - pair[0] >= DELAY,
            "a search was sent while another was in flight: {:?}",
            pair[1] - pair[0]
        );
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
async fn at_most_two_searches_at_a_time_beside_concurrent_rest_and_graphql() {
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
    assert_at_most_two_at_once(&searches);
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
async fn searches_retried_after_a_core_limit_stay_at_most_two_at_a_time() {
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

    // The retries waited at the core gate, and still went out at most two
    // at a time.
    let arrivals = arrivals.lock().unwrap().clone();
    let searches = arrivals_of(&arrivals, "/search/");
    assert_eq!(searches.len(), REQUESTS);
    assert_at_most_two_at_once(&searches);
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
        async move {
            c.search_issues(q, kind, jan1.start, false)
                .await
                .map(|_| ())
        }
    };
    let commits = {
        let c = client.clone();
        async move { c.search_commits(LOGIN, jan1, false).await.map(|_| ()) }
    };
    let (first, second, commits, issue_involves, pr_involves, pr_reviewed) = tokio::join!(
        biased;
        search("first", IssueKind::Issue),
        search("second", IssueKind::Issue),
        commits,
        search("involves:alice", IssueKind::Issue),
        search("involves:alice", IssueKind::PullRequest),
        search("reviewed-by:alice", IssueKind::PullRequest),
    );
    first.unwrap();
    second.unwrap();
    commits.unwrap();
    issue_involves.unwrap();
    pr_involves.unwrap();
    pr_reviewed.unwrap();

    let order: Vec<String> = queries
        .lock()
        .unwrap()
        .iter()
        .map(|q| q.split(" updated:").next().unwrap().to_string())
        .collect();
    assert_eq!(order.len(), 6);
    order[..2].iter().for_each(|q| {
        assert!(
            ["first is:issue", "second is:issue"].contains(&q.as_str()),
            "{order:?}"
        );
    });
    assert!(
        order[2..4].contains(&"involves:alice is:pr".to_string()),
        "{order:?}"
    );
    assert!(
        order[2..4].contains(&"reviewed-by:alice is:pr".to_string()),
        "{order:?}"
    );
    assert!(
        order[4..].contains(&"involves:alice is:issue".to_string()),
        "{order:?}"
    );
    assert!(
        order[4..].iter().any(|q| q.starts_with("author:alice")),
        "{order:?}"
    );
}

/// Answers searches like [`Recorded`], except that the first page of the
/// search for `paged` links to a second page, and the first search
/// request gets `first` when set.
struct Paged {
    server: String,
    first: Option<ResponseTemplate>,
    answered: Arc<Mutex<usize>>,
    arrivals: Arc<Mutex<Vec<(Instant, String)>>>,
}

impl Respond for Paged {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let mut answered = self.answered.lock().unwrap();
        *answered += 1;
        if *answered == 1
            && let Some(first) = &self.first
        {
            return first.clone();
        }
        drop(answered);
        self.arrivals
            .lock()
            .unwrap()
            .push((Instant::now(), req.url.path().to_string()));
        let query = |key: &str| {
            req.url
                .query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
        };
        let paged = query("q").is_some_and(|q| q.starts_with("paged"));
        let response = if paged && query("page").is_none() {
            let mut next = req.url.clone();
            next.query_pairs_mut().append_pair("page", "2");
            let next = format!("{}{}?{}", self.server, next.path(), next.query().unwrap());
            ResponseTemplate::new(200)
                .set_body_json(search_page(150, false, Vec::new()))
                .insert_header("link", format!("<{next}>; rel=\"next\"").as_str())
        } else {
            ResponseTemplate::new(200).set_body_json(search_page(0, false, Vec::new()))
        };
        response.set_delay(DELAY)
    }
}

async fn paged_server(
    first: Option<ResponseTemplate>,
) -> (MockServer, Arc<Mutex<Vec<(Instant, String)>>>) {
    let server = MockServer::start().await;
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    Mock::given(path_regex("^/search/issues$"))
        .respond_with(Paged {
            server: server.uri(),
            first,
            answered: Arc::new(Mutex::new(0)),
            arrivals: arrivals.clone(),
        })
        .mount(&server)
        .await;
    (server, arrivals)
}

/// Runs [`REQUESTS`] searches at once and returns when each was answered.
async fn searches_at_once(client: &Arc<ghusage_github::GitHubClient>) -> Instant {
    let jan1 = period("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");
    let start = Instant::now();
    let tasks: Vec<_> = (0..REQUESTS)
        .map(|_| {
            let c = client.clone();
            tokio::spawn(async move {
                c.search_issues("others", IssueKind::Issue, jan1.start, false)
                    .await
                    .map(|_| ())
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    start
}

fn searches_since(arrivals: &Mutex<Vec<(Instant, String)>>, start: Instant) -> Vec<Instant> {
    let arrivals = arrivals.lock().unwrap().clone();
    arrivals_of(&arrivals, "/search/")
        .into_iter()
        .filter(|at| *at >= start)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn two_searches_overlap_while_no_search_has_needed_a_second_page() {
    let (server, arrivals) = paged_server(None).await;
    let client = Arc::new(client_with(&server, |c| c.concurrency = 16));

    let start = searches_at_once(&client).await;

    let searches = searches_since(&arrivals, start);
    assert_eq!(searches.len(), REQUESTS);
    assert!(
        searches[1] - searches[0] < DELAY / 2,
        "the first two searches did not overlap: {:?}",
        searches[1] - searches[0]
    );
    assert_at_most_two_at_once(&searches);
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_go_one_at_a_time_once_a_search_has_needed_a_second_page() {
    let (server, arrivals) = paged_server(None).await;
    let client = Arc::new(client_with(&server, |c| c.concurrency = 16));
    let jan1 = period("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");
    client
        .search_issues("paged", IssueKind::Issue, jan1.start, false)
        .await
        .unwrap();
    assert_eq!(arrivals.lock().unwrap().len(), 2);

    let start = searches_at_once(&client).await;

    let searches = searches_since(&arrivals, start);
    assert_eq!(searches.len(), REQUESTS);
    assert_one_at_a_time(&searches);
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_go_one_at_a_time_after_a_secondary_limit_on_a_search() {
    let limit = ResponseTemplate::new(403).set_body_json(json!({
        "message": "You have exceeded a secondary rate limit. Please wait a few minutes before you try again."
    }));
    let (server, arrivals) = paged_server(Some(limit)).await;
    let client = Arc::new(client_with(&server, |c| {
        c.concurrency = 16;
        c.backoff_base = Duration::from_millis(2);
    }));
    let jan1 = period("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");
    client
        .search_issues("limited", IssueKind::Issue, jan1.start, false)
        .await
        .unwrap();
    assert_eq!(client.stats().rate_limit_waits, 1);

    let start = searches_at_once(&client).await;

    let searches = searches_since(&arrivals, start);
    assert_eq!(searches.len(), REQUESTS);
    assert_one_at_a_time(&searches);
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_go_one_at_a_time_with_one_request_at_a_time() {
    let (server, arrivals) = paged_server(None).await;
    let client = Arc::new(client_with(&server, |c| c.concurrency = 1));

    let start = searches_at_once(&client).await;

    let searches = searches_since(&arrivals, start);
    assert_eq!(searches.len(), REQUESTS);
    assert_one_at_a_time(&searches);
}
