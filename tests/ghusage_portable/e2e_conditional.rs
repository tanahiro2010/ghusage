//! Conditional REST requests: unchanged responses are answered with
//! `304 Not Modified` and the stored response is reused. A sync that is
//! answered with 304 must store and report exactly what a sync answered with
//! 200 stores and reports.

use std::sync::{Arc, Mutex};

use crate::support::*;
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Every report command, as offline JSON over the standard period.
const REPORTS: [&str; 9] = [
    "overview", "daily", "weekly", "monthly", "repos", "prs", "reviews", "comments", "issues",
];

/// Answers like GitHub: the body with an `ETag` derived from it, or `304`
/// without a body when `If-None-Match` names the current `ETag`.
#[derive(Clone)]
struct Tagged {
    body: Arc<Mutex<Value>>,
    headers: Vec<(&'static str, String)>,
}

impl Tagged {
    fn new(body: Value) -> Self {
        Self {
            body: Arc::new(Mutex::new(body)),
            headers: Vec::new(),
        }
    }

    fn with_header(mut self, name: &'static str, value: String) -> Self {
        self.headers.push((name, value));
        self
    }
}

fn etag_of(body: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    body.to_string().hash(&mut h);
    format!("W/\"{:016x}\"", h.finish())
}

impl Respond for Tagged {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = self.body.lock().unwrap().clone();
        let etag = etag_of(&body);
        let asked = request
            .headers
            .get("if-none-match")
            .and_then(|v| v.to_str().ok());
        let mut resp = if asked == Some(etag.as_str()) {
            ResponseTemplate::new(304)
        } else {
            ResponseTemplate::new(200).set_body_json(body)
        };
        resp = resp.insert_header("etag", etag.as_str());
        for (name, value) in &self.headers {
            resp = resp.insert_header(*name, value.as_str());
        }
        resp
    }
}

/// The world's repository listing, newest push first.
fn listing(world: &World) -> Value {
    let mut listed: Vec<Value> = world.repos.iter().map(|r| r.listed.clone()).collect();
    listed.sort_by(|a, b| {
        b["pushed_at"]
            .as_str()
            .unwrap_or("")
            .cmp(a["pushed_at"].as_str().unwrap_or(""))
    });
    Value::Array(listed)
}

/// The authenticated user as `GET /user` returns it.
fn me() -> Value {
    json!({ "login": ME, "id": 1, "node_id": ME_ID, "type": "User", "name": "Me" })
}

/// Mounts the world, with `ETag`s on `/user`, the repository listing and
/// the default-branch commit listings.
async fn mount_tagged(server: &MockServer, world: &World) {
    mount_tagged_with(server, world, me(), true).await;
}

/// [`mount_tagged`], with `viewer` as the authenticated user and with or
/// without the tagged repository listing.
async fn mount_tagged_with(server: &MockServer, world: &World, viewer: Value, listing_too: bool) {
    world.mount(server).await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(Tagged::new(viewer))
        .with_priority(1)
        .mount(server)
        .await;
    if listing_too {
        Mock::given(method("GET"))
            .and(path("/user/repos"))
            .respond_with(Tagged::new(listing(world)))
            .with_priority(1)
            .mount(server)
            .await;
    }
    for r in &world.repos {
        Mock::given(method("GET"))
            .and(path(format!("/repos/{}/{}/commits", r.owner, r.name)))
            .and(query_param("author", ME))
            .respond_with(Tagged::new(Value::Array(r.default_branch.clone())))
            .with_priority(1)
            .mount(server)
            .await;
    }
}

async fn serve_tagged(world: &World) -> MockServer {
    let server = MockServer::start().await;
    mount_tagged(&server, world).await;
    server
}

async fn reserve_tagged(server: &MockServer, world: &World) {
    server.reset().await;
    mount_tagged(server, world).await;
}

fn conditional(r: &Request) -> bool {
    r.headers.contains_key("if-none-match") || r.headers.contains_key("if-modified-since")
}

/// Paths (with the author query for commit listings) of the requests that
/// carried validators.
fn conditional_paths(reqs: &[Request]) -> Vec<String> {
    let mut paths: Vec<String> = reqs
        .iter()
        .filter(|r| conditional(r))
        .map(|r| r.url.path().to_string())
        .collect();
    paths.sort();
    paths
}

/// `value` without the times at which it was synced or generated.
fn without_times(mut value: Value) -> Value {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.retain(|k, _| {
                    !matches!(
                        k.as_str(),
                        "generated_at"
                            | "synced_at"
                            | "last_synced_at"
                            | "not_fetched_from_github"
                            | "observed_at"
                            | "started_at"
                            | "finished_at"
                            | "last_sync"
                            | "recorded_at"
                    )
                });
                m.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    strip(&mut value);
    value
}

