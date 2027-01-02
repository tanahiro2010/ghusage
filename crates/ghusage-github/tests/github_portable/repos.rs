//! Repository discovery and default-branch commit listing.

use crate::common::*;
use ghusage_core::coverage::CoverageStatus;
use ghusage_core::model::{ActorKind, EventId, EventType, Repository, Source, Visibility};
use ghusage_github::{ApiError, StoredResponse};
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const LOGIN: &str = "alice";

/// An item of `GET /user/repos` with the viewer's permissions.
fn listed(node_id: &str, owner: &str, name: &str, private: bool, pushed_at: Option<&str>) -> Value {
    let owner_type = if owner == LOGIN {
        "User"
    } else {
        "Organization"
    };
    let mut v = rest_repo(node_id, owner, owner_type, name, private, false);
    v["pushed_at"] = json!(pushed_at);
    v["visibility"] = json!(if private { "private" } else { "public" });
    v["permissions"] = json!({
        "admin": owner == LOGIN, "maintain": owner == LOGIN, "push": true,
        "triage": true, "pull": true
    });
    v
}

/// One item of `GET /repos/{owner}/{name}/commits`.
fn list_commit(
    repo: &Value,
    sha: &str,
    author: Option<&str>,
    author_date: &str,
    committer_date: &str,
    parents: usize,
) -> Value {
    let mut v = search_commit(repo, sha, author, author_date, committer_date, parents);
    let obj = v.as_object_mut().unwrap();
    obj.remove("repository");
    obj.remove("score");
    v
}

fn widget() -> Value {
    rest_repo("R_widget", "acme", "Organization", "widget", false, false)
}

fn widget_repo() -> Repository {
    Repository {
        id: "R_widget".into(),
        owner: "acme".into(),
        name: "widget".into(),
        owner_kind: ActorKind::Organization,
        visibility: Visibility::Public,
        is_fork: false,
        viewer_permission: Some("WRITE".into()),
        accessible: true,
        url: Some("https://github.com/acme/widget".into()),
    }
}

fn jan() -> ghusage_core::time::Period {
    period("2024-01-10T00:00:00Z", "2024-01-20T00:00:00Z")
}

#[tokio::test]
async fn viewer_repositories_are_paged_until_older_than_the_start() {
    let server = MockServer::start().await;
    let page1 = vec![
        listed("R_a", LOGIN, "a", false, Some("2024-01-25T00:00:00Z")),
        listed("R_b", "acme", "b", true, Some("2024-01-15T00:00:00Z")),
    ];
    let page2 = vec![
        listed("R_c", "acme", "c", false, Some("2024-01-10T00:00:00Z")),
        // Older than the start: paging stops after this page.
        listed("R_d", "acme", "d", false, Some("2024-01-09T23:59:59Z")),
        listed("R_e", "acme", "e", false, Some("2023-06-01T00:00:00Z")),
    ];
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .and(query_param(
            "affiliation",
            "owner,collaborator,organization_member",
        ))
        .and(query_param("sort", "pushed"))
        .and(query_param("direction", "desc"))
        .and(query_param("per_page", "100"))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(Value::Array(page1))
                .insert_header(
                    "link",
                    next_link(&server, "/user/repos?per_page=100&page=2").as_str(),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(Value::Array(page2))
                .insert_header(
                    "link",
                    next_link(&server, "/user/repos?per_page=100&page=3").as_str(),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .and(query_param("page", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(0)
        .mount(&server)
        .await;

    let repos = client(&server)
        .pushed_repositories(None, ts("2024-01-10T00:00:00Z"))
        .await
        .unwrap();
    let names: Vec<&str> = repos.iter().map(|r| r.repository.name.as_str()).collect();
    assert_eq!(names, vec!["a", "b", "c"]);
    let a = &repos[0];
    assert_eq!(a.repository.id, "R_a");
    assert_eq!(a.repository.owner, LOGIN);
    assert_eq!(a.repository.owner_kind, ActorKind::User);
    assert_eq!(a.repository.viewer_permission.as_deref(), Some("ADMIN"));
    assert_eq!(a.pushed_at, Some(ts("2024-01-25T00:00:00Z")));
    let b = &repos[1];
    assert_eq!(b.repository.visibility, Visibility::Private);
    assert_eq!(b.repository.viewer_permission.as_deref(), Some("WRITE"));
    assert_eq!(b.repository.owner_kind, ActorKind::Organization);
}

#[tokio::test]
async fn repositories_never_pushed_are_skipped() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            listed("R_new", LOGIN, "new", false, None),
            listed("R_a", LOGIN, "a", false, Some("2024-01-12T00:00:00Z")),
        ])))
        .mount(&server)
        .await;
    let repos = client(&server)
        .pushed_repositories(None, ts("2024-01-10T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].repository.id, "R_a");
}

#[tokio::test]
async fn other_users_repositories_come_from_their_public_list() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users/bob/repos"))
        .and(query_param("sort", "pushed"))
        .and(query_param("direction", "desc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            listed("R_bob", "bob", "tools", false, Some("2024-01-12T00:00:00Z")),
            listed("R_old", "bob", "old", false, Some("2023-01-12T00:00:00Z")),
        ])))
        .expect(1)
        .mount(&server)
        .await;
    let repos = client(&server)
        .pushed_repositories(Some("bob"), ts("2024-01-10T00:00:00Z"))
        .await
        .unwrap();
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].repository.full_name(), "bob/tools");
}

