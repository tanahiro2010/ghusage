//! Conditional REST requests: reusing responses that did not change.
//!
//! A `GET` answered with an `ETag` or `Last-Modified` header can be stored
//! with its body. The next request for the same URL sends the validator back
//! (`If-None-Match` / `If-Modified-Since`); a `304 Not Modified` answer then
//! means the stored body is still what GitHub would return, and it is used
//! as if it had been returned. A 304 does not count against the primary
//! rate limit.
//!
//! Only answers that are complete on their own are stored: a page that links
//! to other pages (`Link` header) or that holds as many items as a page can
//! hold may be followed by pages a 304 would not tell about (a 304 carries
//! no `Link` header), so such answers are never asked conditionally.
//! The exception is the first page of a listing whose caller pages through
//! it itself: it is stored when it is full and links onward, so a reused
//! full first page always means a second page to fetch. Such a page is kept
//! under a key of its own ([`first_page_key`]): older versions sharing the
//! cache would reuse it under the URL and stop after it.
//! Searches are never stored (GitHub does not support them).
//!
//! Stored responses are kept per credential (a fingerprint of the token,
//! never the token itself) and `Accept` header, so they are never shared
//! between tokens or accounts.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use reqwest::Url;
use reqwest::header::HeaderMap;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The `Accept` header every request is sent with.
pub(crate) const ACCEPT: &str = "application/vnd.github+json";

/// Items per page GitHub uses when a request does not say.
const DEFAULT_PER_PAGE: usize = 30;

/// A stored REST response with its validators.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredResponse {
    /// The full request URL, query included; for a linked first page, the
    /// key of [`first_page_key`].
    pub url: String,
    /// The `ETag` GitHub sent with the body.
    pub etag: Option<String>,
    /// The `Last-Modified` GitHub sent with the body.
    pub last_modified: Option<String>,
    /// The response body.
    pub body: Vec<u8>,
    /// SHA-256 of `body`, in lowercase hex, to detect a damaged body.
    pub body_sha256: String,
}

impl std::fmt::Debug for StoredResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The URL and body can name private repositories.
        f.debug_struct("StoredResponse")
            .field("bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

impl StoredResponse {
    fn intact(&self) -> bool {
        (self.etag.is_some() || self.last_modified.is_some())
            && sha256_hex(&self.body) == self.body_sha256
    }
}

/// Which stored responses a set of responses belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseScope {
    /// Fingerprint of the credentials (`anonymous` without a token).
    pub credential: String,
    /// The `Accept` header the responses were requested with.
    pub accept: String,
}

/// What changed in the stored responses since they were loaded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponseChanges {
    /// Responses to store, replacing any stored for the same URL.
    pub stored: Vec<StoredResponse>,
    /// URLs whose stored response was reused (answered with 304).
    pub reused: Vec<String>,
    /// URLs whose stored response must no longer be used.
    pub removed: Vec<String>,
}

impl ResponseChanges {
    /// Whether nothing changed.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.stored.is_empty() && self.reused.is_empty() && self.removed.is_empty()
    }
}

/// Validators to send with a request, and the body they stand for: the
/// stored response itself, shared rather than copied.
pub(crate) type Validators = Arc<StoredResponse>;

/// The stored responses in use by a client. Disabled (nothing is sent
/// conditionally or stored) until responses are loaded.
#[derive(Default)]
pub(crate) struct ResponseStore {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    enabled: bool,
    /// The only URL handled, until every stored response is loaded.
    only: Option<String>,
    /// Responses in use. A response answered in this run is shared with
    /// `stored`, so its body is held once.
    entries: HashMap<String, Arc<StoredResponse>>,
    stored: HashMap<String, Arc<StoredResponse>>,
    reused: HashSet<String>,
    removed: HashSet<String>,
}

impl ResponseStore {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts using `entry` (the response stored for `url`, if any) and
    /// storing a new response, for `url` only. Replaces anything loaded
    /// before; changes not taken yet are dropped.
    pub(crate) fn load_only(&self, url: &Url, entry: Option<StoredResponse>) {
        let mut s = self.state();
        *s = State {
            enabled: true,
            only: Some(url.as_str().to_string()),
            entries: entry
                .into_iter()
                .filter(|e| e.url == url.as_str())
                .map(|e| (e.url.clone(), Arc::new(e)))
                .collect(),
            ..State::default()
        };
    }

    /// Starts using `entries` and storing new responses, for every URL.
    /// Adds to what was loaded before: a URL already answered or loaded
    /// keeps what it has, and changes not taken yet are kept.
    pub(crate) fn load(&self, entries: Vec<StoredResponse>) {
        let mut s = self.state();
        s.enabled = true;
        s.only = None;
        for entry in entries {
            if s.entries.contains_key(&entry.url) || s.removed.contains(&entry.url) {
                continue;
            }
            s.entries.insert(entry.url.clone(), Arc::new(entry));
        }
    }