async fn reports(env: &Env) -> Vec<Value> {
    let mut out = Vec::new();
    for cmd in REPORTS {
        let r = env.offline_json(&[cmd]).await;
        r.expect_code(0);
        out.push(without_times(r.json()));
    }
    out
}

/// What a sync stored, without the times at which it was observed.
fn cache_contents(env: &Env) -> Vec<String> {
    let db = rusqlite::Connection::open_with_flags(
        env.db_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let queries = [
        "SELECT repository_id, sha, author_login, authored_at, committed_at, is_merge_commit \
         FROM commits ORDER BY repository_id, sha",
        "SELECT event_id, event_type, actor_id, actor_login, actor_kind, repository_id, \
         entity_id, parent_pr_id, occurred_at, occurred_at_ns, author_date, source, url, meta, \
         coverage, removed_observed_at IS NULL FROM activity_events ORDER BY event_id",
        "SELECT id, owner, name, owner_kind, visibility, is_fork, viewer_permission, accessible, \
         url FROM repositories ORDER BY id",
        "SELECT a.login, r.repository_id FROM account_repositories r \
         JOIN accounts a ON a.id = r.account_id ORDER BY 1, 2",
        "SELECT a.login, e.event_id FROM account_events e \
         JOIN accounts a ON a.id = e.account_id ORDER BY 1, 2",
        "SELECT data_kind, start_at, start_at_ns, end_at, end_at_ns, status, scope, visibility, \
         generation, reason FROM coverage_intervals ORDER BY 1, 2, 3, 4, 5, 6, 7",
    ];
    let mut out = Vec::new();
    for q in queries {
        let mut stmt = db.prepare(q).unwrap();
        let n = stmt.column_count();
        let rows = stmt
            .query_map([], |row| {
                let mut cells = Vec::new();
                for i in 0..n {
                    let v: rusqlite::types::Value = row.get(i)?;
                    cells.push(format!("{v:?}"));
                }
                Ok(cells.join("|"))
            })
            .unwrap();
        for row in rows {
            out.push(format!("{q}: {}", row.unwrap()));
        }
    }
    out
}

/// The sync report without times and API statistics, its coverage records
/// in a fixed order (the data kinds are synced at the same time, so they
/// are recorded in the order they finish).
fn sync_numbers(report: &Value) -> Value {
    let mut v = without_times(report.clone());
    let m = v.as_object_mut().unwrap();
    m.remove("api");
    if let Some(Value::Array(c)) = m.get_mut("coverage") {
        c.sort_by_key(Value::to_string);
    }
    v
}

/// The second sync of unchanged data is answered with 304 for the
/// repository listing and every commit listing; it stores and reports
/// exactly what a sync answered with 200 does, and no count grows.
#[tokio::test(flavor = "multi_thread")]
async fn unchanged_listings_are_answered_with_304_and_reused() {
    let world = World::base();
    let server = serve_tagged(&world).await;
    let env = Env::new(&server);
    let first = env.sync(&[]).await;
    first.expect_code(0).assert_clean();
    let first = first.json();
    assert_eq!(first["status"], "complete");
    assert_eq!(first["api"]["not_modified"], 0, "{first}");
    assert_eq!(
        conditional_paths(&requests(&server).await),
        Vec::<String>::new()
    );
    let first_reports = reports(&env).await;

    reserve_tagged(&server, &world).await;
    let second = env.sync(&["--full"]).await;
    second.expect_code(0).assert_clean();
    let second = second.json();
    assert_eq!(second["status"], "complete");
    let reqs = requests(&server).await;
    let asked = conditional_paths(&reqs);
    for expected in [
        "/user",
        "/repos/acme/secret/commits",
        "/repos/acme/widget/commits",
        "/repos/me/dotfiles/commits",
        "/user/repos",
    ] {
        assert!(asked.iter().any(|p| p == expected), "{expected}: {asked:?}");
    }
    // Searches and GraphQL are never conditional.
    assert!(
        asked
            .iter()
            .all(|p| !p.starts_with("/search/") && p != "/graphql"),
        "{asked:?}"
    );
    assert_eq!(second["api"]["not_modified"], asked.len(), "{second}");
    assert_eq!(second["api"]["requests"], reqs.len(), "{second}");

    // The same data answered with 200 every time.
    let plain_server = serve(&world).await;
    let plain = Env::new(&plain_server);
    plain.sync(&[]).await.expect_code(0).assert_clean();
    let plain_second = plain.sync(&["--full"]).await;
    plain_second.expect_code(0).assert_clean();
    assert_eq!(plain_second.json()["api"]["not_modified"], 0);

    assert_eq!(sync_numbers(&second), sync_numbers(&plain_second.json()));
    assert_eq!(cache_contents(&env), cache_contents(&plain));
    let second_reports = reports(&env).await;
    assert_eq!(second_reports, reports(&plain).await);
    // Re-fetching the same data does not change any count.
    assert_eq!(second_reports, first_reports);
}

/// Whether each request to `/user` carried validators, in order.
fn user_requests(reqs: &[Request]) -> Vec<bool> {
    reqs.iter()
        .filter(|r| r.url.path() == "/user")
        .map(conditional)
        .collect()
}

fn remembered_viewer(env: &Env) -> String {
    let db = rusqlite::Connection::open_with_flags(
        env.db_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT value FROM cache_metadata WHERE key = 'viewer_login'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

/// The account check at the start of a sync, and before a report shows a
/// fresh cache, is asked conditionally and answered with 304; the stored
/// body names the same account, so nothing changes.
#[tokio::test(flavor = "multi_thread")]
async fn the_account_check_is_answered_with_304_and_reused() {
    let world = World::base();
    let server = serve_tagged(&world).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();
    assert_eq!(user_requests(&requests(&server).await), [false]);
    let before = reports(&env).await;

    reserve_tagged(&server, &world).await;
    let r = env.sync(&["--full"]).await;
    r.expect_code(0).assert_clean();
    let reqs = requests(&server).await;
    assert_eq!(user_requests(&reqs), [true]);
    assert_eq!(
        r.json()["api"]["not_modified"],
        conditional_paths(&reqs).len()
    );
    assert_eq!(remembered_viewer(&env), ME);
    assert_eq!(reports(&env).await, before);

    // A report over the synced period only checks the account.
    reserve_tagged(&server, &world).await;
    let r = env
        .run(&[
            "overview", "--since", SINCE, "--until", UNTIL, "--format", "json",
        ])
        .await;
    r.expect_code(0).assert_clean();
    let reqs = requests(&server).await;
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(user_requests(&reqs), [true]);
    assert_eq!(without_times(r.json()), before[0]);
}

/// When the token now belongs to another account, the conditional account
/// check is answered with the new account and the sync runs for it.
#[tokio::test(flavor = "multi_thread")]
async fn another_account_is_found_by_the_conditional_account_check() {
    let world = World::base();
    let server = serve_tagged(&world).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();

    server.reset().await;
    let other = World::other();
    mount_accounts(&server, &[other.clone(), world]).await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(Tagged::new(other.account.rest()))
        .with_priority(1)
        .mount(&server)
        .await;
    let r = env
        .run(&[
            "sync",
            "--since",
            OTHER_SINCE,
            "--until",
            OTHER_UNTIL,
            "--format",
            "json",
        ])
        .await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.json()["status"], "complete");
    assert_eq!(user_requests(&requests(&server).await), [true]);
    assert_eq!(remembered_viewer(&env), OTHER);
    let o = env
        .run(&[
            "overview",
            "--since",
            OTHER_SINCE,
            "--until",
            OTHER_UNTIL,
            "--offline",
            "--format",
            "json",
        ])
        .await;
    o.expect_code(0).assert_clean();
    assert_overview_of_other(&o.json());
}

/// A rejected token is still rejected when the account check is asked
/// conditionally: the stored body is never used for an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_token_fails_the_conditional_account_check() {
    let world = World::base();
    let server = serve_tagged(&world).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();

    server.reset().await;
    // Mounted first, so it answers before the tagged `/user`.
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "message": "Bad credentials", "documentation_url": "https://docs.github.com/rest"
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    mount_tagged(&server, &world).await;
    env.run(&["sync", "--since", SINCE, "--until", UNTIL, "--full"])
        .await
        .expect_code(3)
        .assert_clean();
    assert_eq!(user_requests(&requests(&server).await), [true]);
    assert_eq!(remembered_viewer(&env), ME);
}

/// A listing that changed is answered with 200 and the new body is used;
/// the stored body is never used for it. The next sync reuses the new body.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_listing_is_fetched_again() {
    let mut world = World::base();
    let server = serve_tagged(&world).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();
    let before = env.offline_json(&["overview"]).await.json();
    assert_eq!(before["metrics"]["commits"], 6);

    // A new commit on me/dotfiles, found only by the commit listing.
    let dotfiles = world.repo_mut(ME, "dotfiles");
    let rest = dotfiles.rest.clone();
    dotfiles.default_branch.insert(
        0,
        list_commit(
            &rest,
            &sha(6),
            Some((ME, ME_ID, "User")),
            "2024-03-09T08:00:00Z",
            1,
        ),
    );
    reserve_tagged(&server, &world).await;
    let r = env.sync(&["--full"]).await;
    r.expect_code(0).assert_clean();
    let s = r.json();
    let reqs = requests(&server).await;
    let dotfiles: Vec<&Request> = reqs
        .iter()
        .filter(|r| r.url.path() == "/repos/me/dotfiles/commits")
        .collect();
    assert_eq!(dotfiles.len(), 1);
    // Asked conditionally with the old validator, answered with the new body.
    assert!(conditional(dotfiles[0]));
    assert_eq!(
        s["api"]["not_modified"],
        conditional_paths(&reqs).len() - 1,
        "{s}"
    );
    let after = env.offline_json(&["overview"]).await.json();
    assert_eq!(after["metrics"]["commits"], 7);

    // The new body is what is reused from now on.
    reserve_tagged(&server, &world).await;
    let r = env.sync(&["--full"]).await;
    r.expect_code(0).assert_clean();
    let reqs = requests(&server).await;
    assert_eq!(
        r.json()["api"]["not_modified"],
        conditional_paths(&reqs).len()
    );
    assert_eq!(
        env.offline_json(&["overview"]).await.json()["metrics"]["commits"],
        7
    );
}