#[tokio::test]
async fn default_branch_commits_are_paged_filtered_and_normalized() {
    let server = MockServer::start().await;
    let w = widget();
    let page1 = vec![
        // Committer date after the period (within the queried margin).
        list_commit(
            &w,
            &sha(9),
            Some(LOGIN),
            "2024-01-19T10:00:00Z",
            "2024-01-20T00:00:00Z",
            1,
        ),
        // Authored before the period, committed inside it: counted.
        list_commit(
            &w,
            &sha(2),
            Some(LOGIN),
            "2024-01-01T08:00:00Z",
            "2024-01-15T12:00:00+09:00",
            2,
        ),
    ];
    let page2 = vec![
        list_commit(
            &w,
            &sha(1),
            Some(LOGIN),
            "2024-01-10T00:00:00Z",
            "2024-01-10T00:00:00Z",
            1,
        ),
        // Committed before the period.
        list_commit(
            &w,
            &sha(0),
            Some(LOGIN),
            "2024-01-09T23:00:00Z",
            "2024-01-09T23:59:59Z",
            1,
        ),
    ];
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .and(query_param("author", LOGIN))
        .and(query_param("since", "2024-01-09T00:00:00Z"))
        .and(query_param("until", "2024-01-21T00:00:00Z"))
        .and(query_param("per_page", "100"))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(Value::Array(page1))
                .insert_header(
                    "link",
                    next_link(&server, "/repos/acme/widget/commits?author=alice&page=2").as_str(),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(page2)))
        .expect(1)
        .mount(&server)
        .await;

    let r = client(&server)
        .default_branch_commits(&widget_repo(), LOGIN, jan())
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    assert_eq!(r.reason, None);
    let shas: Vec<String> = r
        .items
        .iter()
        .map(|c| c.event.meta.sha().map(String::from).unwrap())
        .collect();
    assert_eq!(shas, vec![sha(1), sha(2)]);
    let rec = &r.items[1];
    assert_eq!(rec.repository, widget_repo());
    let e = &rec.event;
    // Same id as a commit search hit for the same repository and SHA.
    assert_eq!(e.event_id, EventId::commit("R_widget", &sha(2)));
    assert_eq!(e.event_type, EventType::CommitAuthored);
    assert_eq!(e.actor.login.as_deref(), Some(LOGIN));
    assert_eq!(e.actor.id.as_deref(), Some("U_alice"));
    assert_eq!(e.occurred_at, ts("2024-01-15T03:00:00Z"));
    assert_eq!(e.meta.author_date(), Some(ts("2024-01-01T08:00:00Z")));
    assert_eq!(e.meta.is_merge_commit, Some(true));
    assert_eq!(e.source, Source::Rest);
    assert_eq!(e.repository_id, "R_widget");
    assert_eq!(e.entity_id, sha(2));
    assert_eq!(r.items[0].event.meta.is_merge_commit, Some(false));
}

