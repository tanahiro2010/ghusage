//! HTTP transport: authentication headers, concurrency limit, timeouts,
//! retries with backoff, rate-limit handling, response size limit and
//! REST `Link` pagination.
//!
//! Error values produced here never contain request headers or the token.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH,
    USER_AGENT,
};
use reqwest::{Method, Url};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::activity::{self, Activity};
use crate::conditional::{self, ResponseStore, Validators};
use crate::{ApiError, ApiStats, ClientConfig, Credentials, Secret};

/// Longest backoff between attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Upper bound on followed REST pages, as a guard against link loops.
const MAX_PAGES: usize = 10_000;

/// A successful (2xx) response, or a 304 to a conditional request.
#[derive(Debug)]
pub(crate) struct RawResponse {
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    /// `304 Not Modified`: the stored body is still current.
    pub not_modified: bool,
}

/// A GraphQL response: `data` may be present together with `errors`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct GraphqlResponse {
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub errors: Vec<GraphqlError>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct GraphqlError {
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub path: Vec<Value>,
}

impl GraphqlError {
    /// Whether this error reports a rate limit (see [`is_rate_limit_error`]).
    pub(crate) fn is_rate_limit(&self) -> bool {
        is_rate_limit_error(self.kind.as_deref(), self.code.as_deref())
    }

    pub(crate) fn message(&self) -> String {
        truncate(self.message.as_deref().unwrap_or("unknown error"), 300)
    }

    /// Path elements that are field names (array indices dropped).
    pub(crate) fn field_path(&self) -> Vec<&str> {
        self.path.iter().filter_map(|p| p.as_str()).collect()
    }
}

/// Outcome of one attempt that produced an HTTP response.
struct Attempted {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

enum AttemptError {
    Timeout,
    Network(String),
    TooLarge,
}

enum Decision {
    Done(RawResponse),
    Retry {
        delay: Duration,
        error: ApiError,
        /// Set when the wait is for a rate limit.
        rate_limit: Option<RateLimitWait>,
    },
    Fail(ApiError),
}

/// Why a request waits for a rate limit.
struct RateLimitWait {
    /// `primary`, `secondary`, `retry-after` or `too-many-requests`, for
    /// the debug log.
    kind: &'static str,
    /// The response names the search rate limit (`x-ratelimit-resource:
    /// search`).
    search: bool,
    /// Only built when debug logging is enabled.
    detail: Option<RateLimitDetail>,
}

/// Rate-limit headers and the error message of a limited response, made
/// safe to print: control characters removed and lengths bounded. Never
/// holds request headers.
#[derive(Default)]
struct RateLimitDetail {
    remaining: Option<String>,
    reset: Option<String>,
    resource: Option<String>,
    used: Option<String>,
    retry_after: Option<String>,
    message: Option<String>,
}

impl RateLimitDetail {
    fn new(headers: &HeaderMap, message: Option<&str>) -> Self {
        let header = |name: &str| header_str(headers, name).map(|v| log_safe(v, 40));
        Self {
            remaining: header("x-ratelimit-remaining"),
            reset: header("x-ratelimit-reset"),
            resource: header("x-ratelimit-resource"),
            used: header("x-ratelimit-used"),
            retry_after: header("retry-after"),
            message: message.map(|m| log_safe(m, 160)),
        }
    }

