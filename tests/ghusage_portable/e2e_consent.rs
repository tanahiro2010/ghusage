//! Consent before the first GitHub API request: without it nothing is sent,
//! explicit permissions allow one run, and a stored consent is reused for
//! its API host, credential source and account only.

use std::process::Command;

use crate::support::*;
use serde_json::{Value, json};

const PR_URL: &str = "https://github.com/acme/widget/pull/10";

/// A command with the test environment but without `GHUSAGE_ALLOW_SYNC`.
fn without_permission(env: &Env, args: &[&str]) -> Command {
    let mut c = env.command(args);
    c.env_remove("GHUSAGE_ALLOW_SYNC");
    c
}

async fn run_without_permission(env: &Env, args: &[&str]) -> Run {
    env.run_command(without_permission(env, args)).await
}

fn write_consent(env: &Env, source: &str, account: Option<(&str, &str)>) {
    let account = account.map(|(login, id)| json!({ "login": login, "id": id }));
    let file = json!({
        "format": 1,
        "entries": [{
            "api_base": env.api_url.trim_end_matches('/'),
            "source": source,
            "policy_version": 1,
            "consented_at": "2024-01-01T00:00:00Z",
            "account": account,
        }],
    });
    std::fs::write(
        env.data_dir().join("consent.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();
}

fn stored_consent(env: &Env) -> Value {
    match std::fs::read(env.data_dir().join("consent.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Err(_) => json!({ "entries": [] }),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_consent_no_command_contacts_github() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    for args in [
        &["overview", "--since", SINCE, "--until", UNTIL][..],
        &["daily", "--since", SINCE, "--until", UNTIL],
        &["sync", "--since", SINCE, "--until", UNTIL],
        &["pr", PR_URL],
        &["commit", "acme/widget@0123456"],
        &["auth", "status"],
        &["tui"],
    ] {
        let r = run_without_permission(&env, args).await;
        r.expect_code(7).assert_clean();
        assert!(
            r.stderr.contains("GitHub was not contacted"),
            "{args:?}: {}",
            r.stderr
        );
        assert!(r.stderr.contains("--yes"), "{args:?}: {}", r.stderr);
        assert!(r.stderr.contains("GHUSAGE_ALLOW_SYNC=1"), "{args:?}");
    }
    let doctor = run_without_permission(&env, &["doctor", "--format", "json"]).await;
    doctor.expect_code(0).assert_clean();
    assert!(doctor.stdout.contains("GitHub was not contacted"));
    assert!(requests(&server).await.is_empty());
    assert_eq!(stored_consent(&env)["entries"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_permissions_allow_one_run_without_storing_consent() {
    for (flag, var) in [
        (Some("--yes"), None),
        (None, Some(("GHUSAGE_ALLOW_SYNC", "1"))),
        (None, Some(("CI", "true"))),
    ] {
        let server = serve(&World::base()).await;
        let env = Env::new(&server);
        let mut args = vec!["sync", "--since", SINCE, "--until", UNTIL];
        args.extend(flag);
        let mut c = without_permission(&env, &args);
        if let Some((k, v)) = var {
            c.env(k, v);
        }
        env.run_command(c).await.expect_code(0).assert_clean();
        let sent = requests(&server).await.len();
        assert!(sent > 0, "{flag:?} {var:?}");
        assert_eq!(
            stored_consent(&env)["entries"],
            json!([]),
            "{flag:?} {var:?}"
        );

        // The next run without permission shows the cache and sends nothing.
        let r = run_without_permission(
            &env,
            &[
                "overview",
                "--since",
                SINCE,
                "--until",
                UNTIL,
                "--max-age",
                "0",
                "--format",
                "json",
            ],
        )
        .await;
        r.expect_code(0).assert_clean();
        assert_eq!(r.json()["account"]["login"], ME, "{}", r.stdout);
        assert!(r.stderr.contains("showing cached data"), "{}", r.stderr);
        assert_eq!(requests(&server).await.len(), sent, "{flag:?} {var:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_consent_is_reused_and_records_the_account() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    write_consent(&env, "GH_TOKEN", None);
    run_without_permission(&env, &["sync", "--since", SINCE, "--until", UNTIL])
        .await
        .expect_code(0)
        .assert_clean();
    assert!(!requests(&server).await.is_empty());
    let entry = &stored_consent(&env)["entries"][0];
    assert_eq!(entry["account"], json!({ "login": ME, "id": ME_ID }));
    assert_eq!(entry["consented_at"], "2024-01-01T00:00:00Z");

    let status = run_without_permission(&env, &["consent", "--format", "json"]).await;
    status.expect_code(0).assert_clean();
    let status = status.json();
    assert_eq!(status["current"]["source"], "GH_TOKEN");
    assert_eq!(status["current"]["consented"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn consent_for_another_source_does_not_apply() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    write_consent(&env, "GITHUB_TOKEN", None);
    run_without_permission(&env, &["sync", "--since", SINCE, "--until", UNTIL])
        .await
        .expect_code(7);
    assert!(requests(&server).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn another_account_stops_before_syncing() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    write_consent(&env, "GH_TOKEN", Some(("someone", "U_someone")));
    let r = run_without_permission(&env, &["sync", "--since", SINCE, "--until", UNTIL]).await;
    r.expect_code(7).assert_clean();
    assert!(r.stderr.contains("given for someone"), "{}", r.stderr);
    let reqs = requests(&server).await;
    assert!(!reqs.is_empty());
    assert!(
        reqs.iter().all(|r| r.url.path() == "/user"),
        "{:?}",
        reqs.iter()
            .map(|r| r.url.path().to_string())
            .collect::<Vec<_>>()
    );
    let entry = &stored_consent(&env)["entries"][0];
    assert_eq!(entry["account"]["login"], "someone");
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_consent_makes_the_next_run_ask() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    write_consent(&env, "GH_TOKEN", None);
    let r = run_without_permission(&env, &["consent", "revoke"]).await;
    r.expect_code(0).assert_clean();
    assert!(r.stdout.contains("Consent revoked"), "{}", r.stdout);
    run_without_permission(&env, &["sync", "--since", SINCE, "--until", UNTIL])
        .await
        .expect_code(7);
    assert!(requests(&server).await.is_empty());

    write_consent(&env, "GITHUB_TOKEN", None);
    let r = run_without_permission(&env, &["consent", "revoke", "--all"]).await;
    r.expect_code(0).assert_clean();
    assert!(r.stdout.contains("Revoked 1"), "{}", r.stdout);
    assert_eq!(stored_consent(&env)["entries"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_wins_over_permission() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.run(&["daily", "--offline", "--yes"])
        .await
        .expect_code(1);
    env.run(&["sync", "--offline", "--yes"])
        .await
        .expect_code(2);
    assert!(requests(&server).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_check_the_account_of_a_stored_consent() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    let report = [
        "overview",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--max-age",
        "0",
        "--format",
        "json",
    ];
    write_consent(&env, "GH_TOKEN", Some((ME, ME_ID)));
    let r = run_without_permission(&env, &report).await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.json()["account"]["login"], ME);
    assert!(!r.stderr.contains("not contacted"), "{}", r.stderr);
    assert!(
        requests(&server)
            .await
            .iter()
            .any(|r| r.url.path() != "/user")
    );

    // The cache stays readable, but nothing more is sent for another account.
    write_consent(&env, "GH_TOKEN", Some(("someone", "U_someone")));
    let before = requests(&server).await.len();
    let r = run_without_permission(&env, &report).await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.json()["account"]["login"], ME);
    assert!(r.stderr.contains("given for someone"), "{}", r.stderr);
    assert!(r.stderr.contains("with one request"), "{}", r.stderr);
    assert!(r.stderr.contains("showing cached data"), "{}", r.stderr);
    assert!(!r.stderr.contains("not contacted"), "{}", r.stderr);
    assert_eq!(r.stderr.matches("note:").count(), 1, "{}", r.stderr);
    let after = requests(&server).await;
    assert!(after[before..].iter().all(|r| r.url.path() == "/user"));

    let uncached = "https://github.com/acme/widget/pull/999";
    let r = run_without_permission(&env, &["pr", uncached]).await;
    r.expect_code(7).assert_clean();
    assert!(r.stderr.contains("with one request"), "{}", r.stderr);
    assert!(r.stderr.contains("is not cached"), "{}", r.stderr);
    assert!(!r.stderr.contains("not contacted"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_without_consent_prints_one_note() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.run(&["sync", "--since", SINCE, "--until", "2024-03-06"])
        .await
        .expect_code(0)
        .assert_clean();
    let before = requests(&server).await.len();

    // The cache covers only part of the period.
    let report = [
        "daily",
        "--since",
        SINCE,
        "--until",
        UNTIL,
        "--max-age",
        "0",
    ];
    let r = run_without_permission(&env, &report).await;
    r.expect_code(0).assert_clean();
    assert_eq!(r.stderr.matches("note:").count(), 1, "{}", r.stderr);
    assert!(r.stderr.contains("showing cached data"), "{}", r.stderr);
    assert!(!r.stderr.contains("offline mode"), "{}", r.stderr);
    assert_eq!(requests(&server).await.len(), before);

    let mut offline = report.to_vec();
    offline.push("--offline");
    let r = run_without_permission(&env, &offline).await;
    r.expect_code(0).assert_clean();
    assert!(r.stderr.contains("offline mode"), "{}", r.stderr);
    assert!(!r.stderr.contains("consent"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_sanitizes_the_logins_of_an_account_change() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    write_consent(&env, "GH_TOKEN", Some(("some\u{1b}[2Jone", "U_someone")));
    let r = run_without_permission(&env, &["doctor", "--format", "json"]).await;
    let json = r.json();
    let messages: Vec<&str> = json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["message"].as_str())
        .collect();
    let mismatch = messages
        .iter()
        .find(|m| m.contains("given for"))
        .unwrap_or_else(|| panic!("{messages:?}"));
    assert!(!mismatch.contains('\u{1b}'), "{mismatch:?}");
    assert!(mismatch.contains("given for some"), "{mismatch:?}");
}

/// `gh` is never run with `--offline`, even to find the current credentials.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn consent_with_offline_does_not_run_gh() {
    use std::os::unix::fs::PermissionsExt;

    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    let bin = env.data_dir().join("fake-bin");
    let marker = env.data_dir().join("gh-ran");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        format!("#!/bin/sh\n: > '{}'\necho token\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_consent(&env, "gh", None);
    let with_gh = |args: &[&str]| {
        let mut c = without_permission(&env, args);
        c.env_remove("GH_TOKEN").env("PATH", &bin);
        c
    };

    let r = env
        .run_command(with_gh(&["consent", "--offline", "--format", "json"]))
        .await;
    r.expect_code(0).assert_clean();
    assert!(r.json()["current"].is_null(), "{}", r.stdout);
    assert_eq!(r.json()["entries"].as_array().unwrap().len(), 1);

    let r = env
        .run_command(with_gh(&["consent", "revoke", "--offline"]))
        .await;
    r.expect_code(2);
    assert!(r.stderr.contains("--all"), "{}", r.stderr);
    assert!(!marker.exists());

    env.run_command(with_gh(&["consent", "revoke", "--all", "--offline"]))
        .await
        .expect_code(0)
        .assert_clean();
    assert!(!marker.exists());
    assert_eq!(stored_consent(&env)["entries"], json!([]));

    // Without --offline, the current credentials come from gh as before.
    env.run_command(with_gh(&["consent"]))
        .await
        .expect_code(0)
        .assert_clean();
    assert!(marker.exists());
    assert!(requests(&server).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn tui_checks_the_account_before_the_screen_opens() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    env.run(&["sync", "--since", SINCE, "--until", UNTIL])
        .await
        .expect_code(0)
        .assert_clean();
    write_consent(&env, "GH_TOKEN", Some(("someone", "U_someone")));
    let before = requests(&server).await.len();

    // Without a terminal the screen cannot open, but the account check comes
    // first and is not answered, so nothing is synced.
    let r = run_without_permission(&env, &["tui", "--since", SINCE, "--until", UNTIL]).await;
    r.assert_clean();
    assert!(r.stderr.contains("given for someone"), "{}", r.stderr);
    assert!(r.stderr.contains("showing cached data"), "{}", r.stderr);
    let after = requests(&server).await;
    assert!(after.len() > before);
    assert!(after[before..].iter().all(|r| r.url.path() == "/user"));
    assert_eq!(
        stored_consent(&env)["entries"][0]["account"]["login"],
        "someone"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_account_that_cannot_be_recorded_stops_before_syncing() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    write_consent(&env, "GH_TOKEN", None);
    // A directory where the consent file is written first makes saving fail.
    let blocker = env.data_dir().join("consent.json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    std::fs::write(blocker.join("keep"), b"").unwrap();

    let r = run_without_permission(&env, &["sync", "--since", SINCE, "--until", UNTIL]).await;
    r.expect_code(7).assert_clean();
    assert!(r.stderr.contains("could not record"), "{}", r.stderr);
    let reqs = requests(&server).await;
    assert!(reqs.iter().all(|r| r.url.path() == "/user"));
    assert!(stored_consent(&env)["entries"][0]["account"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_without_a_terminal_does_not_accept_another_account() {
    let server = serve(&World::base()).await;
    let env = Env::new(&server);
    write_consent(&env, "GH_TOKEN", Some(("someone", "U_someone")));
    let r = run_without_permission(&env, &["doctor"]).await;
    r.expect_code(1).assert_clean();
    assert!(r.stdout.contains("FAIL"), "{}", r.stdout);
    assert!(r.stdout.contains("given for someone"), "{}", r.stdout);
    let reqs = requests(&server).await;
    assert!(!reqs.is_empty());
    assert!(reqs.iter().all(|r| r.url.path() == "/user"));
    assert_eq!(
        stored_consent(&env)["entries"][0]["account"]["login"],
        "someone"
    );
}
