//! Issues and repositories fetched several per GraphQL query.

use crate::common::*;
use ghusage_core::coverage::CoverageStatus;
use ghusage_core::model::Repository;
use ghusage_github::{ApiError, IssueBundle};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn repo(name: &str) -> Value {
    gql_repo(
        &format!("R_{name}"),
        gql_actor("Organization", "acme", "O_acme"),
        name,
        "PUBLIC",
        false,
    )
}

fn issue(number: u64) -> Value {
    json!({
        "__typename": "Issue",
        "id": format!("I_{number}"),
        "number": number,
        "title": format!("Issue {number}"),
        "url": format!("https://github.com/acme/widget/issues/{number}"),
        "state": "CLOSED",
        "createdAt": "2024-02-01T10:00:00Z",
        "closedAt": "2024-02-02T10:00:00Z",
        "author": user("carol"),
        "timelineItems": connection(vec![
            tl("ClosedEvent", &format!("CE_{number}"), "2024-02-02T10:00:00Z", user("carol"), json!({})),
        ], false, Some("c1"))
    })
}

fn repo_with_issue(issue: Value) -> Value {
    let mut r = repo("widget");
    r["issueOrPullRequest"] = issue;
    r
}

async fn mount_query(server: &MockServer, query: &str, resp: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains(format!("query {query}")))
        .respond_with(resp)
        .mount(server)
        .await;
}

/// Mounts the single issue query for `number`.
async fn mount_single_issue(server: &MockServer, number: u64) {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("query IssueDetail"))
        .and(body_partial_json(
            json!({ "variables": { "number": number } }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(gql_data(
            json!({ "repository": repo_with_issue(issue(number)) }),
        )))
        .mount(server)
        .await;
}

/// Bodies of the requests sent with GraphQL operation `query`.
async fn requests(server: &MockServer, query: &str) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|r| serde_json::from_slice::<Value>(&r.body).ok())
        .filter(|b| {
            b["query"]
                .as_str()
                .is_some_and(|q| q.contains(&format!("query {query}")))
        })
        .collect()
}

/// A bundle without the time of the fetch itself.
fn timeless(mut b: IssueBundle) -> IssueBundle {
    let t = ts("2000-01-01T00:00:00Z");
    for e in &mut b.events {
        e.observed_at = t;
    }
    b
}

async fn fetched_alone(number: u64) -> IssueBundle {
    let server = MockServer::start().await;
    mount_single_issue(&server, number).await;
    timeless(
        client(&server)
            .fetch_issue("acme", "widget", number)
            .await
            .unwrap(),
    )
}

fn keys(numbers: &[u64]) -> Vec<(&'static str, &'static str, u64)> {
    numbers.iter().map(|n| ("acme", "widget", *n)).collect()
}

#[tokio::test]
async fn batched_issues_match_single_fetches() {
    let server = MockServer::start().await;
    mount_query(
        &server,
        "IssueBatch",
        ResponseTemplate::new(200).set_body_json(gql_data(json!({
            "r0": repo_with_issue(issue(7)),
            "r1": repo_with_issue(issue(8)),
        }))),
    )
    .await;
    let out: Vec<IssueBundle> = client(&server)
        .fetch_issues(&keys(&[7, 8]))
        .await
        .into_iter()
        .map(|r| timeless(r.unwrap()))
        .collect();
    assert_eq!(out, vec![fetched_alone(7).await, fetched_alone(8).await]);
    assert_eq!(out[0].status, CoverageStatus::Complete);
    let batches = requests(&server, "IssueBatch").await;
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0]["variables"],
        json!({ "o0": "acme", "n0": "widget", "k0": 7, "o1": "acme", "n1": "widget", "k1": 8 })
    );
    assert_eq!(requests(&server, "IssueDetail").await.len(), 0);
}