    /// The details for the retry log line, or `None` without building them
    /// when debug logging is off.
    fn for_log(headers: &HeaderMap, message: impl FnOnce() -> Option<String>) -> Option<Self> {
        tracing::enabled!(tracing::Level::DEBUG).then(|| Self::new(headers, message().as_deref()))
    }
}

/// Untrusted text for a log line: one line without control characters,
/// at most `max` characters.
fn log_safe(s: &str, max: usize) -> String {
    truncate(&ghusage_core::sanitize::sanitize_line(s), max)
}

/// The operation name of a GraphQL document (`PullRequestDetail` in
/// `query PullRequestDetail($owner: String!) {...}`), if it has one.
pub(crate) fn graphql_operation(query: &str) -> Option<&str> {
    let name = query
        .split_whitespace()
        .skip_while(|w| *w != "query" && *w != "mutation")
        .nth(1)?;
    let name = name.split(['(', '{']).next().unwrap_or(name);
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some(name)
}

/// Holds search requests after one of them was rate limited.
///
/// Searches share one limit, so when one is limited, the others would be
/// too. Every search, including the retries of the limited ones and the
/// ones started later, waits until the end of the longest wait GitHub asked
/// for. After that the searches are sent one at a time, at least `spacing`
/// apart, until `recover_until`: the limited requests and the ones that
/// piled up during the wait would otherwise all go out at the same moment
/// and be limited again. A search that started waiting before
/// `recover_until` keeps to the spacing after it too. Requests that are not
/// searches never pass through here, and while no search was limited the
/// gate lets every search through at once.
///
/// A search takes its turn only when it is sent, once it also holds a
/// request slot, so a search dropped while waiting leaves nothing behind
/// and searches that waited for a slot do not go out together when one
/// frees up.
#[derive(Default)]
struct SearchGate {
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    /// No search is sent before this.
    paused_until: Option<Instant>,
    /// Searches are paced until this (never before `paused_until`).
    recover_until: Option<Instant>,
    /// When the last paced search was sent.
    last_sent: Option<Instant>,
}

impl SearchGate {
    fn state(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds every search for at least `delay` from now, then paces them
    /// for `pacing` after the wait. Returns how long the searches are held
    /// from now.
    fn pause(&self, delay: Duration, pacing: Duration) -> Duration {
        let now = Instant::now();
        let mut s = self.state();
        let until = s.paused_until.map_or(now + delay, |p| p.max(now + delay));
        s.paused_until = Some(until);
        s.recover_until = Some(until + pacing);
        drop(s);
        until - now
    }

    /// When the next search may be sent, at least `spacing` after the
    /// previous paced one, or `None` when searches are not paced. `paced`
    /// stays set once a search has been paced, so a search that started
    /// waiting during the pacing keeps to the spacing after it too.
    fn next(s: &GateState, now: Instant, spacing: Duration, paced: &mut bool) -> Option<Instant> {
        *paced |= s.recover_until.is_some_and(|t| t > now);
        paced.then(|| {
            [s.paused_until, s.last_sent.map(|t| t + spacing)]
                .into_iter()
                .flatten()
                .fold(now, Instant::max)
        })
    }

    /// Waits until a search may be sent. Takes no turn: another search may
    /// still take this one first.
    async fn ready(&self, spacing: Duration, paced: &mut bool) {
        loop {
            let now = Instant::now();
            let next = Self::next(&self.state(), now, spacing, paced);
            let next = match next {
                Some(next) if next > now => next,
                _ => return,
            };
            tokio::time::sleep_until(next.into()).await;
        }
    }

    /// Takes the turn to send a search now, if it is free.
    fn take_turn(&self, spacing: Duration, paced: &mut bool) -> bool {
        let mut s = self.state();
        let now = Instant::now();
        match Self::next(&s, now, spacing, paced) {
            None => true,
            Some(next) if next <= now => {
                s.last_sent = Some(now);
                true
            }
            Some(_) => false,
        }
    }
}

pub(crate) struct Transport {
    http: reqwest::Client,
    token: Option<Secret>,
    pub config: ClientConfig,
    semaphore: Semaphore,
    pub activity: Arc<Activity>,
    stats: Mutex<ApiStats>,
    api_base: Url,
    graphql_url: Url,
    jitter_state: AtomicU64,
    search_gate: SearchGate,
    /// Stored responses reused through conditional requests.
    pub responses: ResponseStore,
}

impl Transport {
    pub(crate) fn new(
        credentials: Option<Credentials>,
        mut config: ClientConfig,
    ) -> Result<Self, ApiError> {
        config.concurrency = config.concurrency.clamp(1, 16);
        config.max_attempts = config.max_attempts.max(1);
        let api_base = Url::parse(config.api_base.trim_end_matches('/'))
            .map_err(|_| ApiError::InvalidResponse("invalid API base URL".into()))?;
        let graphql_url = Url::parse(&config.graphql_url)
            .map_err(|_| ApiError::InvalidResponse("invalid GraphQL URL".into()))?;
        let http = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .connect_timeout(config.request_timeout)
            .build()
            .map_err(|_| ApiError::Network("failed to initialize the HTTP client".into()))?;
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0x9E37_79B9_7F4A_7C15, |d| {
                u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
            })
            | 1;
        Ok(Self {
            http,
            token: credentials.map(|c| c.token),
            semaphore: Semaphore::new(config.concurrency),
            activity: Arc::new(Activity::new(config.concurrency)),
            config,
            stats: Mutex::new(ApiStats::default()),
            api_base,
            graphql_url,
            jitter_state: AtomicU64::new(seed),
            search_gate: SearchGate::default(),
            responses: ResponseStore::default(),
        })
    }

    /// The fingerprint of the credentials, under which responses are stored.
    pub(crate) fn credential_fingerprint(&self) -> String {
        conditional::credential_fingerprint(self.token.as_ref().map(Secret::expose))
    }

    pub(crate) fn stats(&self) -> ApiStats {
        self.stats.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn with_stats(&self, f: impl FnOnce(&mut ApiStats)) {
        if let Ok(mut s) = self.stats.lock() {
            f(&mut s);
        }
    }

    /// Builds a REST URL from path segments (each percent-encoded) and query.
    pub(crate) fn rest_url(&self, segments: &[&str], query: &[(&str, &str)]) -> Url {
        let mut url = self.api_base.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty();
            path.extend(segments);
        }
        if !query.is_empty() {
            let mut q = url.query_pairs_mut();
            for (k, v) in query {
                q.append_pair(k, v);
            }
        }
        url
    }

