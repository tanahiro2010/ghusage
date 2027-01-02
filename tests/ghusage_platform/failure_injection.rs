//! Failure injection against the built binary: API errors, rate limits,
//! malformed responses, concurrent and interrupted syncs, and damaged or
//! unwritable caches. In every case the binary must not report a false
//! success, must keep valid cached data, must be safe to rerun, must explain
//! the problem and must never print the token.

use std::time::{Duration, Instant};

use crate::support::*;
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param, query_param_contains};
use wiremock::{Mock, ResponseTemplate};

fn server_error() -> ResponseTemplate {
    ResponseTemplate::new(500).set_body_json(json!({ "message": "Server Error" }))
}

/// Pull request numbers in an offline `prs` report over the standard period.
async fn cached_prs(env: &Env) -> Vec<u64> {
    let r = env.offline_json(&["prs"]).await;
    r.expect_code(0);
    pr_numbers(&r.json())
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_pull_request_makes_sync_partial_and_a_rerun_completes_it() {
    let world = World::base();
    let server = serve(&world).await;
    pr_detail_mock("acme", "widget", 20, server_error(), 1)
        .mount(&server)
        .await;
    let env = Env::new(&server);

    let r = env.sync(&[]).await;
    r.expect_code(4).assert_clean();
    let s = r.json();
    assert_eq!(s["status"], "partial");
    assert_eq!(s["pull_requests_fetched"], 2);
    let failures = s["failures"].to_string();
    assert!(failures.contains("acme/widget#20"), "{failures}");
    // Retried before giving up (5 attempts).
    assert_eq!(pr_detail_requests(&requests(&server).await, 20), 5);

    // The other pull requests were stored.
    assert_eq!(cached_prs(&env).await, vec![3, 10]);
    let o = env.offline_json(&["overview"]).await;
    o.expect_code(0);
    let o = o.json();
    assert_eq!(coverage_status(&o, "pull_requests"), "partial");
    assert_eq!(coverage_status(&o, "commits"), "complete");
    let reasons = coverage_reasons(&o, "pull_requests").join(" ");
    assert!(reasons.contains("failed"), "reason: {reasons}");
    // Strict mode refuses incomplete data.
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(6);
    // A table sync explains what is incomplete.
    let t = env.run(&["sync", "--since", SINCE, "--until", UNTIL]).await;
    t.expect_code(4);
    assert!(t.stdout.contains("incomplete"), "{}", t.stdout);
    assert!(t.stdout.contains("acme/widget#20"), "{}", t.stdout);
    // --require-complete turns the sync failure into exit code 6.
    env.sync(&["--require-complete"]).await.expect_code(6);

    // GitHub recovers: only the missing pull request is fetched again.
    reserve(&server, &world).await;
    let r = env.sync(&[]).await;
    r.expect_code(0).assert_clean();
    let s = r.json();
    assert_eq!(s["status"], "complete");
    assert_eq!(s["pull_requests_fetched"], 1, "{s}");
    let reqs = requests(&server).await;
    assert_eq!(pr_detail_requests(&reqs, 20), 1);
    assert_eq!(pr_detail_requests(&reqs, 10), 0);
    assert_eq!(cached_prs(&env).await, vec![3, 10, 20]);
    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "pull_requests"), "complete");
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn transient_502_is_retried_and_the_sync_completes() {
    let world = World::base();
    let server = serve(&world).await;
    pr_detail_mock(
        "acme",
        "widget",
        20,
        ResponseTemplate::new(502).set_body_string("<html>Bad gateway</html>"),
        1,
    )
    .up_to_n_times(2)
    .mount(&server)
    .await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(0);
    let s = r.json();
    assert_eq!(s["status"], "complete");
    assert!(s["api"]["retries"].as_u64().unwrap() >= 2, "{s}");
    assert_eq!(pr_detail_requests(&requests(&server).await, 20), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn search_failing_mid_pagination_keeps_the_existing_cache() {
    let world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0);
    let before = env.offline_json(&["overview"]).await.json();

    // Page 1 of the pull request search links to page 2, which keeps failing.
    let link = format!(
        "<{}/search/issues?page=2&q=continued>; rel=\"next\"",
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param("page", "2"))
        .respond_with(server_error())
        .with_priority(1)
        .mount(&server)
        .await;
    let page1: Vec<Value> = world
        .prs
        .iter()
        .map(|p| search_issue(&p.owner, &p.name, p.number, &p.node_id, true, &p.updated_at))
        .collect();
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param_contains("q", format!("involves:{ME} is:pr")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", link.as_str())
                .set_body_json(json!({
                    "total_count": 150, "incomplete_results": false, "items": page1
                })),
        )
        .with_priority(2)
        .mount(&server)
        .await;

    // Extend the period by two days so the sync has something to fetch.
    let r = env
        .run(&[
            "sync",
            "--since",
            SINCE,
            "--until",
            "2024-03-12",
            "--format",
            "json",
        ])
        .await;
    r.expect_code(4).assert_clean();
    assert!(
        requests(&server)
            .await
            .iter()
            .any(|q| q.url.query().unwrap_or("").contains("page=2")),
        "page 2 was never requested"
    );

    // The previously synced period is untouched.
    let after = env.offline_json(&["overview"]).await.json();
    assert_eq!(before["metrics"], after["metrics"]);
    assert_eq!(coverage_status(&after, "pull_requests"), "complete");
    // The extended period is not reported as complete.
    let ext = env
        .run(&[
            "overview",
            "--since",
            SINCE,
            "--until",
            "2024-03-12",
            "--offline",
            "--format",
            "json",
        ])
        .await;
    ext.expect_code(0);
    assert_ne!(coverage_status(&ext.json(), "pull_requests"), "complete");
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        "2024-03-12",
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(6);

    // A report command that needs the missing range warns that syncing
    // pull requests failed and shows the cache plus what the other phases
    // fetched, without calling it complete.
    let online = env
        .run(&[
            "overview",
            "--since",
            SINCE,
            "--until",
            "2024-03-12",
            "--format",
            "json",
        ])
        .await;
    online.expect_code(0).assert_clean();
    assert!(
        online.stderr.contains("warning: pull request sync failed"),
        "{}",
        online.stderr
    );
    assert_eq!(online.json()["metrics"], before["metrics"]);
    assert_ne!(coverage_status(&online.json(), "pull_requests"), "complete");
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_token_during_sync_exits_3_without_leaking_it() {
    let world = World::base();
    let server = serve(&world).await;
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "message": "Bad credentials", "documentation_url": "https://docs.github.com/rest"
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let mut cmd = env.command(&["sync", "--since", SINCE, "--until", UNTIL]);
    cmd.env("GHUSAGE_LOG", "trace");
    let r = env.run_command(cmd).await;
    r.expect_code(3).assert_clean();
    assert!(
        r.stderr.to_lowercase().contains("authentication")
            || r.stderr.to_lowercase().contains("credentials"),
        "{}",
        r.stderr
    );
    // Report commands do not hide an authentication failure behind the cache.
    env.run(&["overview", "--since", SINCE, "--until", UNTIL])
        .await
        .expect_code(3)
        .assert_clean();
}

/// A pull request in a private repository the token cannot read.
fn private_pr() -> PrFixture {
    let mut p = pr_b();
    p.owner = "acme".into();
    p.name = "secret".into();
    p.number = 4;
    p.node_id = "PR_D".into();
    p.gql["id"] = json!("PR_D");
    p.gql["number"] = json!(4);
    p
}

#[tokio::test(flavor = "multi_thread")]
async fn forbidden_private_repository_is_partial_not_an_auth_error() {
    let http_403 = ResponseTemplate::new(403).set_body_json(json!({
        "message": "Resource not accessible by integration",
        "documentation_url": "https://docs.github.com/graphql"
    }));
    let graphql_forbidden = ResponseTemplate::new(200).set_body_json(json!({
        "data": { "repository": null },
        "errors": [{
            "type": "FORBIDDEN",
            "path": ["repository"],
            "message": "Resource protected by organization SAML enforcement."
        }]
    }));
    for resp in [http_403, graphql_forbidden] {
        let mut world = World::base();
        world.prs.push(private_pr());
        let server = serve(&world).await;
        pr_detail_mock("acme", "secret", 4, resp, 1)
            .mount(&server)
            .await;
        let env = Env::new(&server);
        let r = env.sync(&[]).await;
        r.expect_code(4).assert_clean();
        let s = r.json();
        assert_eq!(s["status"], "partial");
        // The private repository is not named unless asked for.
        assert!(!s.to_string().contains("acme/secret"), "{s}");
        assert!(
            s["failures"].to_string().contains("[private repository]"),
            "{s}"
        );
        assert_eq!(cached_prs(&env).await, vec![3, 10, 20]);
        let named = env.sync(&["--full", "--include-private"]).await.json();
        assert!(
            named["failures"].to_string().contains("acme/secret#4"),
            "{named}"
        );
        let o = env.offline_json(&["overview"]).await.json();
        assert_eq!(coverage_status(&o, "pull_requests"), "partial");
    }
}

/// Sync JSON names a cached public repository even when none of its activity
/// falls in the period, and hides a private one and an unknown one.
#[tokio::test(flavor = "multi_thread")]
async fn sync_json_names_cached_public_repositories_outside_the_period() {
    let mut world = World::base();
    world.prs.push(private_pr());
    let mut quiet = widget();
    quiet.name = "quiet".into();
    quiet.gql["id"] = json!("R_quiet");
    quiet.gql["name"] = json!("quiet");
    quiet.rest = rest_repo("R_quiet", "acme", "Organization", "quiet", false);
    quiet.listed = listed_repo(&quiet.rest, "push", "2024-03-06T00:00:00Z");
    world.repos.push(quiet);
    let server = serve(&world).await;
    let env = Env::new(&server);
    // My activity in acme/widget and acme/secret is all in March; acme/quiet
    // has none and is never cached.
    env.sync(&[]).await.expect_code(0).assert_clean();

    // In February all three cannot be read.
    for name in ["widget", "secret", "quiet"] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/{name}/commits")))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "message": "Resource protected by organization SAML enforcement.",
                "documentation_url": "https://docs.github.com/rest",
                "status": "403"
            })))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    let february = [
        "sync",
        "--since",
        "2024-02-01",
        "--until",
        "2024-02-07",
        "--format",
        "json",
    ];
    let r = env.run(&february).await;
    r.expect_code(4).assert_clean();
    let s = r.json();
    let reason = s["coverage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "commits")
        .unwrap()["reason"]
        .to_string();
    assert!(reason.contains("acme/widget"), "{s}");
    assert!(reason.contains("[private repository]"), "{s}");
    assert!(!s.to_string().contains("acme/secret"), "{s}");
    assert!(!s.to_string().contains("acme/quiet"), "{s}");

    let named = env
        .run(&[&february[..], &["--include-private"]].concat())
        .await
        .json();
    assert!(named.to_string().contains("acme/secret"), "{named}");
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_after_429_is_honoured_and_the_sync_completes() {
    let world = World::base();
    let server = serve(&world).await;
    pr_detail_mock(
        "acme",
        "widget",
        10,
        ResponseTemplate::new(429)
            .insert_header("retry-after", "1")
            .set_body_json(json!({ "message": "Too many requests" })),
        1,
    )
    .up_to_n_times(1)
    .mount(&server)
    .await;
    let env = Env::new(&server);
    let start = Instant::now();
    let r = env.sync(&[]).await;
    r.expect_code(0);
    let s = r.json();
    assert_eq!(s["status"], "complete");
    assert!(s["api"]["rate_limit_waits"].as_u64().unwrap() >= 1, "{s}");
    assert!(
        start.elapsed() >= Duration::from_secs(1),
        "Retry-After ignored"
    );
    assert_eq!(pr_detail_requests(&requests(&server).await, 10), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn exhausted_rate_limit_far_in_the_future_fails_fast() {
    let reset = (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp();
    // REST search: primary limit exhausted.
    let world = World::base();
    let server = serve(&world).await;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-limit", "30")
                .insert_header("x-ratelimit-reset", reset.to_string().as_str())
                .set_body_json(json!({ "message": "API rate limit exceeded" })),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let start = Instant::now();
    let r = env.run(&["sync", "--since", SINCE, "--until", UNTIL]).await;
    assert!(start.elapsed() < Duration::from_secs(20), "sync waited");
    r.expect_code(4).assert_clean();
    assert!(r.stderr.contains("rate limit"), "{}", r.stderr);
    // Nothing is reported as complete.
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(6);

    // GraphQL: RATE_LIMITED error for one pull request.
    let server = serve(&world).await;
    pr_detail_mock(
        "acme",
        "widget",
        20,
        ResponseTemplate::new(200)
            .insert_header("x-ratelimit-remaining", "0")
            .insert_header("x-ratelimit-reset", reset.to_string().as_str())
            .set_body_json(json!({
                "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded for user." }]
            })),
        1,
    )
    .mount(&server)
    .await;
    let env = Env::new(&server);
    let start = Instant::now();
    let r = env.sync(&[]).await;
    assert!(start.elapsed() < Duration::from_secs(20), "sync waited");
    r.expect_code(4).assert_clean();
    assert_eq!(r.json()["status"], "partial");
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_failures_leave_the_sync_partial() {
    let world = World::base();
    let server = serve(&world).await;
    // GraphQL goes to a port nothing listens on.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let env = Env::new(&server);
    let mut cmd = env.command(&[
        "sync", "--since", SINCE, "--until", UNTIL, "--format", "json",
    ]);
    cmd.env(
        "GHUSAGE_GRAPHQL_URL",
        format!("http://127.0.0.1:{closed}/graphql"),
    );
    let r = env.run_command(cmd).await;
    r.expect_code(4).assert_clean();
    let s = r.json();
    assert_eq!(s["status"], "partial");
    assert_eq!(s["pull_requests_fetched"], 0);
    assert!(s["failures"].to_string().contains("connect"), "{s}");
    let o = env.offline_json(&["overview"]).await.json();
    assert_ne!(coverage_status(&o, "pull_requests"), "complete");
    assert_ne!(coverage_status(&o, "issues"), "complete");
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_responses_do_not_crash_and_are_not_complete() {
    let mut world = World::base();
    // PR #3: one commit node is null and one review lacks its id; the rest
    // of the pull request is usable.
    {
        let b = world.pr_mut(3);
        b.gql["commits"]["nodes"]
            .as_array_mut()
            .unwrap()
            .push(Value::Null);
        b.gql["reviews"]["nodes"] =
            json!([{ "state": "APPROVED", "submittedAt": "2024-03-06T08:30:00Z" }]);
    }
    // PR #20: required field createdAt missing.
    world
        .pr_mut(20)
        .gql
        .as_object_mut()
        .unwrap()
        .remove("createdAt");
    // A commit search result without a SHA, in a repository that is not
    // listed and so stays in the search.
    let mut broken = world.commits[0].clone();
    broken.as_object_mut().unwrap().remove("sha");
    broken["repository"]["name"] = json!("elsewhere");
    broken["repository"]["full_name"] = json!("acme/elsewhere");
    world.commits.push(broken);
    let server = serve(&world).await;
    // PR #10: truncated JSON.
    pr_detail_mock(
        "acme",
        "widget",
        10,
        ResponseTemplate::new(200).set_body_raw(
            br#"{"data": {"repository": {"pullRequest": {"id": "PR_A", "#.to_vec(),
            "application/json",
        ),
        1,
    )
    .mount(&server)
    .await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(4).assert_clean();
    let s = r.json();
    assert_eq!(s["status"], "partial");
    let failures = s["failures"].to_string();
    assert!(failures.contains("acme/widget#10"), "{failures}");
    assert!(failures.contains("acme/widget#20"), "{failures}");
    assert!(failures.contains("me/dotfiles#3"), "{failures}");

    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "commits"), "partial");
    assert_eq!(coverage_status(&o, "pull_requests"), "partial");
    // PR #3 was stored, but is marked as partially fetched.
    assert_eq!(cached_prs(&env).await, vec![3]);
    let pr = env
        .run(&[
            "pr",
            "https://github.com/me/dotfiles/pull/3",
            "--offline",
            "--format",
            "json",
            "--require-complete",
        ])
        .await;
    pr.expect_code(6);
    assert_eq!(pr.json()["coverage"], "partial");
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_unicode_in_responses_is_a_failure_not_a_crash() {
    let world = World::base();
    let server = serve(&world).await;
    // Issue #5: a lone surrogate escape; issue #7: raw invalid UTF-8.
    for (owner, name, number, mangle) in
        [("me", "dotfiles", 5u64, 0u8), ("acme", "widget", 7u64, 1u8)]
    {
        let issue = world.issues.iter().find(|i| i.number == number).unwrap();
        let mut gql = issue.gql.clone();
        gql["title"] = json!("PLACEHOLDER");
        let mut repo = if owner == "me" {
            dotfiles().gql
        } else {
            widget().gql
        };
        repo["issueOrPullRequest"] = gql;
        let text = json!({ "data": { "repository": repo } }).to_string();
        let body: Vec<u8> = if mangle == 0 {
            text.replace("PLACEHOLDER", "bad \\ud800 title")
                .into_bytes()
        } else {
            let mut b = Vec::new();
            for part in text
                .split("PLACEHOLDER")
                .collect::<Vec<_>>()
                .join("\u{1}")
                .bytes()
            {
                if part == 1 {
                    b.extend_from_slice(&[0xff, 0xfe, 0x80]);
                } else {
                    b.push(part);
                }
            }
            b
        };
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(wiremock::matchers::body_string_contains(
                "query IssueDetail",
            ))
            .and(wiremock::matchers::body_partial_json(json!({
                "variables": { "owner": owner, "name": name, "number": number }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(4).assert_clean();
    let s = r.json();
    assert_eq!(s["issues_fetched"], 0);
    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "issues"), "partial");
    assert_eq!(coverage_status(&o, "pull_requests"), "complete");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_sync_is_refused_while_one_is_running() {
    let world = World::base();
    let server = serve(&world).await;
    pr_detail_mock(
        "acme",
        "widget",
        20,
        ResponseTemplate::new(200)
            .set_body_json(world.pr_body(&world.prs[2]))
            .set_delay(Duration::from_secs(3)),
        1,
    )
    .mount(&server)
    .await;
    let env = Env::new(&server);
    let first = env
        .command(&["sync", "--since", SINCE, "--until", UNTIL])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The lock is held once the first sync starts searching.
    let started = wait_until(Duration::from_secs(10), || async {
        requests(&server)
            .await
            .iter()
            .any(|r| r.url.path() == "/search/commits")
    })
    .await;
    assert!(started, "first sync never started");

    let second = env.run(&["sync", "--since", SINCE, "--until", UNTIL]).await;
    second.expect_code(5).assert_clean();
    assert!(
        second.stderr.contains("already running"),
        "{}",
        second.stderr
    );
    // Clearing the cache under a running sync is refused too.
    let clear = env.run(&["cache", "clear"]).await;
    clear.expect_code(5).assert_clean();
    assert!(clear.stderr.contains("already running"), "{}", clear.stderr);

    let out = tokio::task::spawn_blocking(move || first.wait_with_output().unwrap())
        .await
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // After the first one finishes, syncing works again.
    env.sync(&[]).await.expect_code(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_sync_leaves_a_consistent_cache_and_a_rerun_completes() {
    let world = World::base();
    let server = serve(&world).await;
    // The third pull request hangs. With two requests at a time the first
    // two go in one query and the third is fetched on its own.
    pr_detail_mock(
        "acme",
        "widget",
        20,
        ResponseTemplate::new(200)
            .set_body_json(world.pr_body(&world.prs[2]))
            .set_delay(Duration::from_secs(30)),
        1,
    )
    .mount(&server)
    .await;
    let env = Env::new(&server);
    let mut child = env
        .command(&[
            "sync",
            "--since",
            SINCE,
            "--until",
            UNTIL,
            "--concurrency",
            "2",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Killed while the third is in flight, after the first two are stored.
    let reached = wait_until(Duration::from_secs(15), || async {
        if pr_detail_requests(&requests(&server).await, 20) == 0 {
            return false;
        }
        let st = env.run(&["cache", "status", "--format", "json"]).await;
        serde_json::from_str::<Value>(&st.stdout).is_ok_and(|s| s["pull_requests"] == 2)
    })
    .await;
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(reached, "sync never reached the last pull request");

    // The pull requests fetched before the kill are stored and the
    // database is intact.
    let st = env.run(&["cache", "status", "--format", "json"]).await;
    st.expect_code(0).assert_clean();
    let st = st.json();
    assert_eq!(st["pull_requests"], 2, "{st}");
    let doc = env.run(&["doctor", "--offline", "--format", "json"]).await;
    doc.assert_clean();
    let checks = doc.json()["checks"].clone();
    assert!(
        checks
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["message"] == "cache integrity: ok" && c["ok"] == true),
        "{checks}"
    );
    // Not reported as complete.
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(6);

    // Rerun after GitHub responds normally: completes and matches a clean run.
    reserve(&server, &world).await;
    let r = env.sync(&[]).await;
    r.expect_code(0);
    assert_eq!(r.json()["pull_requests_fetched"], 1);
    let resumed = env.offline_json(&["overview"]).await.json();

    let clean = Env::new(&server);
    clean.sync(&[]).await.expect_code(0);
    let fresh = clean.offline_json(&["overview"]).await.json();
    assert_eq!(resumed["metrics"], fresh["metrics"]);
    assert_eq!(coverage_status(&resumed, "pull_requests"), "complete");
}

#[tokio::test(flavor = "multi_thread")]
async fn corrupt_cache_is_reported_as_a_cache_error() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    let garbage: Vec<u8> = (0..64 * 1024u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13).to_le_bytes()[0])
        .collect();
    std::fs::write(env.db_path(), &garbage).unwrap();

    for args in [
        vec!["cache", "status"],
        vec!["overview", "--offline"],
        vec!["sync", "--since", SINCE, "--until", UNTIL],
    ] {
        let r = env.run(&args).await;
        r.expect_code(5).assert_clean();
        assert!(r.stderr.contains("corrupt"), "{args:?}: {}", r.stderr);
    }
    // The damaged file is left alone for the user to inspect or delete.
    assert_eq!(std::fs::read(env.db_path()).unwrap(), garbage);
}

/// Whether permission bits are enforced for this process (not root).
#[cfg(unix)]
fn permissions_enforced(file: &std::path::Path) -> bool {
    std::fs::OpenOptions::new().write(true).open(file).is_err()
}

/// Says loudly that a permission test checked nothing. As root (or with a
/// capability that bypasses file modes) a read-only cache cannot be
/// simulated, so the test is skipped rather than reported as verified.
/// The message goes to stderr, which `cargo test -- --nocapture` shows; set
/// `GHUSAGE_REQUIRE_PERMISSION_TESTS=1` to turn the skip into a failure.
#[cfg(unix)]
fn report_skipped(test: &str) {
    let msg = format!(
        "SKIPPED {test}: file permissions are not enforced for this user \
         (running as root?); nothing was verified"
    );
    assert!(
        std::env::var_os("GHUSAGE_REQUIRE_PERMISSION_TESTS").is_none_or(|v| v.is_empty()),
        "{msg}"
    );
    eprintln!("{msg}");
}

#[cfg(unix)]
fn set_mode(p: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn read_only_cache_is_a_cache_error_and_data_survives() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0);
    let before = env.offline_json(&["overview"]).await.json();
    let size_before = std::fs::metadata(env.db_path()).unwrap().len();

    set_mode(&env.db_path(), 0o444);
    set_mode(env.data_dir(), 0o555);
    if !permissions_enforced(&env.db_path()) {
        set_mode(env.data_dir(), 0o755);
        set_mode(&env.db_path(), 0o644);
        report_skipped("read_only_cache_is_a_cache_error_and_data_survives");
        return;
    }
    let mut results = Vec::new();
    for args in [
        vec!["sync", "--since", SINCE, "--until", UNTIL, "--full"],
        vec!["cache", "clear"],
    ] {
        let r = env.run(&args).await;
        results.push((args, r));
    }
    // Restore before asserting so the temp dir can be cleaned up.
    set_mode(env.data_dir(), 0o755);
    set_mode(&env.db_path(), 0o644);
    for (args, r) in &results {
        r.assert_clean();
        assert_eq!(r.code, Some(5), "{args:?}: {}{}", r.stdout, r.stderr);
        let msg = r.stderr.to_lowercase();
        assert!(
            msg.contains("read-only")
                || msg.contains("readonly")
                || msg.contains("permission")
                || msg.contains("unable to open"),
            "{args:?}: not understandable: {}",
            r.stderr
        );
    }
    assert_eq!(std::fs::metadata(env.db_path()).unwrap().len(), size_before);
    let after = env.offline_json(&["overview"]).await.json();
    assert_eq!(before["metrics"], after["metrics"]);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn reading_a_read_only_cache_works_offline() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0);
    let before = env.offline_json(&["overview"]).await.json();
    set_mode(&env.db_path(), 0o444);
    set_mode(env.data_dir(), 0o555);
    let enforced = permissions_enforced(&env.db_path());
    let r = env.offline_json(&["overview"]).await;
    let st = env.run(&["cache", "status"]).await;
    set_mode(env.data_dir(), 0o755);
    set_mode(&env.db_path(), 0o644);
    if !enforced {
        report_skipped("reading_a_read_only_cache_works_offline");
        return;
    }
    r.assert_clean();
    st.assert_clean();
    // Reading needs no write access: the cached data is shown unchanged.
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert_eq!(r.json()["metrics"], before["metrics"]);
    assert_eq!(st.code, Some(0), "{}", st.stderr);
}

/// Runs `ghusage` with a tiny file size limit, so every database write
/// fails as it would on a full disk (SIGXFSZ ignored => EFBIG).
#[cfg(unix)]
async fn run_with_file_size_limit(env: &Env, args: &[&str]) -> Run {
    let mut c = std::process::Command::new("/bin/sh");
    env.configure(&mut c);
    c.arg("-c")
        .arg("trap '' XFSZ; ulimit -f 8 || exit 99; exec \"$0\" \"$@\"")
        .arg(bin())
        .args(args);
    env.run_command(c).await
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn failing_database_writes_are_cache_errors_and_keep_data() {
    let world = World::base();
    let server = serve(&world).await;

    // A brand-new cache cannot even be created.
    let fresh = Env::new(&server);
    let r = run_with_file_size_limit(&fresh, &["sync", "--since", SINCE, "--until", UNTIL]).await;
    assert_ne!(r.code, Some(99), "ulimit unsupported");
    r.assert_clean();
    assert_eq!(r.code, Some(5), "{}{}", r.stdout, r.stderr);

    // An existing cache: a refetch that cannot write fails cleanly...
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0);
    let before = env.offline_json(&["overview"]).await.json();
    let r = run_with_file_size_limit(
        &env,
        &["sync", "--since", SINCE, "--until", UNTIL, "--full"],
    )
    .await;
    r.assert_clean();
    assert_eq!(r.code, Some(5), "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("cache"), "{}", r.stderr);

    // ...and the cache is intact afterwards.
    let doc = env.run(&["doctor", "--offline", "--format", "json"]).await;
    assert!(
        doc.json()["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["message"] == "cache integrity: ok"),
        "{}",
        doc.stdout
    );
    let after = env.offline_json(&["overview"]).await.json();
    assert_eq!(before["metrics"], after["metrics"]);
}

#[tokio::test(flavor = "multi_thread")]

async fn failing_issue_history_page_is_not_reported_complete() {
    let mut world = World::base();
    // acme/widget#7 has a second page of timeline items that keeps failing.
    let i2 = world.issues.iter_mut().find(|i| i.number == 7).unwrap();
    i2.gql["timelineItems"]["pageInfo"] = page_info(true, Some("cursor-1"));
    let server = serve(&world).await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(wiremock::matchers::body_string_contains(
            "query IssueTimelinePage",
        ))
        .respond_with(server_error())
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    let pages = requests(&server)
        .await
        .iter()
        .filter(|q| body_str(q).contains("query IssueTimelinePage"))
        .count();
    assert!(pages > 0, "the second history page was never requested");
    r.assert_clean();
    let o = env.offline_json(&["overview"]).await.json();
    assert_ne!(
        coverage_status(&o, "issues"),
        "complete",
        "issue history is missing a page"
    );
    assert_eq!(r.code, Some(4), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn request_timeout_makes_sync_partial_and_a_rerun_completes_it() {
    let world = World::base();
    let server = serve(&world).await;
    // PR #20's detail answers only after 5 s; the client gives up on a
    // request after 1 s. The limit is far above how long the mock server
    // takes for every other request, even on a slow runner, so only #20
    // times out.
    let slow = world.pr_body(world.prs.iter().find(|p| p.number == 20).unwrap());
    pr_detail_mock(
        "acme",
        "widget",
        20,
        ResponseTemplate::new(200)
            .set_body_json(slow)
            .set_delay(Duration::from_secs(5)),
        1,
    )
    .mount(&server)
    .await;
    let env = Env::new(&server);
    let timed_sync = || {
        let mut c = env.command(&[
            "sync", "--since", SINCE, "--until", UNTIL, "--format", "json",
        ]);
        c.env("GHUSAGE_TIMEOUT_MS", "1000");
        c
    };

    // The first start of a freshly built binary can take seconds while the
    // operating system loads and scans it. Start it once before timing, so
    // the limit below applies to the sync.
    env.run(&["--version"]).await.expect_code(0);
    let start = Instant::now();
    let r = env.run_command(timed_sync()).await;
    // 5 attempts x 1 s plus small backoffs: far below a single default
    // 30 s timeout, so the setting took effect.
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}\n{}",
        start.elapsed(),
        r.stdout
    );
    r.expect_code(4).assert_clean();
    let s = r.json();
    assert_eq!(s["status"], "partial");
    // #3 and #10 were fetched; #20 timed out.
    assert_eq!(s["pull_requests_fetched"], 2, "{s}");
    let failures = s["failures"].to_string();
    assert!(failures.contains("acme/widget#20"), "{failures}");
    assert!(failures.contains("timed out"), "{failures}");
    // The client tries one request at most 5 times (its default attempt
    // limit), so #20 accounts for at least 4 retries. The aggregate retry
    // count can be higher when another request times out on a loaded runner;
    // the per-pull-request assertions below keep the timeout scenario exact.
    assert!(s["api"]["retries"].as_u64().unwrap_or(0) >= 4, "{s}");
    let reqs = requests(&server).await;
    assert!((1..=5).contains(&pr_detail_requests(&reqs, 20)));
    assert_eq!(pr_detail_requests(&reqs, 10), 1);
    assert_eq!(pr_detail_requests(&reqs, 3), 1);

    // What did arrive is stored and the gap is visible.
    assert_eq!(cached_prs(&env).await, vec![3, 10]);
    let o = env.offline_json(&["overview"]).await;
    o.expect_code(0).assert_clean();
    let o = o.json();
    assert_eq!(coverage_status(&o, "pull_requests"), "partial");
    assert_eq!(coverage_status(&o, "commits"), "complete");
    // Commits are unaffected: search sha 1, 2, 3 plus my pull request
    // commits sha 11, 12 (#10) and 21 (#3) = 6, as after a clean sync.
    assert_eq!(o["metrics"]["commits"], 6);
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(6);

    // GitHub answers promptly again: the rerun fills the gap.
    reserve(&server, &world).await;
    let r = env.run_command(timed_sync()).await;
    r.expect_code(0).assert_clean();
    let s = r.json();
    assert_eq!(s["status"], "complete");
    assert_eq!(s["pull_requests_fetched"], 1, "{s}");
    assert_eq!(cached_prs(&env).await, vec![3, 10, 20]);
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(0);
}

/// The issue search, answered with `response` (at a higher priority than the
/// fixture's).
async fn mount_issue_search(server: &wiremock::MockServer, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param_contains("q", format!("involves:{ME} is:issue")))
        .respond_with(response)
        .with_priority(1)
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_issue_search_keeps_pull_requests_and_commits() {
    let world = World::base();
    // What a sync without failures stores.
    let clean_server = serve(&world).await;
    let clean = Env::new(&clean_server);
    clean.sync(&[]).await.expect_code(0);
    let expected = clean.offline_json(&["overview"]).await.json();

    let server = serve(&world).await;
    mount_issue_search(&server, server_error()).await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(4).assert_clean();
    assert!(r.stderr.contains("issue sync failed"), "{}", r.stderr);
    let s = r.json();
    assert_eq!(s["status"], "partial");
    // The pull request and commit phases went on to the end.
    assert_eq!(s["pull_requests_fetched"], 3, "{s}");
    assert_eq!(
        s["commits_found"],
        expected_commits_found(&clean).await,
        "{s}"
    );
    assert_eq!(s["issues_fetched"], 0, "{s}");
    assert!(
        s["failures"].to_string().contains("issue sync failed"),
        "{s}"
    );
    assert_eq!(cached_prs(&env).await, vec![3, 10, 20]);

    let o = env.offline_json(&["overview"]).await;
    o.expect_code(0).assert_clean();
    let o = o.json();
    assert_eq!(coverage_status(&o, "pull_requests"), "complete");
    assert_eq!(coverage_status(&o, "issues"), "partial");
    let reasons = coverage_reasons(&o, "issues").join(" ");
    assert!(reasons.contains("issue sync failed"), "{reasons}");
    // Commits were all stored, but which repositories the subject is
    // related to through issues is unknown, so they are not complete.
    assert_eq!(o["metrics"]["commits"], expected["metrics"]["commits"]);
    assert_eq!(coverage_status(&o, "commits"), "partial");
    let reasons = coverage_reasons(&o, "commits").join(" ");
    assert!(reasons.contains("issue"), "{reasons}");
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(6);

    // GitHub recovers: the rerun fetches what is missing and nothing else.
    reserve(&server, &world).await;
    let r = env.sync(&[]).await;
    r.expect_code(0).assert_clean();
    let s = r.json();
    assert_eq!(s["status"], "complete", "{s}");
    assert_eq!(s["pull_requests_fetched"], 0, "{s}");
    assert_eq!(s["issues_fetched"], 2, "{s}");
    assert_eq!(all_pr_detail_requests(&requests(&server).await), 0);
    let o = env.offline_json(&["overview"]).await.json();
    for kind in ["commits", "pull_requests", "issues"] {
        assert_eq!(coverage_status(&o, kind), "complete", "{kind}");
    }
    assert_eq!(o["metrics"], expected["metrics"]);
    // Syncing again changes no number.
    env.sync(&["--full"]).await.expect_code(0);
    let again = env.offline_json(&["overview"]).await.json();
    assert_eq!(again["metrics"], expected["metrics"]);
}

/// Commits found by a sync without failures.
async fn expected_commits_found(env: &Env) -> Value {
    env.sync(&["--full"]).await.json()["commits_found"].clone()
}

/// A search rate limit too far away to wait for, as GitHub answers once
/// the hourly search quota is used up.
fn search_limit_used_up() -> ResponseTemplate {
    let reset = (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp();
    ResponseTemplate::new(403)
        .insert_header("x-ratelimit-remaining", "0")
        .insert_header("x-ratelimit-limit", "30")
        .insert_header("x-ratelimit-reset", reset.to_string().as_str())
        .set_body_json(json!({ "message": "API rate limit exceeded" }))
}

/// Search requests for pull requests among `reqs`.
fn pull_request_searches(reqs: &[wiremock::Request]) -> usize {
    reqs.iter()
        .filter(|r| r.url.path() == "/search/issues")
        .filter(|r| {
            r.url
                .query_pairs()
                .any(|(k, v)| k == "q" && v.contains("is:pr"))
        })
        .count()
}

/// The issue search hits a rate limit too far away to wait for: the sync
/// does not wait, and the pull requests already covered stay complete.
///
/// A search rate limit stops every search of the sync, because GitHub
/// counts them all against one quota. A phase whose searches are not all
/// sent yet when that happens cannot complete, whatever order the requests
/// happen to go out in. So the pull requests are synced first by a sync
/// whose issue search fails with a server error, which stops nothing; the
/// second sync then has no pull request search left to send.
#[tokio::test(flavor = "multi_thread")]
async fn issue_search_waiting_too_long_for_the_rate_limit_keeps_the_other_phases() {
    let world = World::base();
    let server = serve(&world).await;
    mount_issue_search(&server, server_error()).await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(4).assert_clean();
    assert_eq!(r.json()["pull_requests_fetched"], 3, "{}", r.stdout);
    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "pull_requests"), "complete");
    assert_eq!(coverage_status(&o, "issues"), "partial");

    reserve(&server, &world).await;
    mount_issue_search(&server, search_limit_used_up()).await;
    let start = Instant::now();
    let r = env.sync(&[]).await;
    assert!(start.elapsed() < Duration::from_secs(20), "sync waited");
    r.expect_code(4).assert_clean();
    assert!(r.stderr.contains("rate limit"), "{}", r.stderr);
    let s = r.json();
    assert_eq!(s["status"], "partial");
    assert_eq!(pull_request_searches(&requests(&server).await), 0, "{s}");
    assert_eq!(cached_prs(&env).await, vec![3, 10, 20]);
    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "pull_requests"), "complete");
    assert_eq!(coverage_status(&o, "issues"), "partial");
    let reasons = coverage_reasons(&o, "issues").join(" ");
    assert!(reasons.contains("rate limit"), "{reasons}");
}

/// The `reviewed-by:` search hits a rate limit too far away to wait for.
/// It is only sent once the `involves:` search has answered, so the pull
/// requests that search found are still fetched, but the pull requests are
/// not complete.
#[tokio::test(flavor = "multi_thread")]
async fn pull_request_search_waiting_too_long_for_the_rate_limit_keeps_what_was_found() {
    let world = World::base();
    let server = serve(&world).await;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param_contains("q", format!("reviewed-by:{ME} is:pr")))
        .respond_with(search_limit_used_up())
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let start = Instant::now();
    let r = env.sync(&[]).await;
    assert!(start.elapsed() < Duration::from_secs(20), "sync waited");
    r.expect_code(4).assert_clean();
    assert!(
        r.stderr.contains("pull request sync failed"),
        "{}",
        r.stderr
    );
    let s = r.json();
    assert_eq!(s["status"], "partial");
    assert_eq!(s["pull_requests_fetched"], 3, "{s}");
    assert_eq!(cached_prs(&env).await, vec![3, 10, 20]);
    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "pull_requests"), "partial");
    let reasons = coverage_reasons(&o, "pull_requests").join(" ");
    assert!(reasons.contains("rate limit"), "{reasons}");
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_token_in_the_issue_search_still_stops_the_sync() {
    let world = World::base();
    let server = serve(&world).await;
    mount_issue_search(
        &server,
        ResponseTemplate::new(401).set_body_json(json!({
            "message": "Bad credentials", "documentation_url": "https://docs.github.com/rest"
        })),
    )
    .await;
    let env = Env::new(&server);
    let r = env.run(&["sync", "--since", SINCE, "--until", UNTIL]).await;
    r.expect_code(3).assert_clean();
    assert!(
        r.stderr.to_lowercase().contains("authentication"),
        "{}",
        r.stderr
    );
    // No coverage is recorded for the issues that were never fetched.
    let db = rusqlite::Connection::open(env.db_path()).unwrap();
    let issues: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM coverage_intervals WHERE data_kind = 'issues'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(issues, 0);
    let status: String = db
        .query_row(
            "SELECT status FROM sync_runs ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_pull_request_search_keeps_issues_and_commits() {
    let world = World::base();
    let clean_server = serve(&world).await;
    let clean = Env::new(&clean_server);
    clean.sync(&[]).await.expect_code(0);
    let expected = clean.offline_json(&["overview"]).await.json();

    // `involves:` answers, then `reviewed-by:` keeps failing.
    let server = serve(&world).await;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .and(query_param_contains("q", format!("reviewed-by:{ME} is:pr")))
        .respond_with(server_error())
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(4).assert_clean();
    assert!(
        r.stderr.contains("pull request sync failed"),
        "{}",
        r.stderr
    );
    let s = r.json();
    assert_eq!(s["status"], "partial");
    assert_eq!(s["issues_fetched"], 2, "{s}");
    // What the search that answered found is counted and was fetched.
    let found = s["pull_requests_found"].as_u64().unwrap();
    assert!(found > 0, "{s}");
    assert_eq!(s["pull_requests_fetched"].as_u64().unwrap(), found, "{s}");

    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "issues"), "complete");
    assert_eq!(coverage_status(&o, "pull_requests"), "partial");
    let reasons = coverage_reasons(&o, "pull_requests").join(" ");
    assert!(reasons.contains("pull request sync failed"), "{reasons}");
    assert_eq!(coverage_status(&o, "commits"), "partial");
    let reasons = coverage_reasons(&o, "commits").join(" ");
    assert!(
        reasons.contains("repositories of pull requests unknown"),
        "{reasons}"
    );

    reserve(&server, &world).await;
    let r = env.sync(&[]).await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.json()["status"], "complete");
    let o = env.offline_json(&["overview"]).await.json();
    for kind in ["commits", "pull_requests", "issues"] {
        assert_eq!(coverage_status(&o, kind), "complete", "{kind}");
    }
    assert_eq!(o["metrics"], expected["metrics"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_commit_search_keeps_pull_requests_and_issues() {
    let world = World::base();
    let clean_server = serve(&world).await;
    let clean = Env::new(&clean_server);
    clean.sync(&[]).await.expect_code(0);
    let expected = clean.offline_json(&["overview"]).await.json();

    let server = serve(&world).await;
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .respond_with(server_error())
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(4).assert_clean();
    assert!(r.stderr.contains("commit sync failed"), "{}", r.stderr);
    let s = r.json();
    assert_eq!(s["status"], "partial");
    assert_eq!(s["pull_requests_fetched"], 3, "{s}");
    assert_eq!(s["issues_fetched"], 2, "{s}");
    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "pull_requests"), "complete");
    assert_eq!(coverage_status(&o, "issues"), "complete");
    assert_eq!(coverage_status(&o, "commits"), "partial");
    let reasons = coverage_reasons(&o, "commits").join(" ");
    assert!(reasons.contains("commit sync failed"), "{reasons}");

    // The rerun fetches the commits and nothing else.
    reserve(&server, &world).await;
    let r = env.sync(&[]).await;
    r.expect_code(0).assert_clean();
    let s = r.json();
    assert_eq!(s["status"], "complete", "{s}");
    assert_eq!(s["pull_requests_fetched"], 0, "{s}");
    assert_eq!(s["issues_fetched"], 0, "{s}");
    let o = env.offline_json(&["overview"]).await.json();
    for kind in ["commits", "pull_requests", "issues"] {
        assert_eq!(coverage_status(&o, kind), "complete", "{kind}");
    }
    assert_eq!(o["metrics"], expected["metrics"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_warns_about_a_failed_phase_even_after_many_other_failures() {
    let mut world = World::base();
    // Seven pull requests, none of which can be fetched.
    for n in 0..4_u64 {
        let mut p = pr_b();
        p.number = 100 + n;
        p.node_id = format!("PR_X{n}");
        p.gql["id"] = json!(p.node_id);
        p.gql["number"] = json!(p.number);
        world.prs.push(p);
    }
    let server = serve(&world).await;
    for query in ["query PullRequestBatch", "query PullRequestDetail"] {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(wiremock::matchers::body_string_contains(query))
            .respond_with(server_error())
            .with_priority(1)
            .mount(&server)
            .await;
    }
    // The issue search fails too, after the pull requests (each attempt
    // waits), so its failure comes after theirs.
    mount_issue_search(
        &server,
        server_error().set_delay(Duration::from_millis(400)),
    )
    .await;
    let env = Env::new(&server);
    let r = env
        .run(&[
            "overview", "--since", SINCE, "--until", UNTIL, "--format", "json",
        ])
        .await;
    r.expect_code(0).assert_clean();
    let pr_failures = r
        .stderr
        .lines()
        .filter(|l| l.starts_with("warning: ") && l.contains('#'))
        .count();
    assert!(pr_failures >= 5, "{}", r.stderr);
    assert!(
        r.stderr.contains("warning: issue sync failed"),
        "{}",
        r.stderr
    );
    assert_ne!(coverage_status(&r.json(), "issues"), "complete");
}

/// Repositories whose default branch commits were listed, as `owner/name`,
/// one per request.
fn branch_listings(reqs: &[wiremock::Request]) -> Vec<String> {
    reqs.iter()
        .filter_map(|r| {
            let repo = r
                .url
                .path()
                .strip_prefix("/repos/")?
                .strip_suffix("/commits")?;
            (repo.matches('/').count() == 1).then(|| repo.to_string())
        })
        .collect()
}

/// Default branch listings stored as finished while their commit range is
/// not covered yet.
fn finished_listings(env: &Env) -> i64 {
    let Ok(db) = rusqlite::Connection::open_with_flags(
        env.db_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return 0;
    };
    db.query_row(
        "SELECT COUNT(*) FROM sync_cursors WHERE key LIKE 'commit\\_listing:%' ESCAPE '\\'",
        [],
        |row| row.get(0),
    )
    .unwrap_or(0)
}

/// Starts a sync over the standard period and kills it once `ready` holds.
async fn kill_sync_when<F, Fut>(env: &Env, ready: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    kill_sync_until(env, UNTIL, ready).await
}

/// [`kill_sync_when`] for a period ending at `until`.
async fn kill_sync_until<F, Fut>(env: &Env, until: &str, ready: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut child = env
        .command(&["sync", "--since", SINCE, "--until", until, "--yes"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let reached = wait_until(Duration::from_secs(15), ready).await;
    child.kill().unwrap();
    child.wait().unwrap();
    reached
}

/// Kills a sync whose commit search never answers once the default
/// branches of all three repositories are listed.
async fn kill_sync_during_commit_search(server: &wiremock::MockServer, env: &Env) {
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(search_page(vec![]))
                .set_delay(Duration::from_secs(60)),
        )
        .with_priority(1)
        .mount(server)
        .await;
    let reached = kill_sync_when(env, || async { finished_listings(env) == 3 }).await;
    assert!(reached, "the default branch listings were never stored");
}

/// Metrics of an uninterrupted sync of `world` over the standard period.
async fn clean_metrics(world: &World) -> Value {
    let server = serve(world).await;
    let clean = Env::new(&server);
    clean.sync(&[]).await.expect_code(0);
    clean.offline_json(&["overview"]).await.json()["metrics"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_commit_search_keeps_the_listed_default_branches_for_the_rerun() {
    let world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    kill_sync_during_commit_search(&server, &env).await;
    env.run(&[
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--offline",
        "--require-complete",
    ])
    .await
    .expect_code(6);

    reserve(&server, &world).await;
    let r = env.sync(&[]).await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.json()["status"], "complete");
    let reqs = requests(&server).await;
    assert_eq!(branch_listings(&reqs), Vec::<String>::new());
    assert!(reqs.iter().any(|r| r.url.path() == "/search/commits"));
    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "commits"), "complete");
    assert_eq!(o["metrics"], clean_metrics(&world).await);
    assert_eq!(finished_listings(&env), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_sync_mid_listing_lists_only_that_repository_again() {
    let world = World::base();
    let server = serve(&world).await;
    let dotfiles = &world.repos[1];
    let listing = format!("/repos/{}/{}/commits", dotfiles.owner, dotfiles.name);
    let next = format!("{}{listing}?author={ME}&page=2", server.uri());
    Mock::given(method("GET"))
        .and(path(listing.as_str()))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([]))
                .set_delay(Duration::from_secs(60)),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(listing.as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([dotfiles.default_branch[0]]))
                .insert_header("link", format!("<{next}>; rel=\"next\"").as_str()),
        )
        .with_priority(2)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let reached = kill_sync_when(&env, || async {
        let second_page = requests(&server)
            .await
            .iter()
            .any(|r| r.url.query().is_some_and(|q| q.contains("page=2")));
        second_page && finished_listings(&env) == 2
    })
    .await;
    assert!(reached, "the sync never reached the second page");

    reserve(&server, &world).await;
    let r = env.sync(&[]).await;
    r.expect_code(0).assert_clean();
    assert_eq!(
        branch_listings(&requests(&server).await),
        vec![format!("{}/{}", dotfiles.owner, dotfiles.name)]
    );
    let o = env.offline_json(&["overview"]).await.json();
    assert_eq!(coverage_status(&o, "commits"), "complete");
    assert_eq!(o["metrics"], clean_metrics(&world).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn rerun_over_a_longer_period_lists_from_the_overlap_and_finds_new_commits() {
    let mut world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    kill_sync_during_commit_search(&server, &env).await;

    // Pushed after the interruption, and not found by commit search yet.
    let until = "2024-03-12";
    let widget = &mut world.repos[0];
    let new_commit = list_commit(
        &widget.rest,
        &sha(7),
        Some((ME, ME_ID, "User")),
        "2024-03-11T09:00:00Z",
        1,
    );
    widget.default_branch.insert(0, new_commit);
    let pushed_now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    widget.listed["pushed_at"] = json!(pushed_now);
    reserve(&server, &world).await;
    let sync = [
        "sync", "--since", SINCE, "--until", until, "--format", "json",
    ];
    let r = env.run(&sync).await;
    r.expect_code(0).assert_clean();
    let reqs = requests(&server).await;
    assert_eq!(branch_listings(&reqs), vec!["acme/widget"]);
    // Three days before the end of the earlier period, less the margin of
    // a day every listing is asked with.
    let listings = reqs
        .iter()
        .filter(|r| r.url.path().starts_with("/repos/") && r.url.path().ends_with("/commits"));
    for r in listings {
        let since = r.url.query_pairs().find(|(k, _)| k == "since").unwrap().1;
        assert_eq!(since, "2024-03-07T00:00:00Z", "{}", r.url);
    }

    let report = ["overview", "--since", SINCE, "--until", until, "--offline"];
    let resumed = env
        .run(&[&report[..], &["--format", "json"]].concat())
        .await;
    let clean_server = serve(&world).await;
    let clean = Env::new(&clean_server);
    clean.run(&sync).await.expect_code(0);
    let fresh = clean
        .run(&[&report[..], &["--format", "json"]].concat())
        .await;
    let (resumed, fresh) = (resumed.json(), fresh.json());
    assert_eq!(coverage_status(&resumed, "commits"), "complete");
    assert_eq!(resumed["metrics"], fresh["metrics"]);
    assert_eq!(
        resumed["metrics"]["last_activity"], "2024-03-11T09:00:00Z",
        "{}",
        resumed["metrics"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn listings_of_an_interrupted_sync_are_kept_per_sync_mode_and_full_ignores_them() {
    let world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    kill_sync_during_commit_search(&server, &env).await;

    reserve(&server, &world).await;
    env.sync(&["--public-only"]).await.expect_code(0);
    let mut listed = branch_listings(&requests(&server).await);
    listed.sort();
    assert_eq!(listed, vec!["acme/widget", "me/dotfiles"]);

    reserve(&server, &world).await;
    env.sync(&["--full"]).await.expect_code(0);
    let mut listed = branch_listings(&requests(&server).await);
    listed.sort();
    assert_eq!(listed, vec!["acme/secret", "acme/widget", "me/dotfiles"]);
}

/// Metrics of `env` and of an uninterrupted sync of `world`, both over the
/// period of `sync_args` and `report_args`.
async fn resumed_and_clean_metrics(
    env: &Env,
    world: &World,
    sync_args: &[&str],
    report_args: &[&str],
) -> (Value, Value) {
    let resumed = env.run(report_args).await.json();
    assert_eq!(coverage_status(&resumed, "commits"), "complete");
    let server = serve(world).await;
    let clean = Env::new(&server);
    clean.run(sync_args).await.expect_code(0);
    let fresh = clean.run(report_args).await.json();
    (resumed["metrics"].clone(), fresh["metrics"].clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn rerun_after_a_sync_of_a_past_period_lists_what_was_pushed_after_its_end() {
    let mut world = World::base();
    let widget = &mut world.repos[0];
    let late = list_commit(
        &widget.rest,
        &sha(7),
        Some((ME, ME_ID, "User")),
        "2024-03-11T09:00:00Z",
        1,
    );
    widget.default_branch.insert(0, late);
    widget.listed["pushed_at"] = json!("2024-03-11T10:00:00Z");
    let server = serve(&world).await;
    let env = Env::new(&server);
    kill_sync_during_commit_search(&server, &env).await;

    reserve(&server, &world).await;
    let until = "2024-03-12";
    let sync = [
        "sync", "--since", SINCE, "--until", until, "--format", "json",
    ];
    env.run(&sync).await.expect_code(0).assert_clean();
    assert_eq!(
        branch_listings(&requests(&server).await),
        vec!["acme/widget"]
    );
    let report = [
        "overview",
        "--since",
        SINCE,
        "--until",
        until,
        "--offline",
        "--format",
        "json",
    ];
    let (resumed, fresh) = resumed_and_clean_metrics(&env, &world, &sync, &report).await;
    assert_eq!(resumed, fresh);
    assert_eq!(resumed["last_activity"], "2024-03-11T09:00:00Z");
}

#[tokio::test(flavor = "multi_thread")]
async fn rerun_from_an_earlier_start_lists_the_default_branches_again() {
    let mut world = World::base();
    let widget = &mut world.repos[0];
    let early = list_commit(
        &widget.rest,
        &sha(7),
        Some((ME, ME_ID, "User")),
        "2024-03-01T09:00:00Z",
        1,
    );
    widget.default_branch.push(early);
    let server = serve(&world).await;
    let env = Env::new(&server);
    kill_sync_during_commit_search(&server, &env).await;

    reserve(&server, &world).await;
    let since = "2024-02-28";
    let sync = [
        "sync", "--since", since, "--until", UNTIL, "--format", "json",
    ];
    env.run(&sync).await.expect_code(0).assert_clean();
    assert!(branch_listings(&requests(&server).await).contains(&"acme/widget".to_string()));
    let report = [
        "overview",
        "--since",
        since,
        "--until",
        UNTIL,
        "--offline",
        "--format",
        "json",
    ];
    let (resumed, fresh) = resumed_and_clean_metrics(&env, &world, &sync, &report).await;
    assert_eq!(resumed, fresh);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_incomplete_listing_is_not_kept_for_the_rerun() {
    let world = World::base();
    let server = serve(&world).await;
    let dotfiles = &world.repos[1];
    let listing = format!("/repos/{}/{}/commits", dotfiles.owner, dotfiles.name);
    let mut items = dotfiles.default_branch.clone();
    items.push(json!("unreadable"));
    Mock::given(method("GET"))
        .and(path(listing.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(items)))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(search_page(vec![]))
                .set_delay(Duration::from_secs(60)),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let reached = kill_sync_when(&env, || async {
        let reqs = requests(&server).await;
        let listed = reqs.iter().any(|r| r.url.path() == listing);
        let searched = reqs.iter().any(|r| r.url.path() == "/search/commits");
        if listed && searched && finished_listings(&env) == 2 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            true
        } else {
            false
        }
    })
    .await;
    assert!(
        reached,
        "the other default branch listings were never stored"
    );
    assert_eq!(finished_listings(&env), 2);

    reserve(&server, &world).await;
    env.sync(&[]).await.expect_code(0).assert_clean();
    assert_eq!(
        branch_listings(&requests(&server).await),
        vec![format!("{}/{}", dotfiles.owner, dotfiles.name)]
    );
}

/// The repositories table of `env`, one row per repository.
fn stored_repositories(env: &Env) -> Vec<String> {
    let db = rusqlite::Connection::open(env.db_path()).unwrap();
    let mut stmt = db
        .prepare(
            "SELECT id || ' ' || owner || '/' || name || ' ' || visibility || ' ' || \
             coalesce(viewer_permission, '-') || ' ' || accessible FROM repositories ORDER BY id",
        )
        .unwrap();
    stmt.query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn rerun_stores_a_repository_renamed_since_its_listing_was_kept_with_its_new_name() {
    let mut world = World::base();
    let secret = &mut world.repos[2];
    let only_listed = list_commit(
        &secret.rest,
        &sha(7),
        Some((ME, ME_ID, "User")),
        "2024-03-06T10:00:00Z",
        1,
    );
    secret.default_branch.push(only_listed);
    let server = serve(&world).await;
    let env = Env::new(&server);
    kill_sync_during_commit_search(&server, &env).await;

    let secret = &mut world.repos[2];
    secret.name = "vault".into();
    secret.rest = rest_repo(SECRET_ID, "acme", "Organization", "vault", true);
    secret.listed = listed_repo(&secret.rest, "pull", "2024-03-05T00:00:00Z");
    secret.gql["name"] = json!("vault");
    secret.gql["url"] = json!("https://github.com/acme/vault");
    reserve(&server, &world).await;
    env.sync(&[]).await.expect_code(0).assert_clean();
    assert_eq!(
        branch_listings(&requests(&server).await),
        Vec::<String>::new()
    );
    let clean_server = serve(&world).await;
    let clean = Env::new(&clean_server);
    clean.sync(&[]).await.expect_code(0);
    assert_eq!(stored_repositories(&env), stored_repositories(&clean));
}

/// An end far enough in the future for any run of these tests.
const FUTURE: &str = "2099-12-31";

/// `sync` of a period that has not ended yet.
const FUTURE_SYNC: [&str; 8] = [
    "sync", "--since", SINCE, "--until", FUTURE, "--yes", "--format", "json",
];

async fn future_overview(env: &Env) -> Value {
    let r = env
        .run(&[
            "overview",
            "--since",
            SINCE,
            "--until",
            FUTURE,
            "--offline",
            "--format",
            "json",
        ])
        .await;
    r.expect_code(0);
    r.json()
}

#[tokio::test(flavor = "multi_thread")]
async fn time_that_has_not_happened_is_not_recorded_as_complete() {
    let world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    env.run(&FUTURE_SYNC).await.expect_code(0).assert_clean();
    let o = future_overview(&env).await;
    for kind in ["commits", "pull_requests", "issues"] {
        assert_ne!(coverage_status(&o, kind), "complete", "{kind}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_pushed_after_a_killed_sync_of_an_unfinished_period_is_listed() {
    let mut world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(search_page(vec![]))
                .set_delay(Duration::from_secs(60)),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    let reached = kill_sync_until(&env, FUTURE, || async { finished_listings(&env) == 3 }).await;
    assert!(reached, "the default branch listings were never stored");

    let now = jiff::Timestamp::now().to_string();
    let widget = &mut world.repos[0];
    let new = list_commit(&widget.rest, &sha(90), Some((ME, ME_ID, "User")), &now, 1);
    widget.default_branch.insert(0, new);
    widget.listed["pushed_at"] = json!(now);

    let clean_server = serve(&world).await;
    let clean = Env::new(&clean_server);
    clean.run(&FUTURE_SYNC).await.expect_code(0);

    reserve(&server, &world).await;
    env.run(&FUTURE_SYNC).await.expect_code(0).assert_clean();
    assert_eq!(
        future_overview(&env).await["metrics"],
        future_overview(&clean).await["metrics"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn complete_coverage_stored_past_its_recording_time_is_fetched_again() {
    let mut world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    env.run(&FUTURE_SYNC).await.expect_code(0).assert_clean();
    // What released versions stored: complete up to the requested end.
    let db = rusqlite::Connection::open(env.db_path()).unwrap();
    let future = "2200-01-01T00:00:00Z".parse::<jiff::Timestamp>().unwrap();
    let changed = db
        .execute(
            "UPDATE coverage_intervals SET end_at = ?1, end_at_ns = 0 WHERE status = 'complete'",
            [future.as_second()],
        )
        .unwrap();
    assert!(changed > 0);
    drop(db);
    let o = future_overview(&env).await;
    for kind in ["commits", "pull_requests", "issues"] {
        assert_ne!(coverage_status(&o, kind), "complete", "{kind}");
    }

    let now = jiff::Timestamp::now().to_string();
    let widget = &mut world.repos[0];
    let new = list_commit(&widget.rest, &sha(90), Some((ME, ME_ID, "User")), &now, 1);
    widget.default_branch.insert(0, new);
    widget.listed["pushed_at"] = json!(now);

    let clean_server = serve(&world).await;
    let clean = Env::new(&clean_server);
    clean.run(&FUTURE_SYNC).await.expect_code(0);

    reserve(&server, &world).await;
    env.run(&FUTURE_SYNC).await.expect_code(0).assert_clean();
    assert_eq!(
        future_overview(&env).await["metrics"],
        future_overview(&clean).await["metrics"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sync_of_an_unfinished_period_is_complete_up_to_its_start() {
    let mut world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    let before = jiff::Timestamp::now().as_second();
    env.run(&FUTURE_SYNC).await.expect_code(0).assert_clean();
    let after = jiff::Timestamp::now().as_second();
    let db = rusqlite::Connection::open(env.db_path()).unwrap();
    let (first, last): (i64, i64) = db
        .query_row(
            "SELECT MIN(end_at), MAX(end_at) FROM coverage_intervals WHERE status = 'complete'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(before <= first && last <= after, "{first} {last}");
    drop(db);

    let widget = &mut world.repos[0];
    widget.listed["pushed_at"] = json!(jiff::Timestamp::now().to_string());
    reserve(&server, &world).await;
    env.run(&FUTURE_SYNC).await.expect_code(0).assert_clean();
    let reqs = requests(&server).await;
    let listings: Vec<i64> = reqs
        .iter()
        .filter(|r| r.url.path().starts_with("/repos/") && r.url.path().ends_with("/commits"))
        .map(|r| {
            let since = r.url.query_pairs().find(|(k, _)| k == "since").unwrap().1;
            since.parse::<jiff::Timestamp>().unwrap().as_second()
        })
        .collect();
    assert_ne!(listings, Vec::<i64>::new());
    // Three days before the first sync, less the margin of a day every
    // listing is asked with, from the start of that day.
    let day = 24 * 60 * 60;
    let back = 4 * day;
    for since in listings {
        assert!(
            (before - back - day..=after - back).contains(&since),
            "{since} is not {back} s before the first sync"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_successful_sync_leaves_no_failure_reason_in_future_time() {
    let world = World::base();
    let server = serve(&world).await;
    pr_detail_mock("acme", "widget", 20, server_error(), 1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    env.run(&FUTURE_SYNC).await.expect_code(4).assert_clean();
    let o = future_overview(&env).await;
    assert!(!coverage_reasons(&o, "pull_requests").is_empty(), "{o}");

    reserve(&server, &world).await;
    env.run(&FUTURE_SYNC).await.expect_code(0).assert_clean();
    let o = future_overview(&env).await;
    assert_eq!(
        coverage_reasons(&o, "pull_requests"),
        Vec::<String>::new(),
        "{o}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unfinished_period_is_complete_on_the_first_run_and_on_a_rerun() {
    let world = World::base();
    let server = serve(&world).await;
    let env = Env::new(&server);
    let report = [
        "overview",
        "--since",
        SINCE,
        "--until",
        FUTURE,
        "--yes",
        "--require-complete",
        "--format",
        "json",
    ];
    let first = env.run(&report).await;
    first.expect_code(0).assert_clean();
    let rerun = env.run(&report).await;
    rerun.expect_code(0).assert_clean();
    assert_eq!(first.json()["period"], rerun.json()["period"]);
}