#[tokio::test]
async fn unreadable_commits_make_the_listing_partial() {
    let server = MockServer::start().await;
    let w = widget();
    let mut no_sha = list_commit(
        &w,
        &sha(3),
        Some(LOGIN),
        "2024-01-12T00:00:00Z",
        "2024-01-12T00:00:00Z",
        1,
    );
    no_sha.as_object_mut().unwrap().remove("sha");
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            no_sha,
            list_commit(
                &w,
                &sha(4),
                Some(LOGIN),
                "2024-01-12T00:00:00Z",
                "2024-01-12T00:00:00Z",
                1
            ),
        ])))
        .mount(&server)
        .await;
    let r = client(&server)
        .default_branch_commits(&widget_repo(), LOGIN, jan())
        .await
        .unwrap();
    assert_eq!(r.items.len(), 1);
    assert_eq!(r.status, CoverageStatus::Partial);
    assert!(r.reason.unwrap().contains("acme/widget"));
}

#[tokio::test]
async fn a_commit_of_the_wrong_shape_makes_the_listing_partial() {
    let server = MockServer::start().await;
    let w = widget();
    let ok = list_commit(
        &w,
        &sha(4),
        Some(LOGIN),
        "2024-01-12T00:00:00Z",
        "2024-01-12T00:00:00Z",
        1,
    );
    let mut wrong_type = ok.clone();
    wrong_type["sha"] = json!(42);
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([ok, wrong_type])))
        .mount(&server)
        .await;
    let r = client(&server)
        .default_branch_commits(&widget_repo(), LOGIN, jan())
        .await
        .unwrap();
    assert_eq!(r.items.len(), 1);
    assert_eq!(r.status, CoverageStatus::Partial);
    let reason = r.reason.unwrap();
    assert!(
        reason.contains("1 commit(s) of acme/widget could not be read"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_commit_page_that_is_not_an_array_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sha": sha(4) })))
        .mount(&server)
        .await;
    let err = client(&server)
        .default_branch_commits(&widget_repo(), LOGIN, jan())
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::InvalidResponse(_)), "{err:?}");
}

#[tokio::test]
async fn empty_repository_has_no_commits() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "message": "Git Repository is empty.",
            "documentation_url": "https://docs.github.com/rest/commits/commits#list-commits",
            "status": "409"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let r = client(&server)
        .default_branch_commits(&widget_repo(), LOGIN, jan())
        .await
        .unwrap();
    assert_eq!(r.items, Vec::new());
    assert_eq!(r.status, CoverageStatus::Complete);
}