/// A missing issue and an error inside another issue only affect their own
/// results; nothing is asked again.
#[tokio::test]
async fn errors_in_an_issue_batch_stay_with_their_issue() {
    let server = MockServer::start().await;
    mount_query(
        &server,
        "IssueBatch",
        ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "r0": repo_with_issue(issue(7)),
                "r1": repo_with_issue(Value::Null),
                "r2": repo_with_issue(issue(9)),
                "r3": null,
            },
            "errors": [
                {
                    "type": "NOT_FOUND",
                    "path": ["r1", "issueOrPullRequest"],
                    "message": "Could not resolve to an issue or pull request with the number of 4242."
                },
                {
                    "type": "SOMETHING_WENT_WRONG",
                    "path": ["r2", "issueOrPullRequest", "timelineItems", "nodes", 0, "actor"],
                    "message": "Something went wrong while executing your query."
                },
                {
                    "type": "NOT_FOUND",
                    "path": ["r3"],
                    "message": "Could not resolve to a Repository with the name 'acme/gone'."
                }
            ]
        })),
    )
    .await;
    let out = client(&server)
        .fetch_issues(&[
            ("acme", "widget", 7),
            ("acme", "widget", 4242),
            ("acme", "widget", 9),
            ("acme", "gone", 1),
        ])
        .await;
    assert_eq!(out.len(), 4);
    let mut out = out.into_iter();
    let a = timeless(out.next().unwrap().unwrap());
    let missing = out.next().unwrap().unwrap_err();
    let partial = out.next().unwrap().unwrap();
    let gone = out.next().unwrap().unwrap_err();
    assert_eq!(a, fetched_alone(7).await);
    assert!(matches!(missing, ApiError::NotFound(_)), "{missing:?}");
    assert!(missing.to_string().contains("#4242"), "{missing}");
    assert_eq!(partial.status, CoverageStatus::Partial);
    assert_eq!(partial.issue.id, "I_9");
    assert!(matches!(gone, ApiError::NotFound(_)), "{gone:?}");
    assert!(gone.to_string().contains("acme/gone"), "{gone}");
    assert_eq!(requests(&server, "IssueDetail").await.len(), 0);
}

/// Responses that cannot be attributed to single issues: every issue of
/// the batch is fetched again on its own.
#[tokio::test]
async fn unattributable_issue_batch_results_are_fetched_again_one_by_one() {
    let cases: Vec<(&str, ResponseTemplate)> = vec![
        (
            "error without a path",
            ResponseTemplate::new(200).set_body_json(json!({
                "data": { "r0": repo_with_issue(issue(7)), "r1": repo_with_issue(issue(8)) },
                "errors": [{ "message": "Something went wrong while executing your query." }]
            })),
        ),
        ("server error", ResponseTemplate::new(502)),
    ];
    let alone = vec![fetched_alone(7).await, fetched_alone(8).await];
    for (what, resp) in cases {
        let server = MockServer::start().await;
        mount_query(&server, "IssueBatch", resp).await;
        mount_single_issue(&server, 7).await;
        mount_single_issue(&server, 8).await;
        let out: Vec<IssueBundle> = client(&server)
            .fetch_issues(&keys(&[7, 8]))
            .await
            .into_iter()
            .map(|r| timeless(r.unwrap()))
            .collect();
        assert_eq!(out, alone, "{what}");
        assert_eq!(requests(&server, "IssueDetail").await.len(), 2, "{what}");
    }
}

#[tokio::test]
async fn issue_left_out_of_a_batch_is_fetched_again_alone() {
    let server = MockServer::start().await;
    mount_query(
        &server,
        "IssueBatch",
        ResponseTemplate::new(200)
            .set_body_json(gql_data(json!({ "r0": repo_with_issue(issue(7)) }))),
    )
    .await;
    mount_single_issue(&server, 8).await;
    let out: Vec<IssueBundle> = client(&server)
        .fetch_issues(&keys(&[7, 8]))
        .await
        .into_iter()
        .map(|r| timeless(r.unwrap()))
        .collect();
    assert_eq!(out, vec![fetched_alone(7).await, fetched_alone(8).await]);
    let singles = requests(&server, "IssueDetail").await;
    assert_eq!(singles.len(), 1);
    assert_eq!(singles[0]["variables"]["number"], json!(8));
}

#[tokio::test]
async fn rejected_credentials_fail_the_whole_issue_batch_without_retrying() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "message": "Bad credentials",
            "documentation_url": "https://docs.github.com/graphql"
        })))
        .mount(&server)
        .await;
    let out = client(&server).fetch_issues(&keys(&[7, 8])).await;
    assert_eq!(out.len(), 2);
    assert!(out.iter().all(|r| r.as_ref().unwrap_err().is_auth()));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

async fn repository_alone(name: &str) -> Repository {
    let server = MockServer::start().await;
    mount_query(
        &server,
        "RepositoryDetail",
        ResponseTemplate::new(200).set_body_json(gql_data(json!({ "repository": repo(name) }))),
    )
    .await;
    client(&server).repository("acme", name).await.unwrap()
}

#[tokio::test]
async fn batched_repositories_keep_missing_ones_apart() {
    let server = MockServer::start().await;
    mount_query(
        &server,
        "RepositoryBatch",
        ResponseTemplate::new(200).set_body_json(json!({
            "data": { "r0": repo("widget"), "r1": null, "r2": repo("gadget") },
            "errors": [{
                "type": "NOT_FOUND",
                "path": ["r1"],
                "message": "Could not resolve to a Repository with the name 'acme/gone'."
            }]
        })),
    )
    .await;
    let out = client(&server)
        .repositories(&[("acme", "widget"), ("acme", "gone"), ("acme", "gadget")])
        .await;
    assert_eq!(out.len(), 3);
    let mut out = out.into_iter();
    assert_eq!(
        out.next().unwrap().unwrap(),
        repository_alone("widget").await
    );
    let gone = out.next().unwrap().unwrap_err();
    assert!(matches!(gone, ApiError::NotFound(_)), "{gone:?}");
    assert_eq!(
        out.next().unwrap().unwrap(),
        repository_alone("gadget").await
    );
    let batches = requests(&server, "RepositoryBatch").await;
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0]["variables"],
        json!({ "o0": "acme", "n0": "widget", "o1": "acme", "n1": "gone", "o2": "acme", "n2": "gadget" })
    );
    assert_eq!(requests(&server, "RepositoryDetail").await.len(), 0);
}

