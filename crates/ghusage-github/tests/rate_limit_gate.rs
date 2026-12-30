//! A primary rate limit holds every request of the limited resource (REST
//! `core`, `graphql` or `search`), not only the request that was limited;
//! a secondary limit on GraphQL or REST holds the requests of every
//! resource (one on a search holds only searches). Waits for
//! secondary limits grow when the limit is hit again before a request
//! succeeds, a request gives up after three limits in a row, and once a
//! request gives up on a rate limit, nothing more of that resource (every
//! resource, after a secondary limit) is sent. Once a response reports
//! that a resource's quota is down to a tenth of its limit, nothing more
//! of it is sent: the requests wait for a reset within a minute, and fail
//! without being sent otherwise. The run's budget per resource stops it
//! the same way. A quota above the reserve holds nothing.

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use ghusage_github::{ApiError, GitHubClient};
use serde_json::json;
use wiremock::matchers::{path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// The backoff base of these tests. The first secondary-limit wait is 60
/// times this.
const BASE: Duration = Duration::from_millis(20);
const MINUTE: Duration = Duration::from_millis(1200);

fn secondary_limit() -> ResponseTemplate {
    ResponseTemplate::new(403).set_body_json(json!({
        "message": "You have exceeded a secondary rate limit. Please wait a few minutes before you try again.",
        "documentation_url": "https://docs.github.com/rest/overview/rate-limits-for-the-rest-api"
    }))
}

fn too_many_requests() -> ResponseTemplate {
    ResponseTemplate::new(429).set_body_json(json!({ "message": "Too Many Requests" }))
}

/// The hourly GraphQL limit, used up: GitHub answers 200 with an error.
fn graphql_exhausted(reset_in_secs: i64) -> ResponseTemplate {
    let reset = jiff::Timestamp::now().as_second() + reset_in_secs;
    ResponseTemplate::new(200)
        .insert_header("x-ratelimit-remaining", "0")
        .insert_header("x-ratelimit-reset", reset.to_string().as_str())
        .insert_header("x-ratelimit-resource", "graphql")
        .set_body_json(json!({
            "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded for user ID 1." }]
        }))
}

fn core_exhausted(reset_in_secs: i64) -> ResponseTemplate {
    let reset = jiff::Timestamp::now().as_second() + reset_in_secs;
    ResponseTemplate::new(403)
        .insert_header("x-ratelimit-limit", "5000")
        .insert_header("x-ratelimit-remaining", "0")
        .insert_header("x-ratelimit-reset", reset.to_string().as_str())
        .insert_header("x-ratelimit-resource", "core")
        .set_body_json(json!({ "message": "API rate limit exceeded for user ID 1." }))
}

/// One request as the server saw it.
#[derive(Debug, Clone)]
struct Arrival {
    at: Instant,
    path: String,
}

/// Answers with the queued responses first, then with `ok`.
struct Scripted {
    queue: Arc<Mutex<VecDeque<ResponseTemplate>>>,
    ok: ResponseTemplate,
    arrivals: Arc<Mutex<Vec<Arrival>>>,
}

impl Respond for Scripted {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        self.arrivals.lock().unwrap().push(Arrival {
            at: Instant::now(),
            path: req.url.path().to_string(),
        });
        self.queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.ok.clone())
    }
}

struct Setup {
    server: MockServer,
    client: Arc<GitHubClient>,
    arrivals: Arc<Mutex<Vec<Arrival>>>,
    graphql: Arc<Mutex<VecDeque<ResponseTemplate>>>,
    rest: Arc<Mutex<VecDeque<ResponseTemplate>>>,
}