#[tokio::test]
async fn inaccessible_repositories_are_errors_without_the_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "message": "Resource protected by organization SAML enforcement. You must grant your Personal Access token access to this organization.",
            "documentation_url": "https://docs.github.com/articles/authenticating-to-a-github-organization-with-saml-single-sign-on/",
            "status": "403"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/gone/commits"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "message": "Not Found",
            "documentation_url": "https://docs.github.com/rest",
            "status": "404"
        })))
        .mount(&server)
        .await;
    let c = client(&server);
    let err = c
        .default_branch_commits(&widget_repo(), LOGIN, jan())
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
    assert_no_token(&err, &err.to_string());

    let gone = Repository {
        id: "R_gone".into(),
        name: "gone".into(),
        ..widget_repo()
    };
    let err = c
        .default_branch_commits(&gone, LOGIN, jan())
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::NotFound(_)), "{err:?}");
    assert_no_token(&err, &err.to_string());

    // A failing repository list is an error as well, also without the token.
    let err = c
        .pushed_repositories(None, ts("2024-01-10T00:00:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::NotFound(_)), "{err:?}");
    assert_no_token(&err, &err.to_string());
}

#[tokio::test]
async fn commit_pages_up_to_the_last_link_are_all_fetched_in_order() {
    // GitHub's first page links to the next and the last page; pages 2..4
    // are fetched together and their commits kept in page order.
    let server = MockServer::start().await;
    let w = widget();
    let day = |d: u32| format!("2024-01-{d:02}T10:00:00Z");
    let page = |n: u32| {
        vec![list_commit(
            &w,
            &sha(u64::from(n)),
            Some(LOGIN),
            &day(10 + n),
            &day(10 + n),
            1,
        )]
    };
    let base = "/repos/acme/widget/commits?author=alice&per_page=100";
    let links = format!(
        "{}, <{}{base}&page=4>; rel=\"last\"",
        next_link(&server, &format!("{base}&page=2")),
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(Value::Array(page(1)))
                .insert_header("link", links.as_str()),
        )
        .expect(1)
        .mount(&server)
        .await;
    for n in 2..=4u32 {
        Mock::given(method("GET"))
            .and(path("/repos/acme/widget/commits"))
            .and(query_param("page", n.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(page(n))))
            .expect(1)
            .mount(&server)
            .await;
    }
    let r = client(&server)
        .default_branch_commits(&widget_repo(), LOGIN, jan())
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    let shas: Vec<String> = r
        .items
        .iter()
        .map(|c| c.event.meta.sha().map(String::from).unwrap())
        .collect();
    assert_eq!(shas, (1..=4).map(sha).collect::<Vec<_>>());
}

/// The listing is asked for whole UTC days around the period (so the same
/// period asks the same URL all day long and an unchanged answer can be
/// reused), and the answer is filtered to the exact period: commits at its
/// edges are kept or left out exactly as before.
#[tokio::test]
async fn commit_listing_asks_whole_days_and_keeps_the_exact_period() {
    let server = MockServer::start().await;
    let w = widget();
    let commit = |n: u64, at: &str| list_commit(&w, &sha(n), Some(LOGIN), at, at, 1);
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget/commits"))
        .and(query_param("author", LOGIN))
        // 2024-01-10T10:30Z minus one day, down to midnight; 2024-01-15T05:00Z
        // plus one day, up to midnight.
        .and(query_param("since", "2024-01-09T00:00:00Z"))
        .and(query_param("until", "2024-01-17T00:00:00Z"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            commit(1, "2024-01-15T05:00:00Z"),
            commit(2, "2024-01-15T04:59:59Z"),
            commit(3, "2024-01-12T00:00:00Z"),
            commit(4, "2024-01-10T10:30:00Z"),
            commit(5, "2024-01-10T10:29:59Z"),
            commit(6, "2024-01-09T00:00:00Z"),
        ])))
        .expect(1)
        .mount(&server)
        .await;
    let r = client(&server)
        .default_branch_commits(
            &widget_repo(),
            LOGIN,
            period("2024-01-10T10:30:00Z", "2024-01-15T05:00:00Z"),
        )
        .await
        .unwrap();
    assert_eq!(r.status, CoverageStatus::Complete);
    let shas: Vec<String> = r
        .items
        .iter()
        .map(|c| c.event.meta.sha().map(String::from).unwrap())
        .collect();
    assert_eq!(shas, vec![sha(4), sha(3), sha(2)]);
}

/// `GET /user/repos` answered like GitHub: each page with an `ETag` derived
/// from it, `304` when `If-None-Match` names it, and a `Link` to the next
/// page while there is one (never on a 304).
struct TaggedListing {
    uri: String,
    pages: Vec<Vec<Value>>,
}

impl TaggedListing {
    async fn mount(server: &MockServer, pages: Vec<Vec<Value>>) {
        let uri = server.uri();
        Mock::given(method("GET"))
            .and(path("/user/repos"))
            .respond_with(Self { uri, pages })
            .mount(server)
            .await;
    }
}