    /// `GET` returning parsed JSON and the response headers.
    ///
    /// When a stored response for `url` is usable (see [`ResponseStore`]),
    /// its validators are sent and a `304 Not Modified` answer returns the
    /// stored body; a 2xx answer is used and stored instead. Searches are
    /// never sent conditionally.
    pub(crate) async fn get_json(&self, url: &Url) -> Result<(Value, HeaderMap), ApiError> {
        let validators = if self.is_search(url) {
            None
        } else {
            self.responses.validators(url)
        };
        let resp = self
            .send(Method::GET, url, None, None, validators.as_ref())
            .await?;
        if resp.not_modified
            && let Some(v) = validators
        {
            let value = parse_json(&v.body, url)?;
            self.responses.reused(url);
            self.with_stats(|s| s.not_modified += 1);
            return Ok((value, resp.headers));
        }
        let value = parse_json(&resp.body, url)?;
        if !self.is_search(url) {
            self.responses
                .answered(url, &resp.headers, &resp.body, &value);
        }
        Ok((value, resp.headers))
    }

    /// Follows `Link: rel="next"` until absent, collecting the items each page
    /// yields through `extract`, in page order. Any failing page fails the
    /// whole call. When the first page also links to the last page, the
    /// pages in between are fetched at once (still limited by the
    /// transport's concurrency) from the `next` link with only its page
    /// number changed.
    pub(crate) async fn get_paginated(
        &self,
        first: Url,
        extract: impl Fn(&Value) -> Option<Vec<Value>>,
    ) -> Result<Vec<Value>, ApiError> {
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let take = |items: &mut Vec<Value>, url: &Url, value: &Value| {
            let page = extract(value).ok_or_else(|| {
                ApiError::InvalidResponse(format!("unexpected response shape from {}", url.path()))
            })?;
            items.extend(page);
            Ok::<_, ApiError>(())
        };
        seen.insert(first.to_string());
        let (value, mut headers) = self.get_json(&first).await?;
        take(&mut items, &first, &value)?;
        let fetched_up_to = if let (Some(next), Some(last)) =
            (self.next_link(&headers)?, self.link(&headers, "last")?)
            && page_of(&next) == Some(2)
            && let Some(last_page) = page_of(&last)
            && last_page >= 2
        {
            if usize::try_from(last_page).map_or(true, |page| page > MAX_PAGES) {
                return Err(ApiError::InvalidResponse(format!(
                    "pagination of {} did not terminate",
                    first.path()
                )));
            }
            let urls: Vec<Url> = (2..=last_page).map(|n| with_page(&next, n)).collect();
            let pages =
                futures::future::try_join_all(urls.iter().map(|u| self.get_json(u))).await?;
            for (url, (value, h)) in urls.iter().zip(pages) {
                seen.insert(url.to_string());
                take(&mut items, url, &value)?;
                headers = h;
            }
            last_page
        } else {
            1
        };
        while let Some(url) = self.next_link(&headers)? {
            if page_of(&url).is_some_and(|n| n <= fetched_up_to) {
                break;
            }
            if !seen.insert(url.to_string()) || seen.len() > MAX_PAGES {
                return Err(ApiError::InvalidResponse(format!(
                    "pagination of {} did not terminate",
                    url.path()
                )));
            }
            let (value, h) = self.get_json(&url).await?;
            take(&mut items, &url, &value)?;
            headers = h;
        }
        Ok(items)
    }

    /// The `rel="next"` URL of a REST response. Links pointing to another
    /// origin than the API base are rejected so the token is never sent
    /// elsewhere.
    pub(crate) fn next_link(&self, headers: &HeaderMap) -> Result<Option<Url>, ApiError> {
        self.link(headers, "next")
    }

    /// The URL of the `Link` header entry with relation `rel`, checked like
    /// [`Self::next_link`].
    pub(crate) fn link(&self, headers: &HeaderMap, rel: &str) -> Result<Option<Url>, ApiError> {
        let Some(link) = headers.get("link").and_then(|v| v.to_str().ok()) else {
            return Ok(None);
        };
        let Some(raw) = parse_link(link, rel) else {
            return Ok(None);
        };
        let url = Url::parse(&raw)
            .map_err(|_| ApiError::InvalidResponse("malformed pagination link".into()))?;
        if url.origin() != self.api_base.origin() {
            return Err(ApiError::InvalidResponse(
                "pagination link points to an unexpected host".into(),
            ));
        }
        Ok(Some(url))
    }