impl Setup {
    fn arrivals(&self, path: &str) -> Vec<Arrival> {
        self.arrivals
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.path.starts_with(path))
            .cloned()
            .collect()
    }

    fn queue_graphql(&self, responses: Vec<ResponseTemplate>) {
        self.graphql.lock().unwrap().extend(responses);
    }

    fn queue_rest(&self, responses: Vec<ResponseTemplate>) {
        self.rest.lock().unwrap().extend(responses);
    }

    /// Waits until the client has started its `n`th rate-limit wait.
    async fn waits(&self, n: u64) {
        while self.client.stats().rate_limit_waits < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn repository(
        &self,
        name: &'static str,
    ) -> tokio::task::JoinHandle<(Result<(), ApiError>, Instant)> {
        let c = self.client.clone();
        tokio::spawn(async move {
            let r = c.repository("acme", name).await.map(|_| ());
            (r, Instant::now())
        })
    }

    fn user(
        &self,
        login: &'static str,
    ) -> tokio::task::JoinHandle<(Result<(), ApiError>, Instant)> {
        let c = self.client.clone();
        tokio::spawn(async move {
            let r = c.user(login).await.map(|_| ());
            (r, Instant::now())
        })
    }
}

/// A GraphQL endpoint answering every repository lookup and a REST
/// endpoint answering `/users/{login}`, each after its queued responses.
async fn setup() -> Setup {
    let server = MockServer::start().await;
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    let graphql = Arc::new(Mutex::new(VecDeque::new()));
    let rest = Arc::new(Mutex::new(VecDeque::new()));
    let repo = gql_repo("R_widget", user("acme"), "widget", "PUBLIC", false);
    Mock::given(path("/graphql"))
        .respond_with(Scripted {
            queue: graphql.clone(),
            ok: ResponseTemplate::new(200).set_body_json(gql_data(json!({ "repository": repo }))),
            arrivals: arrivals.clone(),
        })
        .mount(&server)
        .await;
    Mock::given(path_regex("^/users/[a-z]+$"))
        .respond_with(Scripted {
            queue: rest.clone(),
            ok: ResponseTemplate::new(200).set_body_json(rest_user("octocat", "U_octo", "User")),
            arrivals: arrivals.clone(),
        })
        .mount(&server)
        .await;
    let client = Arc::new(client_with(&server, |c| {
        c.concurrency = 8;
        c.max_attempts = 5;
        c.backoff_base = BASE;
    }));
    Setup {
        server,
        client,
        arrivals,
        graphql,
        rest,
    }
}