impl Respond for TaggedListing {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let pages = &self.pages;
        let n: usize = request
            .url
            .query_pairs()
            .find(|(k, _)| k == "page")
            .map_or(1, |(_, v)| v.parse().unwrap());
        let body = Value::Array(pages.get(n - 1).cloned().unwrap_or_default());
        let etag = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            body.to_string().hash(&mut h);
            format!("W/\"{:016x}\"", h.finish())
        };
        let asked = request.headers.get("if-none-match");
        if asked.and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
            return ResponseTemplate::new(304).insert_header("etag", etag.as_str());
        }
        let mut resp = ResponseTemplate::new(200)
            .set_body_json(body)
            .insert_header("etag", etag.as_str());
        if n < pages.len() {
            // Like GitHub, the link keeps the query and sets `page`.
            let mut next = reqwest::Url::parse(&format!("{}/user/repos", self.uri)).unwrap();
            let query: Vec<(String, String)> = request
                .url
                .query_pairs()
                .filter(|(k, _)| k != "page")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            next.query_pairs_mut()
                .clear()
                .extend_pairs(query)
                .append_pair("page", &(n + 1).to_string());
            resp = resp.insert_header("link", format!("<{next}>; rel=\"next\"").as_str());
        }
        resp
    }
}

/// `count` repositories `R_{prefix}{n}`, pushed one minute apart going back
/// from `newest`.
fn pushed_from(prefix: &str, count: usize, newest: &str) -> Vec<Value> {
    let newest = ts(newest);
    (0..count)
        .map(|n| {
            let at = newest - jiff::SignedDuration::from_mins(i64::try_from(n).unwrap());
            let name = format!("{prefix}{n}");
            listed(
                &format!("R_{name}"),
                "acme",
                &name,
                false,
                Some(&at.to_string()),
            )
        })
        .collect()
}

/// Lists the viewer's repositories pushed since 2024-01-10 with `stored`
/// responses; returns their names, the changes to store and how many
/// requests were answered with 304.
async fn list_pushed(
    server: &MockServer,
    stored: Vec<StoredResponse>,
) -> (Vec<String>, Vec<StoredResponse>, u64) {
    let c = client(server);
    c.reuse_responses(stored);
    let repos = c
        .pushed_repositories(None, ts("2024-01-10T00:00:00Z"))
        .await
        .unwrap();
    let names = repos.into_iter().map(|r| r.repository.name).collect();
    (
        names,
        c.take_response_changes().stored,
        c.stats().not_modified,
    )
}

/// The pages of `/user/repos` requested since the last reset, `1` for the
/// first, and whether each was asked conditionally.
async fn listing_requests(server: &MockServer) -> Vec<(String, bool)> {
    let reqs = server.received_requests().await.unwrap();
    server.reset().await;
    reqs.iter()
        .filter(|r| r.url.path() == "/user/repos")
        .map(|r| {
            let page = r
                .url
                .query_pairs()
                .find(|(k, _)| k == "page")
                .map_or_else(|| "1".to_string(), |(_, v)| v.into_owned());
            (page, r.headers.contains_key("if-none-match"))
        })
        .collect()
}

/// A full first page that links onward is stored. When it is unchanged
/// (304, which carries no `Link` header), the second page is still fetched,
/// so a change there is found.
#[tokio::test]
async fn an_unchanged_full_first_page_is_reused_and_the_next_page_still_fetched() {
    let server = MockServer::start().await;
    let page1 = pushed_from("p", 100, "2024-01-20T00:00:00Z");
    let page2 = vec![
        listed("R_x", "acme", "x", false, Some("2024-01-11T00:00:00Z")),
        listed("R_old", "acme", "old", false, Some("2023-06-01T00:00:00Z")),
    ];
    TaggedListing::mount(&server, vec![page1.clone(), page2.clone()]).await;
    let (first, stored, not_modified) = list_pushed(&server, Vec::new()).await;
    assert_eq!(first.len(), 101);
    assert_eq!(not_modified, 0);
    // Both pages are stored: the second one is the last.
    assert_eq!(stored.len(), 2);
    // The linked first page is not under its URL, where older versions
    // would find it and stop after it.
    assert!(stored.iter().any(|r| r.url.ends_with("#first-page")));
    listing_requests(&server).await;

    // A repository on the second page pushed since, still older than all
    // of the first page.
    let mut changed = page2;
    changed.insert(
        0,
        listed("R_y", "acme", "y", false, Some("2024-01-12T00:00:00Z")),
    );
    let listing = vec![page1, changed];
    TaggedListing::mount(&server, listing.clone()).await;
    let (second, _, not_modified) = list_pushed(&server, stored).await;
    assert_eq!(not_modified, 1);
    assert_eq!(
        listing_requests(&server).await,
        vec![("1".into(), true), ("2".into(), true)]
    );
    assert_eq!(second.len(), 102);
    assert_eq!(second[100], "y");

    // Exactly what fetching everything returns.
    TaggedListing::mount(&server, listing).await;
    let (plain, _, _) = list_pushed(&server, Vec::new()).await;
    assert_eq!(second, plain);
}