    /// Sends a GraphQL query. Transport-level failures are errors; GraphQL
    /// `errors` are returned to the caller together with any partial data.
    pub(crate) async fn graphql(
        &self,
        query: &str,
        variables: Value,
    ) -> Result<GraphqlResponse, ApiError> {
        let body = serde_json::to_vec(&serde_json::json!({
            "query": query,
            "variables": variables,
        }))
        .map_err(|_| ApiError::InvalidResponse("failed to encode GraphQL request".into()))?;
        let url = self.graphql_url.clone();
        let operation = Some(graphql_operation(query).unwrap_or("anonymous"));
        let resp = self
            .send(Method::POST, &url, Some(&body), operation, None)
            .await?;
        let value = parse_json(&resp.body, &url)?;
        if !value.is_object() {
            return Err(ApiError::InvalidResponse(
                "GraphQL response is not an object".into(),
            ));
        }
        if let Some(cost) = graphql_cost(&value) {
            self.with_stats(|s| s.graphql_points += cost);
        }
        serde_json::from_value::<GraphqlResponse>(value)
            .map_err(|e| ApiError::InvalidResponse(format!("GraphQL response: {e}")))
    }

    /// Whether `url` is a REST search (`/search/...` under the API base).
    fn is_search(&self, url: &Url) -> bool {
        url.origin() == self.api_base.origin()
            && url
                .path()
                .strip_prefix(self.api_base.path().trim_end_matches('/'))
                .is_some_and(|rest| rest.starts_with("/search/"))
    }

    /// The minute GitHub asks clients to wait after a secondary rate limit,
    /// scaled by the backoff base like the other waits.
    fn minute(&self) -> Duration {
        self.config.backoff_base.saturating_mul(60).min(MAX_BACKOFF)
    }