/// Request `first` is limited with `response`. While it waits, request
/// `second` of the same resource starts, and so does a request of the
/// other resource. Asserts that `second` reached the server only after
/// `wait`, and the other request at once, or after `wait` too when
/// `all_held` (a secondary limit).
async fn held_during_the_wait(
    graphql_limited: bool,
    response: ResponseTemplate,
    wait: Duration,
    all_held: bool,
) {
    let s = setup().await;
    let (same, other) = if graphql_limited {
        s.queue_graphql(vec![response]);
        ("/graphql", "/users/")
    } else {
        s.queue_rest(vec![response]);
        ("/users/", "/graphql")
    };
    let start = |s: &Setup, graphql: bool| {
        if graphql {
            s.repository("a")
        } else {
            s.user("a")
        }
    };
    let first = start(&s, graphql_limited);
    s.waits(1).await;
    let limited_at = s.arrivals(same)[0].at;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let second = start(&s, graphql_limited);
    let (r, other_done) = start(&s, !graphql_limited).await.unwrap();
    r.unwrap();
    first.await.unwrap().0.unwrap();
    second.await.unwrap().0.unwrap();
    if all_held {
        let other_sent = s.arrivals(other)[0].at;
        assert!(
            other_sent - limited_at >= wait,
            "a request of another resource was sent {:?} after a secondary limit",
            other_sent - limited_at
        );
    } else {
        assert!(
            other_done - limited_at < wait / 2,
            "a request of another resource was held for {:?}",
            other_done - limited_at
        );
    }
    assert_eq!(s.arrivals(other).len(), 1);
    let arrivals = s.arrivals(same);
    assert_eq!(arrivals.len(), 3, "{arrivals:?}");
    for a in &arrivals[1..] {
        assert!(
            a.at - limited_at >= wait,
            "sent {:?} after the limit, during the wait",
            a.at - limited_at
        );
    }
    assert_eq!(s.client.stats().rate_limit_waits, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secondary_limit_on_graphql_holds_the_requests_of_every_resource() {
    held_during_the_wait(true, secondary_limit(), MINUTE, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secondary_limit_on_rest_holds_the_requests_of_every_resource() {
    held_during_the_wait(false, secondary_limit(), MINUTE, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_after_holds_the_requests_of_every_resource() {
    let limited = secondary_limit().insert_header("retry-after", "1");
    held_during_the_wait(false, limited, Duration::from_millis(950), true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_after_with_nothing_left_holds_the_requests_of_every_resource() {
    // Retry-After decides, not the reset an hour away.
    let reset = jiff::Timestamp::now().as_second() + 3600;
    let limited = ResponseTemplate::new(403)
        .insert_header("x-ratelimit-limit", "5000")
        .insert_header("x-ratelimit-remaining", "0")
        .insert_header("x-ratelimit-reset", reset.to_string().as_str())
        .insert_header("retry-after", "1")
        .set_body_json(json!({ "message": "API rate limit exceeded for user ID 1." }));
    held_during_the_wait(false, limited, Duration::from_millis(950), true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exhausted_graphql_limit_holds_the_other_graphql_requests_until_the_reset() {
    // The wait lasts until one second after the reset, at least a second.
    held_during_the_wait(
        true,
        graphql_exhausted(1),
        Duration::from_millis(950),
        false,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_requests_without_retry_after_waits_at_least_a_minute() {
    held_during_the_wait(false, too_many_requests(), MINUTE, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn secondary_waits_grow_and_three_limits_in_a_row_give_up_on_every_resource() {
    let s = setup().await;
    s.queue_graphql(vec![
        secondary_limit(),
        secondary_limit(),
        secondary_limit(),
    ]);
    let (r, _) = s.repository("a").await.unwrap();
    assert!(matches!(r, Err(ApiError::RateLimited { .. })), "{r:?}");
    let arrivals = s.arrivals("/graphql");
    assert_eq!(arrivals.len(), 3, "{arrivals:?}");
    let first = arrivals[1].at - arrivals[0].at;
    let second = arrivals[2].at - arrivals[1].at;
    assert!(first >= MINUTE, "first wait {first:?}");
    assert!(first < MINUTE * 2, "first wait {first:?}");
    assert!(second >= MINUTE * 2, "second wait {second:?}");
    let stats = s.client.stats();
    assert_eq!(stats.rate_limit_waits, 2);
    assert_eq!(stats.requests, 3);

    // Nothing more of the resource is sent, nor of the other resources.
    let (r, _) = s.repository("b").await.unwrap();
    assert!(matches!(r, Err(ApiError::RateLimited { .. })), "{r:?}");
    assert_eq!(s.arrivals("/graphql").len(), 3);
    let (r, _) = s.user("octocat").await.unwrap();
    assert!(matches!(r, Err(ApiError::RateLimited { .. })), "{r:?}");
    assert!(s.arrivals("/users/").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_success_resets_the_secondary_wait() {
    let s = setup().await;
    s.queue_rest(vec![secondary_limit()]);
    s.user("a").await.unwrap().0.unwrap();
    s.queue_rest(vec![secondary_limit()]);
    s.user("b").await.unwrap().0.unwrap();
    let arrivals = s.arrivals("/users/");
    assert_eq!(arrivals.len(), 4, "{arrivals:?}");
    let second = arrivals[3].at - arrivals[2].at;
    assert!(second >= MINUTE, "{second:?}");
    assert!(
        second < MINUTE * 2,
        "the wait grew after a success: {second:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_limited_together_do_not_grow_the_wait() {
    // Three lookups are sent at once and all three are limited: one limit,
    // one wait, not three in a row.
    let s = setup().await;
    s.queue_graphql(vec![
        secondary_limit(),
        secondary_limit(),
        secondary_limit(),
    ]);
    let tasks = [s.repository("a"), s.repository("b"), s.repository("c")];
    for t in tasks {
        t.await.unwrap().0.unwrap();
    }
    let arrivals = s.arrivals("/graphql");
    assert_eq!(arrivals.len(), 6, "{arrivals:?}");
    let first = arrivals[0].at;
    let last = arrivals.iter().map(|a| a.at).max().unwrap();
    assert!(
        last - first < MINUTE * 2,
        "the wait grew for requests limited together: {:?}",
        last - first
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exhausted_limit_beyond_the_longest_wait_stops_the_resource() {
    let s = setup().await;
    s.queue_rest(vec![core_exhausted(3600)]);
    let started = Instant::now();
    let (r, _) = s.user("a").await.unwrap();
    match r {
        Err(ApiError::RateLimited { reset_at }) => assert!(reset_at.is_some()),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    // The next REST request is not sent at all.
    let (r, _) = s.user("b").await.unwrap();
    assert!(
        matches!(r, Err(ApiError::RateLimited { reset_at: Some(_) })),
        "{r:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(s.arrivals("/users/").len(), 1);
    // GraphQL is a separate limit.
    s.repository("a").await.unwrap().0.unwrap();
}

/// A successful `/users/{login}` answer reporting `remaining` of `limit`
/// core requests left until `reset_in_secs` from now.
fn core_quota(remaining: u64, limit: u64, reset_in_secs: i64) -> ResponseTemplate {
    let reset = jiff::Timestamp::now().as_second() + reset_in_secs;
    ResponseTemplate::new(200)
        .insert_header("x-ratelimit-limit", limit.to_string().as_str())
        .insert_header("x-ratelimit-remaining", remaining.to_string().as_str())
        .insert_header("x-ratelimit-used", (limit - remaining).to_string().as_str())
        .insert_header("x-ratelimit-reset", reset.to_string().as_str())
        .insert_header("x-ratelimit-resource", "core")
        .set_body_json(rest_user("octocat", "U_octo", "User"))
}

fn spread(arrivals: &[Arrival]) -> Duration {
    let first = arrivals.iter().map(|a| a.at).min().unwrap();
    let last = arrivals.iter().map(|a| a.at).max().unwrap();
    last - first
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quota_down_to_the_reserve_holds_the_requests_until_a_near_reset() {
    let s = setup().await;
    // Three of 5000 left, reset in two to three seconds.
    s.queue_rest(vec![core_quota(3, 5000, 3)]);
    s.user("a").await.unwrap().0.unwrap();
    let tasks = [s.user("b"), s.user("c"), s.user("d")];
    // Another resource is not slowed down.
    let started = Instant::now();
    s.repository("a").await.unwrap().0.unwrap();
    assert!(started.elapsed() < Duration::from_millis(300));
    for t in tasks {
        t.await.unwrap().0.unwrap();
    }
    let arrivals = s.arrivals("/users/");
    assert_eq!(arrivals.len(), 4);
    // After the reset, the requests go out at once.
    let later = &arrivals[1..];
    assert!(
        later
            .iter()
            .all(|a| a.at - arrivals[0].at >= Duration::from_millis(1900)),
        "sent before the reset: {arrivals:?}"
    );
    assert!(spread(later) < Duration::from_millis(300), "{later:?}");
    assert_eq!(s.client.stats().rate_limit_waits, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plentiful_quota_adds_no_delay() {
    let s = setup().await;
    // 12% left, above the tenth kept in reserve.
    s.queue_rest(vec![core_quota(600, 5000, 60)]);
    s.user("a").await.unwrap().0.unwrap();
    let tasks: Vec<_> = (0..8).map(|_| s.user("b")).collect();
    for t in tasks {
        t.await.unwrap().0.unwrap();
    }
    let later = &s.arrivals("/users/")[1..];
    assert_eq!(later.len(), 8);
    assert!(spread(later) < Duration::from_millis(300), "{later:?}");
    assert_eq!(s.client.stats().rate_limit_waits, 0);
}

fn expect_reserve(r: Result<(), ApiError>, resource: &str) {
    match r {
        Err(ApiError::QuotaReserve {
            resource: r,
            reserve: 500,
            ..
        }) if r == resource => {}
        other => panic!("expected QuotaReserve for {resource}, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quota_down_to_the_reserve_with_a_distant_reset_stops_the_resource() {
    let s = setup().await;
    // 8% left, ten minutes to the reset.
    s.queue_rest(vec![core_quota(400, 5000, 600)]);
    s.user("a").await.unwrap().0.unwrap();
    let started = Instant::now();
    let tasks: Vec<_> = (0..4).map(|_| s.user("b")).collect();
    for t in tasks {
        expect_reserve(t.await.unwrap().0, "core");
    }
    assert!(started.elapsed() < Duration::from_millis(300));
    // Nothing more was sent, and GraphQL is a separate limit.
    assert_eq!(s.arrivals("/users/").len(), 1);
    s.repository("a").await.unwrap().0.unwrap();
    assert_eq!(s.client.stats().rate_limit_waits, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_in_flight_count_against_the_reserve() {
    let s = setup().await;
    // Four requests above the reserve. Eight start at once: four are sent,
    // and once their answers report the reserve, the others are not.
    s.queue_rest(vec![core_quota(504, 5000, 600)]);
    s.user("a").await.unwrap().0.unwrap();
    s.queue_rest((0..4).map(|i| core_quota(503 - i, 5000, 600)).collect());
    let tasks: Vec<_> = (0..8).map(|_| s.user("b")).collect();
    let mut sent = 0;
    for t in tasks {
        match t.await.unwrap().0 {
            Ok(()) => sent += 1,
            r => expect_reserve(r, "core"),
        }
    }
    assert_eq!(sent, 4);
    assert_eq!(s.arrivals("/users/").len(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_budget_of_a_resource_stops_it_without_holding_the_others() {
    let s = setup().await;
    let client = Arc::new(client_with(&s.server, |c| {
        c.concurrency = 8;
        c.backoff_base = BASE;
        c.api_budget = "core=3,graphql=100".parse().unwrap();
    }));
    let tasks: Vec<_> = (0..5)
        .map(|_| {
            let c = client.clone();
            tokio::spawn(async move { c.user("a").await.map(|_| ()) })
        })
        .collect();
    let mut sent = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(()) => sent += 1,
            Err(ApiError::BudgetSpent {
                resource: "core",
                budget: 3,
            }) => {}
            other => panic!("expected BudgetSpent, got {other:?}"),
        }
    }
    assert_eq!(sent, 3);
    assert_eq!(s.arrivals("/users/").len(), 3);
    client.repository("acme", "widget").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_left_waits_for_the_reset_instead_of_the_limit() {
    let s = setup().await;
    // The last request of the window succeeded; the next one waits until a
    // second after the reset (in one to two seconds) instead of being
    // limited.
    s.queue_rest(vec![core_quota(0, 5000, 2)]);
    s.user("a").await.unwrap().0.unwrap();
    s.user("b").await.unwrap().0.unwrap();
    let arrivals = s.arrivals("/users/");
    assert_eq!(arrivals.len(), 2);
    let gap = arrivals[1].at - arrivals[0].at;
    assert!(gap >= Duration::from_millis(1900), "{gap:?}");
    assert!(gap < Duration::from_secs(4), "{gap:?}");
    let stats = s.client.stats();
    assert_eq!(stats.rate_limit_waits, 0);
    assert_eq!(stats.retries, 0);
}
