//! A sync of more than 90 days not cached yet is asked about even with a
//! stored consent, and every sync reports what it sent.

use std::process::Command;

use crate::support::*;
use serde_json::Value;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

/// 91 days, none of them cached.
const LARGE_SINCE: &str = "2024-01-01";
const LARGE_UNTIL: &str = "2024-03-31";

/// A command with a stored consent and no explicit permission, without a
/// terminal.
fn with_stored_consent(env: &Env, args: &[&str]) -> Command {
    write_consent(env, "GH_TOKEN", Some((ME, ME_ID)));
    let mut c = env.command(args);
    c.env_remove("GHUSAGE_ALLOW_SYNC");
    c
}

fn large_sync(extra: &[&'static str]) -> Vec<&'static str> {
    let mut args = vec![
        "sync",
        "--since",
        LARGE_SINCE,
        "--until",
        LARGE_UNTIL,
        "--format",
        "json",
    ];
    args.extend_from_slice(extra);
    args
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_first_sync_does_not_start_without_a_terminal() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    let r = env
        .run_command(with_stored_consent(&env, &large_sync(&[])))
        .await;
    r.expect_code(7).assert_clean();
    assert!(r.stdout.is_empty(), "{}", r.stdout);
    assert!(
        r.stderr.contains("GitHub was not contacted"),
        "{}",
        r.stderr
    );
    assert!(
        r.stderr
            .contains("91 days that are not cached yet (2024-01-01 to 2024-03-31)"),
        "{}",
        r.stderr
    );
    assert!(
        r.stderr.contains("an estimated 1000 API requests"),
        "{}",
        r.stderr
    );
    assert!(r.stderr.contains("--yes"), "{}", r.stderr);
    assert!(requests(&server).await.is_empty());

    // A report over a longer period has nothing cached to show.
    let report = ["overview", "--since", "2023-12-01", "--until", LARGE_UNTIL];
    let r = env.run_command(with_stored_consent(&env, &report)).await;
    r.expect_code(7).assert_clean();
    assert!(r.stderr.contains("nothing is cached"), "{}", r.stderr);
    assert!(requests(&server).await.is_empty());

    // A week is synced without asking.
    let week = ["sync", "--since", SINCE, "--until", UNTIL];
    let r = env.run_command(with_stored_consent(&env, &week)).await;
    r.expect_code(0).assert_clean();
    let synced = requests(&server).await.len();
    assert!(synced > 0);

    // The report then shows the cached week with one note: 115 days are
    // still not cached.
    let r = env.run_command(with_stored_consent(&env, &report)).await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.stderr.matches("note:").count(), 1, "{}", r.stderr);
    assert!(
        r.stderr.contains("115 days that are not cached yet"),
        "{}",
        r.stderr
    );
    assert!(r.stderr.contains("showing cached data"), "{}", r.stderr);
    assert!(!r.stderr.contains("API usage"), "{}", r.stderr);
    assert_eq!(requests(&server).await.len(), synced);
}

#[tokio::test(flavor = "multi_thread")]
async fn yes_and_explicit_permissions_start_a_large_sync_without_asking() {
    for permission in ["--yes", "GHUSAGE_ALLOW_SYNC", "CI"] {
        let server = serve(&World::base()).await;
        let env = Env::new(&server);
        let mut c = if permission == "--yes" {
            with_stored_consent(&env, &large_sync(&["--yes"]))
        } else {
            with_stored_consent(&env, &large_sync(&[]))
        };
        match permission {
            "GHUSAGE_ALLOW_SYNC" => {
                c.env("GHUSAGE_ALLOW_SYNC", "1");
            }
            "CI" => {
                c.env("CI", "true");
            }
            _ => {}
        }
        let r = env.run_command(c).await;
        r.expect_code(0).assert_clean();
        assert!(
            !r.stderr.contains("not contacted"),
            "{permission}: {}",
            r.stderr
        );
        assert!(!requests(&server).await.is_empty(), "{permission}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_incremental_sync_does_not_ask() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.run_command(with_stored_consent(&env, &large_sync(&["--yes"])))
        .await
        .expect_code(0)
        .assert_clean();
    let before = requests(&server).await.len();

    // The same period, and one reaching a few days further, are small.
    for until in [LARGE_UNTIL, "2024-04-05"] {
        let args = [
            "sync",
            "--since",
            LARGE_SINCE,
            "--until",
            until,
            "--format",
            "json",
        ];
        let r = env.run_command(with_stored_consent(&env, &args)).await;
        r.expect_code(0).assert_clean();
        assert!(!r.stderr.contains("not contacted"), "{until}: {}", r.stderr);
    }
    assert!(requests(&server).await.len() > before);

    // `--full` fetches everything again, so it asks.
    let mut args = large_sync(&[]);
    args.push("--full");
    let r = env.run_command(with_stored_consent(&env, &args)).await;
    r.expect_code(7).assert_clean();
    assert!(r.stderr.contains("91 days"), "{}", r.stderr);
}

/// Requests per rate limit resource, as GitHub counts them.
fn recorded_by_resource(reqs: &[wiremock::Request]) -> (usize, usize, usize) {
    let search = reqs
        .iter()
        .filter(|r| r.url.path().starts_with("/search/"))
        .count();
    let graphql = reqs.iter().filter(|r| r.url.path() == "/graphql").count();
    (reqs.len() - search - graphql, search, graphql)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_summary_matches_the_requests_sent() {
    let server = serve(&World::base()).await;
    let reset = jiff::Timestamp::now().as_second() + 3600;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "4321")
                .insert_header("x-ratelimit-resource", "core")
                .insert_header("x-ratelimit-reset", reset.to_string().as_str())
                .set_body_json(World::base().account.rest()),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(0).assert_clean();
    let reqs = requests(&server).await;
    let (core, search, graphql) = recorded_by_resource(&reqs);
    assert!(
        core > 0 && search > 0 && graphql > 0,
        "{core} {search} {graphql}"
    );

    let report = r.json();
    let api = &report["api"];
    assert_eq!(api["requests"], reqs.len(), "{api}");
    assert_eq!(api["core_requests"], core, "{api}");
    assert_eq!(api["search_requests"], search, "{api}");
    assert_eq!(api["graphql_requests"], graphql, "{api}");
    let core_limit: Vec<&Value> = report["rate_limits"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["resource"] == "core")
        .collect();
    assert_eq!(core_limit.len(), 1, "{report}");
    assert_eq!(core_limit[0]["remaining"], 4321);
    assert_eq!(core_limit[0]["limit"], 5000);

    let line = format!(
        "API usage: {} requests (core {core}, search {search}, GraphQL {graphql} using",
        reqs.len()
    );
    assert!(r.stderr.contains(&line), "{}", r.stderr);
    assert!(r.stderr.contains("core 4321/5000"), "{}", r.stderr);
    assert!(r.stderr.contains("; sync complete"), "{}", r.stderr);

    // A report that syncs prints the same summary.
    let before = reqs.len();
    let r = env
        .run(&["overview", "--since", SINCE, "--until", "2024-03-12"])
        .await;
    r.expect_code(0).assert_clean();
    let reqs = requests(&server).await;
    let (core, search, graphql) = recorded_by_resource(&reqs[before..]);
    let line = format!(
        "API usage: {} requests (core {core}, search {search}, GraphQL {graphql} using",
        reqs.len() - before
    );
    assert!(r.stderr.contains(&line), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_sync_reports_the_requests_it_sent() {
    let server = serve(&World::base()).await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("query CommitLineCounts"))
        .respond_with(ResponseTemplate::new(502))
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let r = env.sync(&["--diff-stats"]).await;
    r.expect_code(4).assert_clean();
    let reqs = requests(&server).await;
    let (core, search, graphql) = recorded_by_resource(&reqs);
    let line = format!(
        "API usage: {} requests (core {core}, search {search}, GraphQL {graphql} using",
        reqs.len()
    );
    assert!(r.stderr.contains(&line), "{}", r.stderr);
    assert!(r.stderr.contains("; sync failed"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_whose_account_check_fails_reports_the_request() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.sync(&[]).await.expect_code(0).assert_clean();
    // The next sync fails before the remembered account is checked, and the
    // check afterwards is rejected.
    let lock = env.data_dir().join("sync.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(401))
        .with_priority(1)
        .mount(&server)
        .await;
    let before = requests(&server).await.len();
    let r = env
        .run(&["overview", "--since", SINCE, "--until", "2024-03-12"])
        .await;
    r.expect_code(3).assert_clean();
    let reqs = requests(&server).await;
    let (core, search, graphql) = recorded_by_resource(&reqs[before..]);
    assert!(core > 0, "{}", r.stderr);
    let line = format!(
        "API usage: {} requests (core {core}, search {search}, GraphQL {graphql} using",
        reqs.len() - before
    );
    assert!(r.stderr.contains(&line), "{}", r.stderr);
    assert!(r.stderr.contains("; sync failed"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_first_account_check_reports_the_request() {
    let server = serve(&World::base()).await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(401))
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    for args in [
        vec!["sync", "--since", SINCE, "--until", UNTIL],
        vec!["overview", "--since", SINCE, "--until", UNTIL],
    ] {
        let before = requests(&server).await.len();
        let r = env.run(&args).await;
        r.expect_code(3).assert_clean();
        let reqs = requests(&server).await;
        assert!(reqs.len() > before, "{}", r.stderr);
        let (core, search, graphql) = recorded_by_resource(&reqs[before..]);
        let line = format!(
            "API usage: {} requests (core {core}, search {search}, GraphQL {graphql} using",
            reqs.len() - before
        );
        assert!(r.stderr.contains(&line), "{}", r.stderr);
        assert!(r.stderr.contains("; sync failed"), "{}", r.stderr);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_summary_shows_an_exhausted_limit() {
    let server = serve(&World::base()).await;
    let reset = jiff::Timestamp::now().as_second() + 3600;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-limit", "30")
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-resource", "search")
                .insert_header("x-ratelimit-reset", reset.to_string().as_str())
                .set_body_json(serde_json::json!({
                    "message": "API rate limit exceeded for user ID 1.",
                })),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    let env = Env::new(&server);
    let r = env.sync(&[]).await;
    r.expect_code(4).assert_clean();
    let report = r.json();
    let search: Vec<&Value> = report["rate_limits"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["resource"] == "search")
        .collect();
    assert_eq!(search.len(), 1, "{report}");
    assert_eq!(search[0]["remaining"], 0);
    assert_eq!(search[0]["limit"], 30);
    assert!(r.stderr.contains("search 0/30"), "{}", r.stderr);
    assert!(r.stderr.contains("; sync partial"), "{}", r.stderr);
}