/// Stored responses belong to the token they were fetched with: another
/// token never sends their validators or gets their bodies.
#[tokio::test(flavor = "multi_thread")]
async fn stored_responses_are_kept_apart_per_token() {
    let world = World::base();
    let server = serve_tagged(&world).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();

    reserve_tagged(&server, &world).await;
    let mut c = env.command(&[
        "sync", "--since", SINCE, "--until", UNTIL, "--format", "json", "--full",
    ]);
    c.env("GH_TOKEN", "ghp_anotherTOKENvalue0987654321fedcba");
    let other = env.run_command(c).await;
    other.expect_code(0);
    assert_eq!(other.json()["api"]["not_modified"], 0);
    let reqs = requests(&server).await;
    assert!(conditional_paths(&reqs).is_empty(), "{reqs:?}");

    // The first token still has its own.
    reserve_tagged(&server, &world).await;
    let again = env.sync(&["--full"]).await;
    again.expect_code(0).assert_clean();
    let reqs = requests(&server).await;
    assert_ne!(conditional_paths(&reqs), Vec::<String>::new());
    assert_eq!(
        again.json()["api"]["not_modified"],
        conditional_paths(&reqs).len()
    );
}

/// A page that links to other pages, or that is full, may be followed by
/// pages a 304 would not tell about (a 304 carries no `Link` header), so it
/// is never asked conditionally. The first page of the repository listing
/// is, but only when it is full as well as linked (here it is not).
#[tokio::test(flavor = "multi_thread")]
async fn paged_or_full_listings_are_never_asked_conditionally() {
    let mut world = World::base();
    // 100 commits (a full page) on acme/widget, all before the period.
    let widget = world.repo_mut("acme", "widget");
    let rest = widget.rest.clone();
    widget.default_branch = (100..200)
        .map(|n| {
            list_commit(
                &rest,
                &sha(n),
                Some((ME, ME_ID, "User")),
                "2024-03-03T12:00:00Z",
                1,
            )
        })
        .collect();
    let mount = |server: MockServer, world: World| async move {
        mount_tagged_with(&server, &world, me(), false).await;
        // The repository listing has a second (empty) page.
        let next = format!(
            "<{}/user/repos?per_page=100&page=2>; rel=\"next\"",
            server.uri()
        );
        Mock::given(method("GET"))
            .and(path("/user/repos"))
            .and(query_param_is_missing("page"))
            .respond_with(Tagged::new(listing(&world)).with_header("link", next))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/user/repos"))
            .and(query_param("page", "2"))
            .respond_with(Tagged::new(json!([])).with_header(
                "link",
                format!(
                    "<{}/user/repos?per_page=100&page=1>; rel=\"prev\"",
                    server.uri()
                ),
            ))
            .with_priority(1)
            .mount(&server)
            .await;
        server
    };
    let server = mount(MockServer::start().await, world.clone()).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();
    let before = reports(&env).await;

    server.reset().await;
    let server = mount(server, world).await;
    let r = env.sync(&["--full"]).await;
    r.expect_code(0).assert_clean();
    let asked = conditional_paths(&requests(&server).await);
    assert!(!asked.iter().any(|p| p == "/user/repos"), "{asked:?}");
    assert!(
        !asked.iter().any(|p| p == "/repos/acme/widget/commits"),
        "{asked:?}"
    );
    // Single pages that are not full still are.
    assert!(
        asked.iter().any(|p| p == "/repos/me/dotfiles/commits"),
        "{asked:?}"
    );
    assert_eq!(r.json()["api"]["not_modified"], asked.len());
    assert_eq!(reports(&env).await, before);
}

