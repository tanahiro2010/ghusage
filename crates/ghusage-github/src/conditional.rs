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
//! Searches are never stored (GitHub does not support them).
//!
//! Stored responses are kept per credential (a fingerprint of the token,
//! never the token itself) and `Accept` header, so they are never shared
//! between tokens or accounts.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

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
    /// The full request URL, query included.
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

/// Validators to send with a request, and the body they stand for.
pub(crate) struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub body: Vec<u8>,
}

/// The stored responses in use by a client. Disabled (nothing is sent
/// conditionally or stored) until responses are loaded.
#[derive(Default)]
pub(crate) struct ResponseStore {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    enabled: bool,
    entries: HashMap<String, StoredResponse>,
    stored: HashMap<String, StoredResponse>,
    reused: HashSet<String>,
    removed: HashSet<String>,
}

impl ResponseStore {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts using `entries` and storing new responses. Replaces anything
    /// loaded before; changes not taken yet are dropped.
    pub(crate) fn load(&self, entries: Vec<StoredResponse>) {
        let mut s = self.state();
        *s = State {
            enabled: true,
            entries: entries.into_iter().map(|e| (e.url.clone(), e)).collect(),
            ..State::default()
        };
    }

    /// Takes the changes made since the responses were loaded.
    pub(crate) fn take_changes(&self) -> ResponseChanges {
        let mut changes = {
            let mut s = self.state();
            ResponseChanges {
                stored: s.stored.drain().map(|(_, v)| v).collect(),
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
    /// A damaged one is dropped and the request goes out without validators.
    pub(crate) fn validators(&self, url: &Url) -> Option<Validators> {
        let mut s = self.state();
        if !s.enabled {
            return None;
        }
        let key = url.as_str();
        let entry = s.entries.get(key)?;
        if entry.intact() {
            return Some(Validators {
                etag: entry.etag.clone(),
                last_modified: entry.last_modified.clone(),
                body: entry.body.clone(),
            });
        }
        s.entries.remove(key);
        s.removed.insert(key.to_string());
        None
    }

    /// Records that the stored response for `url` was reused.
    pub(crate) fn reused(&self, url: &Url) {
        let mut s = self.state();
        if s.enabled {
            s.reused.insert(url.as_str().to_string());
        }
    }

    /// Records a 2xx answer for `url`: stores it when it can be reused
    /// later, otherwise stops using what was stored for the URL.
    pub(crate) fn answered(&self, url: &Url, headers: &HeaderMap, body: &[u8], value: &Value) {
        let mut s = self.state();
        if !s.enabled {
            return;
        }
        let key = url.as_str().to_string();
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .filter(|v| !v.is_empty())
        };
        let (etag, last_modified) = (header("etag"), header("last-modified"));
        let complete = headers.get("link").is_none()
            && value
                .as_array()
                .is_none_or(|items| items.len() < per_page(url));
        s.reused.remove(&key);
        if complete && (etag.is_some() || last_modified.is_some()) {
            let entry = StoredResponse {
                url: key.clone(),
                etag,
                last_modified,
                body: body.to_vec(),
                body_sha256: sha256_hex(body),
            };
            s.removed.remove(&key);
            s.entries.insert(key.clone(), entry.clone());
            s.stored.insert(key, entry);
        } else {
            s.stored.remove(&key);
            if s.entries.remove(&key).is_some() {
                s.removed.insert(key);
            }
        }
    }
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
        store.answered(&u, &tagged(), b"{}", &serde_json::json!({}));
        assert!(store.validators(&u).is_none());
        assert!(store.take_changes().is_empty());
    }

    #[test]
    fn complete_answers_are_stored_and_reused() {
        let store = ResponseStore::default();
        store.load(Vec::new());
        let u = url("https://api.github.com/repos/o/r/commits?per_page=100");
        let body = br#"[{"sha":"a"}]"#;
        store.answered(&u, &tagged(), body, &serde_json::from_slice(body).unwrap());
        let v = store.validators(&u).unwrap();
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
            store.answered(&u, &headers, body, &serde_json::from_slice(body).unwrap());
            assert!(store.validators(&u).is_none());
            let changes = store.take_changes();
            assert_eq!(changes.stored, Vec::new());
            assert_eq!(changes.removed, vec![u.to_string()]);
        }
        // Without `per_page`, a page holds 30 items.
        assert_eq!(per_page(&url("https://api.github.com/user/repos")), 30);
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
        assert!(store.validators(&u).is_none());
        assert_eq!(store.take_changes().removed, vec![u.to_string()]);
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
}
