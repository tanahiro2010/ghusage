//! Only one search request is in flight at a time, while REST and GraphQL
//! requests still run concurrently beside it.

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
