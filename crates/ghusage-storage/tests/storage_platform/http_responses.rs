//! REST responses kept to be reused through conditional requests.

use ghusage_storage::{HttpResponseChanges, Store, StoredHttpResponse};
use jiff::{SignedDuration, Timestamp};

const ACCEPT: &str = "application/vnd.github+json";

fn now() -> Timestamp {
    "2026-03-10T12:00:00Z".parse().unwrap()
}

const fn days(n: i64) -> SignedDuration {
    SignedDuration::from_hours(24 * n)
}

fn response(url: &str, body: &[u8]) -> StoredHttpResponse {
    StoredHttpResponse {
        url: url.into(),
        etag: Some(format!("W/\"{url}\"")),
        last_modified: None,
        body: body.to_vec(),
        body_sha256: "unchecked".into(),
    }
}

fn store(s: &mut Store, credential: &str, responses: Vec<StoredHttpResponse>, at: Timestamp) {
    let changes = HttpResponseChanges {
        stored: responses,
        ..HttpResponseChanges::default()
    };
    s.save_http_responses(credential, ACCEPT, &changes, at)
        .unwrap();
}

fn urls(s: &Store, credential: &str) -> Vec<String> {
    let mut urls: Vec<String> = s
        .http_responses(credential, ACCEPT)
        .unwrap()
        .into_iter()
        .map(|r| r.url)
        .collect();
    urls.sort();
    urls
}

#[test]
fn stored_responses_read_back_per_credential_and_accept_header() {
    let mut s = Store::open_in_memory().unwrap();
    let a = response("https://api.github.com/user", br#"{"login":"me"}"#);
    store(&mut s, "token:a", vec![a.clone()], now());
    assert_eq!(s.http_responses("token:a", ACCEPT).unwrap(), vec![a]);
    assert_eq!(s.http_responses("token:b", ACCEPT).unwrap(), Vec::new());
    assert_eq!(
        s.http_responses("token:a", "text/plain").unwrap(),
        Vec::new()
    );
}

#[test]
fn one_stored_response_reads_back_by_url() {
    let mut s = Store::open_in_memory().unwrap();
    let user = response("https://api.github.com/user", br#"{"login":"me"}"#);
    let repos = response("https://api.github.com/user/repos", b"[]");
    store(&mut s, "token:a", vec![user.clone(), repos], now());
    let read = |credential: &str, accept: &str, url: &str| {
        s.http_response(credential, accept, url).unwrap()
    };
    assert_eq!(read("token:a", ACCEPT, &user.url), Some(user.clone()));
    assert_eq!(read("token:b", ACCEPT, &user.url), None);
    assert_eq!(read("token:a", "text/plain", &user.url), None);
    assert_eq!(read("token:a", ACCEPT, "https://api.github.com/x"), None);
}

#[test]
fn a_new_answer_replaces_the_stored_one_and_removed_ones_are_deleted() {
    let mut s = Store::open_in_memory().unwrap();
    let user = "https://api.github.com/user";
    let repos = "https://api.github.com/user/repos";
    store(
        &mut s,
        "token:a",
        vec![response(user, b"{}"), response(repos, b"[]")],
        now(),
    );
    let newer = StoredHttpResponse {
        etag: Some("W/\"newer\"".into()),
        ..response(user, br#"{"login":"me"}"#)
    };
    let changes = HttpResponseChanges {
        stored: vec![newer.clone()],
        removed: vec![repos.into()],
        ..HttpResponseChanges::default()
    };
    s.save_http_responses("token:a", ACCEPT, &changes, now())
        .unwrap();
    assert_eq!(s.http_responses("token:a", ACCEPT).unwrap(), vec![newer]);
}

#[test]
fn responses_not_reused_for_seven_days_are_deleted() {
    let mut s = Store::open_in_memory().unwrap();
    let kept = "https://api.github.com/user";
    let dropped = "https://api.github.com/user/repos";
    let other = "https://api.github.com/repos/o/r";
    store(
        &mut s,
        "token:a",
        vec![response(kept, b"{}"), response(dropped, b"[]")],
        now(),
    );
    store(&mut s, "token:b", vec![response(other, b"{}")], now());
    // Six days later only `kept` is reused.
    let changes = HttpResponseChanges {
        reused: vec![kept.into()],
        ..HttpResponseChanges::default()
    };
    s.save_http_responses("token:a", ACCEPT, &changes, now() + days(6))
        .unwrap();
    assert_eq!(urls(&s, "token:a"), vec![kept, dropped]);
    // A day and a second after that, the others (of any credential) are
    // seven days old and go.
    let later = now() + days(7) + SignedDuration::from_secs(1);
    s.save_http_responses("token:a", ACCEPT, &HttpResponseChanges::default(), later)
        .unwrap();
    assert_eq!(urls(&s, "token:a"), vec![kept]);
    assert_eq!(urls(&s, "token:b"), Vec::<String>::new());
}

#[test]
fn the_least_recently_used_responses_go_first_over_32_mib() {
    let mut s = Store::open_in_memory().unwrap();
    let mib = 1024 * 1024;
    let big = vec![b' '; 12 * mib];
    let url = |n: u32| format!("https://api.github.com/repos/o/r{n}/commits");
    for n in 0..3 {
        store(
            &mut s,
            "token:a",
            vec![response(&url(n), &big)],
            now() + SignedDuration::from_secs(i64::from(n)),
        );
    }
    // 36 MiB: the oldest goes.
    assert_eq!(urls(&s, "token:a"), vec![url(1), url(2)]);
    // Reusing r1 makes r2 the least recently used one.
    let changes = HttpResponseChanges {
        reused: vec![url(1)],
        ..HttpResponseChanges::default()
    };
    s.save_http_responses("token:a", ACCEPT, &changes, now() + days(1))
        .unwrap();
    store(
        &mut s,
        "token:a",
        vec![response(&url(3), &big)],
        now() + days(1),
    );
    assert_eq!(urls(&s, "token:a"), vec![url(1), url(3)]);
}

#[test]
fn clearing_the_cache_deletes_stored_responses() {
    let mut s = Store::open_in_memory().unwrap();
    store(
        &mut s,
        "token:a",
        vec![response("https://api.github.com/user", b"{}")],
        now(),
    );
    s.clear().unwrap();
    assert_eq!(s.http_responses("token:a", ACCEPT).unwrap(), Vec::new());
}