    /// Whether `url` is sent conditionally and its answer stored.
    fn handles(s: &State, url: &str) -> bool {
        s.enabled && s.only.as_deref().is_none_or(|only| only == url)
    }

    /// Takes the changes made since the responses were loaded.
    pub(crate) fn take_changes(&self) -> ResponseChanges {
        let mut changes = {
            let mut s = self.state();
            ResponseChanges {
                stored: s
                    .stored
                    .drain()
                    .map(|(_, v)| Arc::unwrap_or_clone(v))
                    .collect(),
                reused: s.reused.drain().collect(),
                removed: s.removed.drain().collect(),
            }
        };
        changes.stored.sort_by(|a, b| a.url.cmp(&b.url));
        changes.reused.sort();
        changes.removed.sort();
        changes
    }

    /// The validators to send for `url`, when a stored response is usable.
    /// A damaged one is dropped. With `first_page`, a linked first page
    /// stored for the URL is preferred.
    pub(crate) fn validators(&self, url: &Url, first_page: bool) -> Option<Validators> {
        let mut s = self.state();
        if !Self::handles(&s, url.as_str()) {
            return None;
        }
        let linked = first_page.then(|| first_page_key(url));
        for key in linked.into_iter().chain([url.as_str().to_string()]) {
            let Some(entry) = s.entries.get(&key) else {
                continue;
            };
            if entry.intact() {
                return Some(Arc::clone(entry));
            }
            s.entries.remove(&key);
            s.removed.insert(key);
        }
        None
    }

    /// Records that `response`, sent as validators for `url`, was reused.
    pub(crate) fn reused(&self, url: &Url, response: &StoredResponse) {
        let mut s = self.state();
        if Self::handles(&s, url.as_str()) {
            s.reused.insert(response.url.clone());
        }
    }

    /// Records a 2xx answer for `url`: stores it when it can be reused
    /// later, otherwise stops using what was stored for the URL. With
    /// `first_page`, a full page that links onward can be reused as well.
    pub(crate) fn answered(
        &self,
        url: &Url,
        headers: &HeaderMap,
        body: &[u8],
        value: &Value,
        first_page: bool,
    ) {
        let mut s = self.state();
        if !Self::handles(&s, url.as_str()) {
            return;
        }
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .filter(|v| !v.is_empty())
        };
        let (etag, last_modified) = (header("etag"), header("last-modified"));
        let linked = headers.get("link").is_some();
        let full = is_full_page(url, value);
        let linked_first_page = first_page && linked && full;
        let reusable = (!linked && !full) || linked_first_page;
        let mut key = url.as_str().to_string();
        let mut other = first_page_key(url);
        if linked_first_page {
            std::mem::swap(&mut key, &mut other);
        }
        if first_page {
            s.forget(other);
        }
        s.reused.remove(&key);
        if reusable && (etag.is_some() || last_modified.is_some()) {
            let entry = Arc::new(StoredResponse {
                url: key.clone(),
                etag,
                last_modified,
                body: body.to_vec(),
                body_sha256: sha256_hex(body),
            });
            s.removed.remove(&key);
            s.entries.insert(key.clone(), Arc::clone(&entry));
            s.stored.insert(key, entry);
        } else {
            s.forget(key);
        }
    }
}

impl State {
    /// Stops using what is stored under `key`.
    fn forget(&mut self, key: String) {
        self.stored.remove(&key);
        self.reused.remove(&key);
        if self.entries.remove(&key).is_some() {
            self.removed.insert(key);
        }
    }
}

/// The key a linked first page of `url` is stored under. No request URL has
/// a fragment, so a lookup by URL never finds it.
fn first_page_key(url: &Url) -> String {
    format!("{url}#first-page")
}

/// Whether `value`, the answer to `url`, holds as many items as a page can.
pub(crate) fn is_full_page(url: &Url, value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.len() >= per_page(url))
}

/// Items a page of `url` can hold.
fn per_page(url: &Url) -> usize {
    url.query_pairs()
        .find(|(k, _)| k == "per_page")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(DEFAULT_PER_PAGE)
}