/// A stored response that cannot be read is not used: the request goes out
/// without validators and the sync succeeds. Deleting the stored responses
/// only makes the next sync fetch everything again.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_or_deleted_stored_responses_are_fetched_without_validators() {
    let world = World::base();
    let server = serve_tagged(&world).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();
    let before = reports(&env).await;

    {
        let db = rusqlite::Connection::open(env.db_path()).unwrap();
        let damaged = db
            .execute("UPDATE http_responses SET body = X'7B2261223A'", [])
            .unwrap();
        assert!(damaged >= 4, "{damaged}");
    }
    reserve_tagged(&server, &world).await;
    let r = env.sync(&["--full"]).await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.json()["status"], "complete");
    assert_eq!(r.json()["api"]["not_modified"], 0);
    assert_eq!(
        conditional_paths(&requests(&server).await),
        Vec::<String>::new()
    );
    assert_eq!(reports(&env).await, before);

    {
        let db = rusqlite::Connection::open(env.db_path()).unwrap();
        db.execute("DELETE FROM http_responses", []).unwrap();
    }
    reserve_tagged(&server, &world).await;
    let r = env.sync(&["--full"]).await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.json()["api"]["not_modified"], 0);
    assert_eq!(
        conditional_paths(&requests(&server).await),
        Vec::<String>::new()
    );
    assert_eq!(reports(&env).await, before);

    // Stored again, so the next sync is conditional again.
    reserve_tagged(&server, &world).await;
    let r = env.sync(&["--full"]).await;
    r.expect_code(0).assert_clean();
    let asked = conditional_paths(&requests(&server).await);
    assert!(asked.len() >= 4, "{asked:?}");
    assert_eq!(r.json()["api"]["not_modified"], asked.len());
    assert_eq!(reports(&env).await, before);
}