/// An unchanged first page that already reaches repositories pushed before
/// the start ends the listing, as it does when answered with 200.
#[tokio::test]
async fn an_unchanged_first_page_reaching_older_repositories_ends_the_listing() {
    let server = MockServer::start().await;
    let mut page1 = pushed_from("p", 99, "2024-01-20T00:00:00Z");
    page1.push(listed(
        "R_old",
        "acme",
        "old",
        false,
        Some("2023-06-01T00:00:00Z"),
    ));
    let page2 = pushed_from("q", 3, "2023-05-01T00:00:00Z");
    let listing = vec![page1, page2];
    TaggedListing::mount(&server, listing.clone()).await;
    let (first, stored, _) = list_pushed(&server, Vec::new()).await;
    assert_eq!(first.len(), 99);
    assert_eq!(listing_requests(&server).await, vec![("1".into(), false)]);

    TaggedListing::mount(&server, listing).await;
    let (second, _, not_modified) = list_pushed(&server, stored).await;
    assert_eq!(not_modified, 1);
    assert_eq!(listing_requests(&server).await, vec![("1".into(), true)]);
    assert_eq!(second, first);
}

/// A changed first page is answered with 200: the new page and its link
/// are used, and the new page is stored in place of the old one.
#[tokio::test]
async fn a_changed_first_page_is_fetched_and_stored_again() {
    let server = MockServer::start().await;
    let page1 = pushed_from("p", 100, "2024-01-20T00:00:00Z");
    let page2 = vec![
        listed("R_x", "acme", "x", false, Some("2024-01-11T00:00:00Z")),
        listed("R_old", "acme", "old", false, Some("2023-06-01T00:00:00Z")),
    ];
    TaggedListing::mount(&server, vec![page1.clone(), page2]).await;
    let (_, stored, _) = list_pushed(&server, Vec::new()).await;
    listing_requests(&server).await;

    // R_x is pushed again: it moves to the top and the last repository of
    // the first page moves to the second.
    let x = listed("R_x", "acme", "x", false, Some("2024-01-21T00:00:00Z"));
    let mut new1 = vec![x];
    new1.extend(page1[..99].iter().cloned());
    let new2 = vec![
        page1[99].clone(),
        listed("R_old", "acme", "old", false, Some("2023-06-01T00:00:00Z")),
    ];
    let listing = vec![new1, new2];
    TaggedListing::mount(&server, listing.clone()).await;
    let (second, restored, not_modified) = list_pushed(&server, stored.clone()).await;
    assert_eq!(not_modified, 0);
    assert_eq!(
        listing_requests(&server).await,
        vec![("1".into(), true), ("2".into(), true)]
    );
    assert_eq!(second.len(), 101);
    assert_eq!(second[0], "x");
    assert_eq!(second[100], "p99");
    let first_page = |stored: &[StoredResponse]| {
        let page = stored.iter().find(|r| !r.url.contains("&page="));
        page.and_then(|r| r.etag.clone()).unwrap()
    };
    assert_ne!(first_page(&restored), first_page(&stored));

    // The new page is what is reused from now on.
    TaggedListing::mount(&server, listing).await;
    let (third, _, not_modified) = list_pushed(&server, restored).await;
    assert_eq!(not_modified, 2);
    assert_eq!(third, second);
}