    /// Sends a request with retries. Returns only 2xx responses.
    /// `operation` is set for GraphQL requests: the operation name, shown
    /// in the debug log.
    ///
    /// Searches pass through the [`SearchGate`]: a rate limit on one holds
    /// all of them. Searches are paced two backoff bases apart (two seconds
    /// by default, the search limit's 30 requests a minute) for a minute
    /// after the wait.
    ///
    /// With `validators`, the request is conditional and a `304 Not
    /// Modified` answer is returned (with an empty body) instead of failing.
    async fn send(
        &self,
        method: Method,
        url: &Url,
        body: Option<&[u8]>,
        operation: Option<&str>,
        validators: Option<&Validators>,
    ) -> Result<RawResponse, ApiError> {
        let graphql = operation.is_some();
        let max_attempts = self.config.max_attempts.max(1);
        let mut search = self.is_search(url);
        let spacing = self.config.backoff_base.saturating_mul(2);
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let (permit, held) = self.slot(search, spacing).await?;
            let decision = match self
                .attempt(permit, &method, url, body, operation, held, validators)
                .await
            {
                Ok(resp) => self.decide(resp, url, &method, attempt, graphql, validators.is_some()),
                Err(AttemptError::Timeout) => Decision::Retry {
                    delay: self.backoff(attempt),
                    error: ApiError::Timeout { attempts: attempt },
                    rate_limit: None,
                },
                Err(AttemptError::Network(msg)) => Decision::Retry {
                    delay: self.backoff(attempt),
                    error: ApiError::Network(msg),
                    rate_limit: None,
                },
                Err(AttemptError::TooLarge) => Decision::Fail(ApiError::TooLarge {
                    limit: self.config.max_response_bytes,
                }),
            };
            match decision {
                Decision::Done(r) => return Ok(r),
                Decision::Fail(e) => return Err(e),
                Decision::Retry {
                    delay,
                    error,
                    rate_limit,
                } => {
                    search |= rate_limit.as_ref().is_some_and(|w| w.search);
                    // A rate-limited search holds the other searches too,
                    // even when this one gives up.
                    let search_pause = (search && rate_limit.is_some())
                        .then(|| self.search_gate.pause(delay, self.minute()));
                    if attempt >= max_attempts {
                        return Err(error);
                    }
                    let detail = rate_limit.as_ref().and_then(|w| w.detail.as_ref());
                    tracing::debug!(
                        attempt,
                        delay_ms = millis(delay),
                        path = url.path(),
                        operation,
                        wait = rate_limit.as_ref().map(|w| w.kind),
                        search_pause_ms = search_pause.map(millis),
                        ratelimit_resource = detail.and_then(|d| d.resource.as_deref()),
                        ratelimit_remaining = detail.and_then(|d| d.remaining.as_deref()),
                        ratelimit_reset = detail.and_then(|d| d.reset.as_deref()),
                        ratelimit_used = detail.and_then(|d| d.used.as_deref()),
                        retry_after = detail.and_then(|d| d.retry_after.as_deref()),
                        error_message = detail.and_then(|d| d.message.as_deref()),
                        "retrying GitHub request"
                    );
                    self.with_stats(|s| {
                        s.retries += 1;
                        if rate_limit.is_some() {
                            s.rate_limit_waits += 1;
                        }
                    });
                    // A search waits at the gate, which holds it at least
                    // as long.
                    if search_pause.is_none() {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
    }

    /// Waits for a request slot and, for a search, its turn at the
    /// [`SearchGate`]. The turn is taken while the slot is held, so the
    /// spacing holds from when the searches are actually sent. A search
    /// never holds a slot while it waits at the gate: that would hold up
    /// requests that are not searches. Returns the slot and how long the
    /// gate held the search (zero for other requests), for the debug log.
    async fn slot(
        &self,
        search: bool,
        spacing: Duration,
    ) -> Result<(SemaphorePermit<'_>, Duration), ApiError> {
        let start = Instant::now();
        let mut paced = false;
        loop {
            if search {
                self.search_gate.ready(spacing, &mut paced).await;
            }
            let permit = self
                .semaphore
                .acquire()
                .await
                .map_err(|_| ApiError::Network("client is shutting down".into()))?;
            if !search {
                return Ok((permit, Duration::ZERO));
            }
            if self.search_gate.take_turn(spacing, &mut paced) {
                let held = if paced {
                    start.elapsed()
                } else {
                    Duration::ZERO
                };
                return Ok((permit, held));
            }
            // Another search took the turn while this one waited for the
            // slot; give the slot back and wait for the next turn.
            drop(permit);
        }
    }

    /// One attempt, holding `_permit`. `held` is how long the search gate
    /// held it, for the debug log.
    async fn attempt(
        &self,
        _permit: SemaphorePermit<'_>,
        method: &Method,
        url: &Url,
        body: Option<&[u8]>,
        operation: Option<&str>,
        held: Duration,
        validators: Option<&Validators>,
    ) -> Result<Attempted, AttemptError> {
        let _running = self.activity.start(activity::label(url, body));
        let started = Instant::now();
        let limit = self.config.max_response_bytes;
        let fut = async {
            let mut req = self
                .http
                .request(method.clone(), url.clone())
                .header(ACCEPT, conditional::ACCEPT)
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header(USER_AGENT, self.config.user_agent.as_str());
            if let Some(token) = &self.token {
                let mut value = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
                    .map_err(|_| {
                        AttemptError::Network("token contains invalid characters".into())
                    })?;
                value.set_sensitive(true);
                req = req.header(AUTHORIZATION, value);
            }
            if let Some(v) = validators {
                if let Some(etag) = v
                    .etag
                    .as_deref()
                    .and_then(|e| HeaderValue::from_str(e).ok())
                {
                    req = req.header(IF_NONE_MATCH, etag);
                }
                if let Some(date) = v
                    .last_modified
                    .as_deref()
                    .and_then(|d| HeaderValue::from_str(d).ok())
                {
                    req = req.header(IF_MODIFIED_SINCE, date);
                }
            }
            if let Some(b) = body {
                req = req
                    .header(CONTENT_TYPE, "application/json")
                    .body(b.to_vec());
            }
            let mut resp = req.send().await.map_err(map_reqwest_error)?;
            let status = resp.status().as_u16();
            let headers = resp.headers().clone();
            if resp.content_length().is_some_and(|len| len > limit as u64) {
                return Err(AttemptError::TooLarge);
            }
            let mut buf: Vec<u8> = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(map_reqwest_error)? {
                if buf.len() + chunk.len() > limit {
                    return Err(AttemptError::TooLarge);
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(Attempted {
                status,
                headers,
                body: buf,
            })
        };
        let result = tokio::time::timeout(self.config.request_timeout, fut)
            .await
            .unwrap_or_else(|_| Err(AttemptError::Timeout));
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let bytes = result.as_ref().map_or(0, |r| r.body.len() as u64);
        if tracing::enabled!(tracing::Level::DEBUG) {
            // Rate-limit details of a limited response.
            let detail = result
                .as_ref()
                .ok()
                .filter(|r| matches!(r.status, 403 | 429))
                .map(|r| RateLimitDetail::new(&r.headers, body_message(&r.body).as_deref()));
            let detail = detail.as_ref();
            let graphql_body = result
                .as_ref()
                .ok()
                .filter(|r| operation.is_some() && (200..300).contains(&r.status))
                .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok());
            // The points a GraphQL query used, as its response reports them.
            let graphql_cost = graphql_body.as_ref().and_then(graphql_cost);
            let graphql_errors = graphql_body.as_ref().and_then(graphql_error_kinds);
            tracing::debug!(
                %method,
                path = url.path(),
                operation,
                search_gate_ms = (!held.is_zero()).then(|| millis(held)),
                status = result.as_ref().map_or(0, |r| r.status),
                elapsed_ms = elapsed,
                bytes,
                graphql_cost,
                graphql_errors,
                ratelimit_resource = detail.and_then(|d| d.resource.as_deref()),
                ratelimit_remaining = detail.and_then(|d| d.remaining.as_deref()),
                ratelimit_reset = detail.and_then(|d| d.reset.as_deref()),
                ratelimit_used = detail.and_then(|d| d.used.as_deref()),
                retry_after = detail.and_then(|d| d.retry_after.as_deref()),
                error_message = detail.and_then(|d| d.message.as_deref()),
                "GitHub request"
            );
        }
        self.with_stats(|s| {
            s.requests += 1;
            s.total_api_time_ms += elapsed;
            s.bytes_received += bytes;
        });
        result
    }

    fn decide(
        &self,
        resp: Attempted,
        url: &Url,
        method: &Method,
        attempt: u32,
        graphql: bool,
        conditional: bool,
    ) -> Decision {
        let Attempted {
            status,
            headers,
            body,
        } = resp;
        let path = url.path().to_string();
        if (200..300).contains(&status) {
            if graphql && graphql_rate_limited(&body) {
                let detail =
                    RateLimitDetail::for_log(&headers, || graphql_rate_limit_message(&body));
                return self.primary_limit(&headers, attempt, detail);
            }
            return Decision::Done(RawResponse {
                headers,
                body,
                not_modified: false,
            });
        }
        if status == 304 && conditional {
            return Decision::Done(RawResponse {
                headers,
                body: Vec::new(),
                not_modified: true,
            });
        }
        match status {
            401 => Decision::Fail(ApiError::Unauthorized),
            403 | 429 => {
                let message = body_message(&body);
                let detail = RateLimitDetail::for_log(&headers, || message.clone());
                if header_str(&headers, "x-ratelimit-remaining") == Some("0") {
                    return self.primary_limit(&headers, attempt, detail);
                }
                if let Some(secs) =
                    header_str(&headers, "retry-after").and_then(|v| v.trim().parse::<u64>().ok())
                {
                    let wait = Duration::from_secs(secs);
                    let reset_at = Timestamp::now()
                        + SignedDuration::from_secs(i64::try_from(secs).unwrap_or(i64::MAX));
                    if wait > self.config.max_rate_limit_wait {
                        return Decision::Fail(ApiError::RateLimited {
                            reset_at: Some(reset_at),
                        });
                    }
                    return Decision::Retry {
                        delay: wait,
                        error: ApiError::RateLimited {
                            reset_at: Some(reset_at),
                        },
                        rate_limit: Some(RateLimitWait {
                            kind: "retry-after",
                            search: search_resource(&headers),
                            detail,
                        }),
                    };
                }
                let secondary = message.as_deref().is_some_and(|m| {
                    let m = m.to_ascii_lowercase();
                    m.contains("secondary rate limit") || m.contains("abuse detection")
                });
                if secondary || status == 429 {
                    // Without Retry-After GitHub asks clients to wait at least a
                    // minute; scale that by the backoff base.
                    let delay = if secondary {
                        self.minute().max(self.backoff(attempt)).min(MAX_BACKOFF)
                    } else {
                        self.backoff(attempt)
                    };
                    if delay > self.config.max_rate_limit_wait {
                        return Decision::Fail(ApiError::RateLimited { reset_at: None });
                    }
                    return Decision::Retry {
                        delay,
                        error: ApiError::RateLimited { reset_at: None },
                        rate_limit: Some(RateLimitWait {
                            kind: if secondary {
                                "secondary"
                            } else {
                                "too-many-requests"
                            },
                            search: search_resource(&headers),
                            detail,
                        }),
                    };
                }
                let detail = message.unwrap_or_else(|| "forbidden".into());
                Decision::Fail(ApiError::Forbidden(format!("{method} {path}: {detail}")))
            }
            404 => Decision::Fail(ApiError::NotFound(format!("{method} {path}"))),
            500 | 502 | 503 | 504 => Decision::Retry {
                delay: self.backoff(attempt),
                error: ApiError::Http {
                    status,
                    attempts: attempt,
                },
                rate_limit: None,
            },
            _ => Decision::Fail(ApiError::Http {
                status,
                attempts: attempt,
            }),
        }
    }

    /// Primary rate limit exhausted: wait for `x-ratelimit-reset` when it is
    /// within the allowed wait, otherwise give up.
    fn primary_limit(
        &self,
        headers: &HeaderMap,
        attempt: u32,
        detail: Option<RateLimitDetail>,
    ) -> Decision {
        let reset_at = header_str(headers, "x-ratelimit-reset")
            .and_then(|v| v.trim().parse::<i64>().ok())
            .and_then(|secs| Timestamp::from_second(secs).ok());
        let delay = reset_at.map_or_else(
            || self.backoff(attempt),
            |reset| {
                let secs = u64::try_from(reset.duration_since(Timestamp::now()).as_secs().max(0))
                    .unwrap_or_default();
                Duration::from_secs(secs + 1)
            },
        );
        if delay > self.config.max_rate_limit_wait {
            return Decision::Fail(ApiError::RateLimited { reset_at });
        }
        Decision::Retry {
            delay,
            error: ApiError::RateLimited { reset_at },
            rate_limit: Some(RateLimitWait {
                kind: "primary",
                search: search_resource(headers),
                detail,
            }),
        }
    }

    /// Exponential backoff with jitter, capped at one minute.
    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        let exp = attempt.saturating_sub(1).min(20);
        let base = self
            .config
            .backoff_base
            .saturating_mul(1u32 << exp)
            .min(MAX_BACKOFF);
        // xorshift64 for jitter; quality is irrelevant here.
        let mut x = self.jitter_state.load(Ordering::Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.jitter_state.store(x, Ordering::Relaxed);
        let factor = 0.5 + (x % 1000) as f64 / 2000.0;
        base.mul_f64(factor)
    }
}

fn map_reqwest_error(e: reqwest::Error) -> AttemptError {
    if e.is_timeout() {
        AttemptError::Timeout
    } else if e.is_connect() {
        AttemptError::Network("could not connect to GitHub".into())
    } else if e.is_body() || e.is_decode() {
        AttemptError::Network("connection interrupted while reading the response".into())
    } else {
        AttemptError::Network("request to GitHub failed".into())
    }
}

fn parse_json(body: &[u8], url: &Url) -> Result<Value, ApiError> {
    serde_json::from_slice(body)
        .map_err(|_| ApiError::InvalidResponse(format!("invalid JSON from {}", url.path())))
}

/// Whether a response names the search rate limit.
fn search_resource(headers: &HeaderMap) -> bool {
    header_str(headers, "x-ratelimit-resource").is_some_and(|r| r.trim() == "search")
}

/// Whole milliseconds of `d`, for the debug log.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// GitHub's `message` field from an error body, if any.
fn body_message(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    v.get("message")
        .and_then(|m| m.as_str())
        .map(|m| truncate(m, 300))
}

/// Whether a GraphQL error with this `type` and `code` reports a rate
/// limit. GitHub uses `RATE_LIMITED` for a query over the limit, and
/// `RATE_LIMIT` with the code `graphql_rate_limit` once the hourly limit is
/// used up.
pub(crate) fn is_rate_limit_error(kind: Option<&str>, code: Option<&str>) -> bool {
    matches!(kind, Some("RATE_LIMITED" | "RATE_LIMIT")) || code == Some("graphql_rate_limit")
}

/// The rate-limit errors of a GraphQL response body.
fn graphql_rate_limit_errors(body: &[u8]) -> Vec<Value> {
    let Ok(mut v) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let Some(Value::Array(errors)) = v.get_mut("errors").map(Value::take) else {
        return Vec::new();
    };
    errors
        .into_iter()
        .filter(|e| {
            let field = |name| e.get(name).and_then(Value::as_str);
            is_rate_limit_error(field("type"), field("code"))
        })
        .collect()
}

/// The message of the rate-limit error in a GraphQL response. Other errors
/// are skipped: their messages can name private repositories.
fn graphql_rate_limit_message(body: &[u8]) -> Option<String> {
    graphql_rate_limit_errors(body)
        .iter()
        .find_map(|e| e.get("message").and_then(|m| m.as_str()))
        .map(|m| truncate(m, 300))
}

/// The rate-limit points a GraphQL response reports for its query
/// (`data.rateLimit.cost`, asked for by every query document).
fn graphql_cost(response: &Value) -> Option<u64> {
    response
        .pointer("/data/rateLimit/cost")
        .and_then(Value::as_u64)
}

/// The `type` and `code` of each error in a GraphQL response, for the
/// debug log: `NOT_FOUND`, or `RATE_LIMIT/graphql_rate_limit` with a code.
/// Messages are left out, as they can name private repositories.
fn graphql_error_kinds(response: &Value) -> Option<String> {
    let errors = response.get("errors")?.as_array()?;
    let field =
        |e: &Value, name: &str| e.get(name).and_then(Value::as_str).map(|v| log_safe(v, 40));
    let kinds: Vec<String> = errors
        .iter()
        .take(5)
        .map(|e| {
            let kind = field(e, "type").unwrap_or_else(|| "unknown".into());
            match field(e, "code") {
                Some(code) => format!("{kind}/{code}"),
                None => kind,
            }
        })
        .collect();
    (!kinds.is_empty()).then(|| kinds.join(","))
}

fn graphql_rate_limited(body: &[u8]) -> bool {
    !graphql_rate_limit_errors(body).is_empty()
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Extracts the target with relation `rel` from a `Link` header.
pub(crate) fn parse_link(header: &str, rel: &str) -> Option<String> {
    let quoted = format!("rel=\"{rel}\"");
    let bare = format!("rel={rel}");
    for part in header.split(',') {
        let mut pieces = part.split(';');
        let target = pieces.next()?.trim();
        let matches = pieces.any(|p| {
            let p = p.trim();
            p == quoted || p == bare
        });
        if matches && target.starts_with('<') && target.ends_with('>') {
            return Some(target[1..target.len() - 1].to_string());
        }
    }
    None
}

/// The `page` query parameter of a pagination link.
pub(crate) fn page_of(url: &Url) -> Option<u64> {
    url.query_pairs()
        .find(|(k, _)| k == "page")
        .and_then(|(_, v)| v.parse().ok())
}

/// `url` with its `page` query parameter set to `n`.
pub(crate) fn with_page(url: &Url, n: u64) -> Url {
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let v = if k == "page" {
                n.to_string()
            } else {
                v.into_owned()
            };
            (k.into_owned(), v)
        })
        .collect();
    let mut out = url.clone();
    out.query_pairs_mut().clear().extend_pairs(pairs);
    out
}

/// Parses a GitHub timestamp.
pub(crate) fn parse_time(s: &str) -> Option<Timestamp> {
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_link_is_found_among_others() {
        let h = r#"<https://api.github.com/x?page=2>; rel="next", <https://api.github.com/x?page=5>; rel="last""#;
        assert_eq!(
            parse_link(h, "next").as_deref(),
            Some("https://api.github.com/x?page=2")
        );
        let h = r#"<https://api.github.com/x?page=1>; rel="prev", <https://api.github.com/x?page=1>; rel="first""#;
        assert_eq!(parse_link(h, "next"), None);
    }

    #[test]
    fn last_link_and_page_numbers() {
        let h = r#"<https://api.github.com/x?q=a%20b&page=2>; rel="next", <https://api.github.com/x?q=a%20b&page=5>; rel="last""#;
        let last = Url::parse(&parse_link(h, "last").unwrap()).unwrap();
        assert_eq!(page_of(&last), Some(5));
        let next = Url::parse(&parse_link(h, "next").unwrap()).unwrap();
        let third = with_page(&next, 3);
        assert_eq!(page_of(&third), Some(3));
        // Everything but the page number is kept.
        let q: Vec<(String, String)> = third
            .query_pairs()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        assert_eq!(q[0], ("q".to_string(), "a b".to_string()));
        assert_eq!(third.host_str(), Some("api.github.com"));
    }

    #[test]
    fn backoff_doubles_from_the_base_and_is_capped_at_one_minute() {
        // The default base is one second. Without jitter, retry n waits
        // 2^(n-1) seconds: 1, 2, 4, 8, 16, 32, then 64 is capped to 60.
        let t = Transport::new(None, ClientConfig::default()).unwrap();
        assert_eq!(t.config.backoff_base, Duration::from_secs(1));
        let nominal = [1u64, 2, 4, 8, 16, 32, 60, 60, 60, 60];
        for (i, secs) in nominal.into_iter().enumerate() {
            let attempt = u32::try_from(i).unwrap_or(u32::MAX).saturating_add(1);
            let full = Duration::from_secs(secs);
            for _ in 0..200 {
                let d = t.backoff(attempt);
                // Jitter only shortens a wait, by at most half, so the
                // doubling stays visible and the cap is never exceeded.
                assert!(d <= full, "attempt {attempt}: {d:?} > {full:?}");
                assert!(d >= full / 2, "attempt {attempt}: {d:?} < {:?}", full / 2);
                assert!(d <= MAX_BACKOFF);
            }
        }
        // Very late attempts neither overflow nor exceed the cap.
        for attempt in [20, 32, 64, u32::MAX] {
            let d = t.backoff(attempt);
            assert!(d <= Duration::from_secs(60), "attempt {attempt}: {d:?}");
            assert!(d >= Duration::from_secs(30), "attempt {attempt}: {d:?}");
        }
    }

    #[test]
    fn graphql_operation_names_are_read_from_the_document() {
        assert_eq!(
            graphql_operation("query PullRequestDetail($owner: String!) { x }"),
            Some("PullRequestDetail")
        );
        assert_eq!(
            graphql_operation("fragment F on User { login }\nquery Viewer { viewer { ...F } }"),
            Some("Viewer")
        );
        assert_eq!(
            graphql_operation("query Viewer{ viewer { login } }"),
            Some("Viewer")
        );
        assert_eq!(
            graphql_operation("mutation AddStar($id: ID!) { x }"),
            Some("AddStar")
        );
        assert_eq!(graphql_operation("query { viewer { login } }"), None);
        assert_eq!(graphql_operation("{ viewer { login } }"), None);
    }

    #[test]
    fn rate_limit_details_are_safe_to_print() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-resource", HeaderValue::from_static("graphql"));
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("12"));
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer secret"));
        let long = format!("limited\u{1b}[2J{}", "x".repeat(500));
        let d = RateLimitDetail::new(&headers, Some(&long));
        assert_eq!(d.resource.as_deref(), Some("graphql"));
        assert_eq!(d.remaining.as_deref(), Some("12"));
        assert_eq!(d.used, None);
        assert_eq!(d.retry_after, None);
        let message = d.message.unwrap();
        assert!(message.starts_with("limited"));
        assert!(!message.contains('\u{1b}'));
        assert!(message.chars().count() <= 161);
    }

    #[test]
    fn truncate_keeps_short_strings() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 3), "abc…");
    }
}
