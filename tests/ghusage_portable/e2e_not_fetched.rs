//! A result shown without fetching it from GitHub says so.

use crate::support::*;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NOTICE: &str = "Not fetched from GitHub!";

fn report_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["overview", "--since", SINCE, "--until", UNTIL];
    args.extend_from_slice(extra);
    args
}

fn assert_notice(run: &Run, reason: &str) {
    assert!(
        run.stdout
            .replace("\\!", "!")
            .contains(&format!("{NOTICE} ({reason}; last sync: 2")),
        "{}\n{}",
        run.stdout,
        run.stderr
    );
}

/// Accepts the token, and fails every other request.
async fn only_identifies_the_account() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(rest_user(ME, ME_ID, "User")))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn only_cached_reports_say_that_nothing_was_fetched() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);

    // A report that synced, in every format.
    let synced = env.run(&report_args(&["--format", "json"])).await;
    synced.expect_code(0);
    assert!(synced.json()["not_fetched_from_github"].is_null());
    for format in ["table", "markdown"] {
        let fresh = Env::new(&server);
        let r = fresh.run(&report_args(&["--format", format])).await;
        r.expect_code(0);
        assert!(!r.stdout.contains(NOTICE), "{}", r.stdout);
    }

    let offline = report_args(&["--offline"]);
    assert_notice(&env.run(&offline).await, "--offline");
    let markdown = env
        .run(&report_args(&["--offline", "--format", "markdown"]))
        .await;
    assert_notice(&markdown, "--offline");
    let json = env
        .run(&report_args(&["--offline", "--format", "json"]))
        .await
        .json();
    assert_eq!(json["not_fetched_from_github"]["reason"], "offline");
    assert_eq!(
        json["not_fetched_from_github"]["last_synced_at"],
        json["synced_at"]
    );
    let csv = env
        .run(&report_args(&["--offline", "--format", "csv"]))
        .await;
    assert!(csv.stdout.starts_with("period,"), "{}", csv.stdout);
    assert!(!csv.stdout.contains(NOTICE), "{}", csv.stdout);

    let r = env.run(&report_args(&["--max-age", "0"])).await;
    assert_notice(&r, "period already synced");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_within_max_age_says_so() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.run(&["sync", "--since", "7d"]).await.expect_code(0);
    let r = env.run(&["overview", "--since", "7d"]).await;
    assert_notice(&r, "synced within --max-age");
    assert!(r.stderr.contains("showing data synced"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn withheld_and_failed_syncs_say_why() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.run(&["sync", "--since", SINCE, "--until", "2024-03-06"])
        .await
        .expect_code(0);

    // No consent, and consent for another account.
    let report = report_args(&["--max-age", "0"]);
    let mut c = env.command(&report);
    c.env_remove("GHUSAGE_ALLOW_SYNC");
    assert_notice(
        &env.run_command(c).await,
        "no consent to use the GitHub API",
    );
    write_consent(&env, "GH_TOKEN", Some(("someone", "U_someone")));
    let mut c = env.command(&report);
    c.env_remove("GHUSAGE_ALLOW_SYNC");
    assert_notice(
        &env.run_command(c).await,
        "the changed GitHub account was not allowed",
    );

    // A large sync that was not allowed.
    write_consent(&env, "GH_TOKEN", Some((ME, ME_ID)));
    let mut c = env.command(&["overview", "--since", "2023-10-01", "--until", UNTIL]);
    c.env_remove("GHUSAGE_ALLOW_SYNC");
    assert_notice(&env.run_command(c).await, "large sync not allowed");

    // GitHub cannot be reached.
    let mut c = env.command(&report);
    c.env("GHUSAGE_API_URL", "http://127.0.0.1:1");
    assert_notice(&env.run_command(c).await, "GitHub is not reachable");

    // Every part of the sync fails; the last sync stays the earlier one.
    let synced_at = env
        .run(&report_args(&["--offline", "--format", "json"]))
        .await
        .json()["synced_at"]
        .clone();
    let failing = only_identifies_the_account().await;
    let mut args = report.clone();
    args.extend(["--format", "json"]);
    let mut c = env.command(&args);
    c.env("GHUSAGE_API_URL", failing.uri());
    let json = env.run_command(c).await.json();
    assert_eq!(json["not_fetched_from_github"]["reason"], "sync_failed");
    assert_eq!(json["not_fetched_from_github"]["last_synced_at"], synced_at);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_shown_from_the_cache_says_so() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    let url = "https://github.com/me/dotfiles/pull/3";

    let fetched = env.run(&["pr", url]).await;
    fetched.expect_code(0);
    assert!(!fetched.stdout.contains(NOTICE), "{}", fetched.stdout);

    assert_notice(&env.run(&["pr", url, "--offline"]).await, "--offline");

    let failing = only_identifies_the_account().await;
    let mut c = env.command(&["pr", url]);
    c.env("GHUSAGE_API_URL", failing.uri());
    assert_notice(&env.run_command(c).await, "sync failed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sync_that_saved_data_before_every_phase_failed_does_not_say_so() {
    let server = serve(&World::base()).await;
    for search in ["/search/issues", "/search/commits"] {
        Mock::given(method("GET"))
            .and(path(search))
            .respond_with(ResponseTemplate::new(422))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    let env = Env::new(&server);

    let json = env.run(&report_args(&["--format", "json"])).await.json();
    assert!(json["metrics"]["commits"].as_u64() > Some(0), "{json}");
    assert!(json["not_fetched_from_github"].is_null(), "{json}");
    assert!(!json["synced_at"].is_null(), "{json}");
}