/// Lowercase hex SHA-256 of `data`.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(data)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The fingerprint stored responses are kept under: a hash of the token,
/// so the token itself is never stored, or `anonymous` without one.
pub(crate) fn credential_fingerprint(token: Option<&str>) -> String {
    token.map_or_else(
        || "anonymous".into(),
        |t| {
            let mut data = b"ghusage stored responses\n".to_vec();
            data.extend_from_slice(t.as_bytes());
            format!("token:{}", sha256_hex(&data))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn tagged() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("etag", HeaderValue::from_static("W/\"abc\""));
        h
    }

    #[test]
    fn nothing_is_stored_or_sent_until_responses_are_loaded() {
        let store = ResponseStore::default();
        let u = url("https://api.github.com/user");
        store.answered(&u, &tagged(), b"{}", &serde_json::json!({}), false);
        assert!(store.validators(&u, false).is_none());
        assert!(store.take_changes().is_empty());
    }

    #[test]
    fn complete_answers_are_stored_and_reused() {
        let store = ResponseStore::default();
        store.load(Vec::new());
        let u = url("https://api.github.com/repos/o/r/commits?per_page=100");
        let body = br#"[{"sha":"a"}]"#;
        store.answered(
            &u,
            &tagged(),
            body,
            &serde_json::from_slice(body).unwrap(),
            false,
        );
        let v = store.validators(&u, false).unwrap();
        assert_eq!(v.etag.as_deref(), Some("W/\"abc\""));
        assert_eq!(v.body, body);
        let changes = store.take_changes();
        assert_eq!(changes.stored.len(), 1);
        assert_eq!(changes.stored[0].body_sha256, sha256_hex(body));
    }

    #[test]
    fn paged_full_or_unvalidated_answers_are_not_stored_and_drop_older_ones() {
        let u = url("https://api.github.com/repos/o/r/commits?per_page=2");
        let full = br#"[{"sha":"a"},{"sha":"b"}]"#;
        let mut linked = tagged();
        linked.insert("link", HeaderValue::from_static("<x>; rel=\"next\""));
        let one = br#"[{"sha":"a"}]"#;
        for (headers, body) in [
            (tagged(), &full[..]),
            (linked, &one[..]),
            (HeaderMap::new(), &one[..]),
        ] {
            let store = ResponseStore::default();
            store.load(vec![StoredResponse {
                url: u.to_string(),
                etag: Some("W/\"old\"".into()),
                last_modified: None,
                body: b"[]".to_vec(),
                body_sha256: sha256_hex(b"[]"),
            }]);
            store.answered(
                &u,
                &headers,
                body,
                &serde_json::from_slice(body).unwrap(),
                false,
            );
            assert!(store.validators(&u, false).is_none());
            let changes = store.take_changes();
            assert_eq!(changes.stored, Vec::new());
            assert_eq!(changes.removed, vec![u.to_string()]);
        }
        // Without `per_page`, a page holds 30 items.
        assert_eq!(per_page(&url("https://api.github.com/user/repos")), 30);
    }

    #[test]
    fn a_first_page_is_stored_when_full_and_linked_or_neither() {
        let u = url("https://api.github.com/user/repos?per_page=2");
        let full = br#"[{"id":1},{"id":2}]"#;
        let one = br#"[{"id":1}]"#;
        let mut linked = tagged();
        linked.insert("link", HeaderValue::from_static("<x>; rel=\"next\""));
        for (headers, body, kept) in [
            (linked.clone(), &full[..], true),
            (tagged(), &one[..], true),
            (linked, &one[..], false),
            (tagged(), &full[..], false),
        ] {
            let store = ResponseStore::default();
            store.load(Vec::new());
            store.answered(
                &u,
                &headers,
                body,
                &serde_json::from_slice(body).unwrap(),
                true,
            );
            assert_eq!(store.validators(&u, true).is_some(), kept);
        }
    }

    #[test]
    fn a_damaged_body_is_not_used_and_is_removed() {
        let u = url("https://api.github.com/user");
        let store = ResponseStore::default();
        store.load(vec![StoredResponse {
            url: u.to_string(),
            etag: Some("W/\"abc\"".into()),
            last_modified: None,
            body: b"{\"a\":".to_vec(),
            body_sha256: sha256_hex(b"{\"a\":1}"),
        }]);
        assert!(store.validators(&u, false).is_none());
        assert_eq!(store.take_changes().removed, vec![u.to_string()]);
    }

    fn stored(u: &Url, etag: &str, body: &[u8]) -> StoredResponse {
        StoredResponse {
            url: u.to_string(),
            etag: Some(etag.into()),
            last_modified: None,
            body: body.to_vec(),
            body_sha256: sha256_hex(body),
        }
    }

    #[test]
    fn loading_one_url_handles_only_that_url() {
        let user = url("https://api.github.com/user");
        let other = url("https://api.github.com/repos/o/r/commits/a");
        let store = ResponseStore::default();
        store.load_only(&user, Some(stored(&user, "W/\"u\"", b"{}")));
        assert!(store.validators(&user, false).is_some());
        store.answered(&other, &tagged(), b"{}", &serde_json::json!({}), false);
        assert!(store.validators(&other, false).is_none());
        store.reused(&user, &stored(&user, "W/\"u\"", b"{}"));
        let changes = store.take_changes();
        assert_eq!(changes.stored, Vec::new());
        assert_eq!(changes.reused, vec![user.to_string()]);
    }

    #[test]
    fn loading_everything_keeps_what_was_answered_before() {
        let user = url("https://api.github.com/user");
        let listing = url("https://api.github.com/user/repos?per_page=100");
        let gone = url("https://api.github.com/repos/o/r/commits?per_page=2");
        let other = url("https://api.github.com/repos/o/r/commits/a");
        let in_db = vec![
            stored(&user, "W/\"old\"", b"{\"login\":\"old\"}"),
            stored(&listing, "W/\"l\"", b"[]"),
            stored(&gone, "W/\"g\"", b"[]"),
            stored(&other, "W/\"o\"", b"{}"),
        ];

        // `GET /user` answered with a new body, then the rest loaded.
        let store = ResponseStore::default();
        store.load_only(&user, Some(in_db[0].clone()));
        let body = br#"{"login":"new"}"#;
        store.answered(
            &user,
            &tagged(),
            body,
            &serde_json::from_slice(body).unwrap(),
            false,
        );
        store.load(in_db.clone());
        assert_eq!(store.validators(&user, false).unwrap().body, body);
        assert_eq!(store.validators(&listing, false).unwrap().body, b"[]");
        let changes = store.take_changes();
        assert_eq!(changes.stored.len(), 1);
        assert_eq!(changes.stored[0].body, body);

        // `GET /user` answered with 304, then the rest loaded.
        let store = ResponseStore::default();
        store.load_only(&user, Some(in_db[0].clone()));
        assert!(store.validators(&user, false).is_some());
        store.reused(&user, &stored(&user, "W/\"u\"", b"{}"));
        store.load(in_db.clone());
        assert!(store.validators(&other, false).is_some());
        assert_eq!(store.take_changes().reused, vec![user.to_string()]);

        // A response no longer usable is not loaded again.
        let store = ResponseStore::default();
        store.load(in_db[..3].to_vec());
        let full = br#"[{"sha":"a"},{"sha":"b"}]"#;
        store.answered(
            &gone,
            &tagged(),
            full,
            &serde_json::from_slice(full).unwrap(),
            false,
        );
        store.load(in_db);
        assert!(store.validators(&gone, false).is_none());
        assert_eq!(store.take_changes().removed, vec![gone.to_string()]);
    }

    #[test]
    fn loading_one_url_drops_what_was_loaded_before() {
        let user = url("https://api.github.com/user");
        let other = url("https://api.github.com/repos/o/r/commits/a");
        let store = ResponseStore::default();
        store.load(vec![stored(&other, "W/\"o\"", b"{}")]);
        store.answered(&user, &tagged(), b"{}", &serde_json::json!({}), false);
        store.load_only(&user, None);
        assert!(store.validators(&user, false).is_none());
        assert!(store.take_changes().is_empty());
        store.load(Vec::new());
        assert!(store.validators(&other, false).is_none());
    }

    #[test]
    fn fingerprints_separate_tokens_and_never_contain_them() {
        let a = credential_fingerprint(Some("ghp_tokenA"));
        let b = credential_fingerprint(Some("ghp_tokenB"));
        assert_ne!(a, b);
        assert_eq!(a, credential_fingerprint(Some("ghp_tokenA")));
        assert!(!a.contains("tokenA"));
        assert_eq!(credential_fingerprint(None), "anonymous");
        assert_ne!(a, credential_fingerprint(None));
    }

    #[test]
    fn a_linked_first_page_is_invisible_to_a_lookup_by_url() {
        let u = url("https://api.github.com/user/repos?per_page=1");
        let mut linked = tagged();
        linked.insert("link", HeaderValue::from_static("<x>; rel=\"next\""));
        let body = br#"[{"id":1}]"#;
        let value = serde_json::from_slice(body).unwrap();
        let store = ResponseStore::default();
        store.load(Vec::new());
        store.answered(&u, &linked, body, &value, true);
        let saved = store.take_changes().stored;
        assert_eq!(saved.len(), 1);
        assert_ne!(saved[0].url, u.as_str());

        let later = ResponseStore::default();
        later.load(saved);
        // Older versions look up the URL alone.
        assert!(later.validators(&u, false).is_none());
        assert!(later.validators(&u, true).is_some());
    }
}