/// Commands that do not sync read only the stored answer to `GET /user`:
/// a commit fetched by `ghusage commit` is asked as if nothing were stored
/// for it, even when a response is stored for its URL.
#[tokio::test(flavor = "multi_thread")]
async fn commands_that_do_not_sync_reuse_only_the_account_check() {
    let world = World::base();
    let server = serve_tagged(&world).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();

    let commit_path = "/repos/acme/widget/commits/0123456";
    // A usable response stored for the commit, under the same credentials.
    let db = rusqlite::Connection::open(env.db_path()).unwrap();
    let added = db
        .execute(
            "INSERT INTO http_responses (credential, accept, url, etag, last_modified, body, \
             body_sha256, stored_at, last_used_at) \
             SELECT credential, accept, substr(url, 1, length(url) - length('/user')) || ?1, \
             etag, last_modified, body, body_sha256, stored_at, last_used_at \
             FROM http_responses WHERE url LIKE '%/user'",
            [format!("{commit_path}?per_page=100")],
        )
        .unwrap();
    assert_eq!(added, 1);
    drop(db);

    reserve_tagged(&server, &world).await;
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let commit = json!({
        "sha": sha,
        "html_url": format!("https://github.com/acme/widget/commit/{sha}"),
        "commit": {
            "author": { "name": "Me", "email": "me@example.com", "date": "2024-03-04T10:00:00Z" },
            "committer": { "name": "Me", "email": "me@example.com", "date": "2024-03-04T10:00:00Z" },
            "message": "fix: something"
        },
        "author": { "login": ME, "node_id": ME_ID, "type": "User" },
        "committer": { "login": ME, "node_id": ME_ID, "type": "User" },
        "parents": [],
        "stats": { "total": 0, "additions": 0, "deletions": 0 },
        "files": []
    });
    Mock::given(method("GET"))
        .and(path(commit_path))
        .respond_with(Tagged::new(commit))
        .with_priority(1)
        .mount(&server)
        .await;
    let r = env
        .run(&["commit", "acme/widget@0123456", "--format", "json"])
        .await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.json()["sha"], sha);
    let reqs = requests(&server).await;
    assert_eq!(user_requests(&reqs), [true]);
    assert_eq!(conditional_paths(&reqs), ["/user"]);
}