/// Responses that cannot be attributed to single repositories: every
/// repository of the batch is fetched again on its own.
#[tokio::test]
async fn unattributable_repository_batch_results_are_fetched_again_one_by_one() {
    let cases: Vec<(&str, ResponseTemplate)> = vec![
        (
            "error outside the batch",
            ResponseTemplate::new(200).set_body_json(json!({
                "data": { "r0": repo("widget") },
                "errors": [{ "type": "SOMETHING_WENT_WRONG", "path": ["r9"], "message": "?" }]
            })),
        ),
        ("server error", ResponseTemplate::new(502)),
    ];
    let alone = vec![
        repository_alone("widget").await,
        repository_alone("gadget").await,
    ];
    for (what, resp) in cases {
        let server = MockServer::start().await;
        mount_query(&server, "RepositoryBatch", resp).await;
        for name in ["widget", "gadget"] {
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .and(body_string_contains("query RepositoryDetail"))
                .and(body_partial_json(json!({ "variables": { "name": name } })))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(gql_data(json!({ "repository": repo(name) }))),
                )
                .mount(&server)
                .await;
        }
        let out: Vec<Repository> = client(&server)
            .repositories(&[("acme", "widget"), ("acme", "gadget")])
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(out, alone, "{what}");
        assert_eq!(
            requests(&server, "RepositoryDetail").await.len(),
            2,
            "{what}"
        );
    }
}

#[tokio::test]
async fn rejected_credentials_fail_the_whole_repository_batch_without_retrying() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "message": "Bad credentials",
            "documentation_url": "https://docs.github.com/graphql"
        })))
        .mount(&server)
        .await;
    let out = client(&server)
        .repositories(&[("acme", "widget"), ("acme", "gadget")])
        .await;
    assert_eq!(out.len(), 2);
    assert!(out.iter().all(|r| r.as_ref().unwrap_err().is_auth()));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn repository_left_out_of_a_batch_is_fetched_again_alone() {
    let server = MockServer::start().await;
    mount_query(
        &server,
        "RepositoryBatch",
        ResponseTemplate::new(200).set_body_json(gql_data(json!({ "r0": repo("widget") }))),
    )
    .await;
    mount_query(
        &server,
        "RepositoryDetail",
        ResponseTemplate::new(200).set_body_json(gql_data(json!({ "repository": repo("gadget") }))),
    )
    .await;
    let out: Vec<Repository> = client(&server)
        .repositories(&[("acme", "widget"), ("acme", "gadget")])
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(out[0].id, "R_widget");
    assert_eq!(out[1].id, "R_gadget");
    let singles = requests(&server, "RepositoryDetail").await;
    assert_eq!(singles.len(), 1);
    assert_eq!(singles[0]["variables"]["name"], json!("gadget"));
}

/// Further timeline pages of a batched issue are fetched for that issue.
#[tokio::test]
async fn timeline_of_a_batched_issue_continues_on_its_own() {
    let server = MockServer::start().await;
    let mut long = issue(8);
    long["timelineItems"] = connection(
        vec![tl(
            "ClosedEvent",
            "CE_8",
            "2024-02-02T10:00:00Z",
            user("carol"),
            json!({}),
        )],
        true,
        Some("c8"),
    );
    mount_query(
        &server,
        "IssueBatch",
        ResponseTemplate::new(200).set_body_json(gql_data(json!({
            "r0": repo_with_issue(issue(7)),
            "r1": repo_with_issue(long),
        }))),
    )
    .await;
    mount_query(
        &server,
        "IssueTimelinePage",
        ResponseTemplate::new(200).set_body_json(gql_data(
            json!({ "node": { "timelineItems": connection(vec![
            tl("ReopenedEvent", "RE_8", "2024-02-03T10:00:00Z", user("carol"), json!({}))
        ], false, Some("c9")) } }),
        )),
    )
    .await;
    let out: Vec<IssueBundle> = client(&server)
        .fetch_issues(&keys(&[7, 8]))
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(out[1].status, CoverageStatus::Complete);
    assert_eq!(out[1].events.len(), out[0].events.len() + 1);
    let pages = requests(&server, "IssueTimelinePage").await;
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0]["variables"], json!({ "id": "I_8", "after": "c8" }));
}
