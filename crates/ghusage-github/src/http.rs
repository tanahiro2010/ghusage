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
use tokio::sync::{AcquireError, Notify, Semaphore, SemaphorePermit};

use crate::activity::{self, Activity};
use crate::conditional::{self, ResponseStore, Validators};
use crate::search_queue::{SearchPermit, SearchQueue, SearchRank, SearchTurn};
use crate::{ApiError, ApiStats, ClientConfig, Credentials, RateLimitSnapshot, Secret};

/// Longest backoff between attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A request gives up after this many rate limits in a row.
const MAX_LIMITS_IN_A_ROW: u32 = 3;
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
    /// A rate limit too long to wait for: the request fails, and nothing
    /// more of `resource` is sent for `hold`.
    GiveUp {
        error: ApiError,
        resource: Resource,
        hold: Duration,
        /// Every resource is held, not only `resource`.
        every_resource: bool,
    },
    Fail(ApiError),
}

/// Why a request waits for a rate limit.
struct RateLimitWait {
    /// `primary`, `secondary`, `retry-after` or `too-many-requests`, for
    /// the debug log.
    kind: &'static str,
    /// The limited resource: the one the response names, otherwise the
    /// request's.
    resource: Resource,
    /// A secondary limit, or too many requests without `retry-after`: the
    /// wait grows each time the limit is hit again.
    grows: bool,
    /// Only built when debug logging is enabled.
    detail: Option<RateLimitDetail>,
}

impl RateLimitWait {
    /// Whether the limit holds the requests of every resource and not only
    /// the limited one. A Retry-After and too many requests do; so does a
    /// secondary limit, except on a search: searches are limited on their
    /// own, and GraphQL and REST requests go on while they wait.
    fn holds_every_resource(&self) -> bool {
        match self.kind {
            "primary" => false,
            "secondary" => self.resource != Resource::Search,
            _ => true,
        }
    }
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

/// The rate limits GitHub counts requests against separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resource {
    /// REST requests other than searches.
    Core,
    Graphql,
    /// REST searches (`/search/...`).
    Search,
}

impl Resource {
    const fn name(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Graphql => "graphql",
            Self::Search => "search",
        }
    }

    /// The resource a response names in `x-ratelimit-resource`, if it is
    /// one of these.
    fn named(headers: &HeaderMap) -> Option<Self> {
        match header_str(headers, "x-ratelimit-resource")?.trim() {
            "core" => Some(Self::Core),
            "graphql" => Some(Self::Graphql),
            "search" => Some(Self::Search),
            _ => None,
        }
    }
}

/// Holds the requests of one [`Resource`] after one of them was rate
/// limited.
///
/// Requests of a resource share its limit, so when one is limited, the
/// others would be too. Every request of the resource, including the
/// retries of the limited ones and the ones started later, waits until the
/// end of the longest wait GitHub asked for. After that the requests are
/// sent one at a time, at least `spacing` apart, until `recover_until`: the
/// limited requests and the ones that piled up during the wait would
/// otherwise all go out at the same moment and be limited again. A request
/// that started waiting before `recover_until` keeps to the spacing after
/// it too, counted from the paced requests only, so that requests started
/// later, which are not paced, do not hold it back. While no request of
/// the resource was limited, the gate lets every request through at once.
/// A secondary limit outside search holds the gates of every resource for
/// the wait, and paces only the resource that was limited (see
/// [`Transport::send`]).
///
/// A request takes its turn only when it is sent, once it also holds a
/// request slot, so a request dropped while waiting leaves nothing behind
/// and requests that waited for a slot do not go out together when one
/// frees up.
///
/// The gate also keeps a tenth of the resource's quota unspent for other
/// tools using the same credentials (see [`Quota`]), and stops the
/// resource once the run's budget for it is used up.
///
/// The gate also counts secondary limits in a row, to make each wait
/// longer than the last until a request succeeds, and is stopped once a
/// request gives up on a rate limit: then nothing more of the resource is
/// sent until the limit is expected to be over.
struct RateLimitGate {
    resource: Resource,
    state: Mutex<GateState>,
    /// Woken when a request of the resource is answered.
    answered: Notify,
}

/// Which part of a resource's quota is left, as the latest response
/// reported it.
#[derive(Clone, Copy)]
struct Quota {
    /// When the quota resets.
    reset: Instant,
    /// The same, as GitHub reported it.
    reset_at: Timestamp,
    /// Requests left until then.
    remaining: u64,
    /// The quota of the whole window.
    limit: u64,
}

/// The share of a quota (one tenth) that is never spent: once no more is
/// left, nothing more of the resource is sent until the reset.
const RESERVE_DIVISOR: u64 = 10;
/// Longest wait for a quota down to its reserve to reset. Beyond it, the
/// resource stops instead of holding requests without a word.
const MAX_RESERVE_WAIT: Duration = Duration::from_mins(1);

impl Quota {
    /// Reads the quota from the `x-ratelimit-*` headers of a response.
    fn from_headers(headers: &HeaderMap, now: Instant) -> Option<Self> {
        let number = |name| header_str(headers, name)?.trim().parse::<u64>().ok();
        let remaining = number("x-ratelimit-remaining")?;
        let limit = number("x-ratelimit-limit")?;
        let reset_at =
            Timestamp::from_second(i64::try_from(number("x-ratelimit-reset")?).ok()?).ok()?;
        let until =
            Duration::try_from(reset_at.duration_since(Timestamp::now())).unwrap_or(Duration::ZERO);
        Some(Self {
            reset: now + until,
            reset_at,
            remaining,
            limit,
        })
    }

    /// The requests left that are never spent: a tenth of the quota.
    const fn reserve(&self) -> u64 {
        self.limit.div_ceil(RESERVE_DIVISOR)
    }

    /// Whether this report replaces `old`: a later window, or less left in
    /// the same one. Responses may arrive out of order.
    fn newer_than(&self, old: &Self) -> bool {
        // Reset times are whole seconds, converted at slightly different
        // moments.
        let same_window =
            self.reset.max(old.reset) - self.reset.min(old.reset) < Duration::from_secs(2);
        if same_window {
            self.remaining <= old.remaining
        } else {
            self.reset > old.reset
        }
    }

    /// Whether a request of `cost` sent at `now`, with `pending` more in
    /// flight, could spend the reserve. A quota that already reset holds
    /// nothing.
    fn reached(&self, now: Instant, pending: u64, cost: u64) -> bool {
        now < self.reset && self.remaining.saturating_sub(pending) < self.reserve() + cost
    }

    /// When the requests held for the reserve may go again: a second after
    /// the reset, as reset times are whole seconds.
    fn resumes(&self) -> Instant {
        self.reset + Duration::from_secs(1)
    }
}

/// What a request waits for before it may be sent.
enum Wait {
    Until(Instant),
    /// A request in flight to be answered: the quota it reports may leave
    /// room for this one.
    Answer,
}

#[derive(Default)]
struct GateState {
    /// No request is sent before this.
    paused_until: Option<Instant>,
    /// Requests are paced until this (never before `paused_until`).
    recover_until: Option<Instant>,
    /// When the last paced request was sent.
    last_paced: Option<Instant>,
    /// Secondary limits in a row, with no request succeeding in between.
    strikes: u32,
    /// Counts the secondary limits that made a wait longer. A request sent
    /// before the latest one was limited together with it, so its limit
    /// does not make the wait longer again.
    wave: u64,
    /// Nothing is sent before this; requests fail at once instead, with
    /// the reset time GitHub reported.
    stopped: Option<(Instant, Option<Timestamp>)>,
    /// The quota left, as last reported.
    quota: Option<Quota>,
    /// Requests sent and not answered yet.
    pending: u64,
    /// The highest cost of one GraphQL query seen this run. A query's cost
    /// is known only once it is answered, so the queries in flight are
    /// assumed to cost this much each.
    max_cost: u64,
    /// What this run used of the resource: requests sent, or GraphQL
    /// points once a query reports its cost.
    used: u64,
    /// The most this run may use (`--api-budget`).
    budget: Option<u64>,
}

impl GateState {
    /// What the next request is assumed to cost: one, or for GraphQL the
    /// highest cost of a query seen so far.
    fn cost(&self) -> u64 {
        self.max_cost.max(1)
    }

    /// Whether the next request could spend the quota's reserve, with
    /// `pending` requests in flight, each assumed to cost as much.
    fn reached(&self, now: Instant, pending: u64) -> bool {
        let cost = self.cost();
        self.quota
            .is_some_and(|q| q.reached(now, pending.saturating_mul(cost), cost))
    }
}

/// A request in flight, counted by its gate until it is answered.
struct Sent<'a>(&'a RateLimitGate);

impl Drop for Sent<'_> {
    fn drop(&mut self) {
        let mut s = self.0.state();
        s.pending = s.pending.saturating_sub(1);
        drop(s);
        self.0.answered.notify_waiters();
    }
}

impl RateLimitGate {
    fn new(resource: Resource, budget: Option<u64>) -> Self {
        Self {
            resource,
            state: Mutex::new(GateState {
                budget,
                ..GateState::default()
            }),
            answered: Notify::new(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records the quota a successful response reports. Logs when the
    /// quota comes down to its reserve.
    fn observe(&self, headers: &HeaderMap) {
        let now = Instant::now();
        let Some(quota) = Quota::from_headers(headers, now) else {
            return;
        };
        let mut s = self.state();
        if s.quota.is_some_and(|old| !quota.newer_than(&old)) {
            return;
        }
        let was_reached = s.reached(now, 0);
        s.quota = Some(quota);
        let reached = s.reached(now, 0);
        drop(s);
        if reached && !was_reached {
            tracing::debug!(
                resource = self.resource.name(),
                remaining = quota.remaining,
                limit = quota.limit,
                reset_in_ms = millis(quota.reset - now),
                "rate limit down to the reserve; sending nothing more until the reset"
            );
        }
    }

    /// Records that a GraphQL query cost `cost` points: what the run used,
    /// beyond the one counted when it was sent, and what the queries in
    /// flight are assumed to cost.
    fn charge(&self, cost: u64) {
        let mut s = self.state();
        s.used = s.used.saturating_add(cost.saturating_sub(1));
        s.max_cost = s.max_cost.max(cost);
    }

    /// Takes back what a request was counted for when it was sent: it did
    /// not count against the quota.
    fn refund(&self) {
        let mut s = self.state();
        s.used = s.used.saturating_sub(1);
    }

    /// Holds every request for at least `delay` from now, then paces them
    /// for `pacing` after the wait; with no `pacing`, the requests go at
    /// once after the wait. Returns how long the requests are held from
    /// now.
    fn pause(&self, delay: Duration, pacing: Duration) -> Duration {
        let now = Instant::now();
        let mut s = self.state();
        let until = s.paused_until.map_or(now + delay, |p| p.max(now + delay));
        s.paused_until = Some(until);
        if !pacing.is_zero() {
            s.recover_until = Some(until + pacing);
        }
        drop(s);
        until - now
    }

    /// How long to wait after a secondary limit on a request sent in
    /// `wave` (`None` when it was sent through another gate): `minute`,
    /// doubled for each secondary limit in a row before it. Requests sent
    /// before the latest limit count as limited together with it.
    fn secondary_wait(&self, wave: Option<u64>, minute: Duration) -> Duration {
        let mut s = self.state();
        if s.strikes == 0 || wave == Some(s.wave) {
            s.strikes += 1;
            s.wave += 1;
        }
        minute.saturating_mul(1 << s.strikes.saturating_sub(1).min(16))
    }

    /// A request sent in `wave` succeeded: the next secondary limit waits
    /// the first, shortest time again.
    fn succeeded(&self, wave: u64) {
        let mut s = self.state();
        if s.wave == wave {
            s.strikes = 0;
        }
    }

    /// Sends nothing more for `hold` from now.
    fn stop(&self, hold: Duration, reset_at: Option<Timestamp>) {
        let until = Instant::now() + hold;
        let mut s = self.state();
        if s.stopped.is_none_or(|(t, _)| t < until) {
            s.stopped = Some((until, reset_at));
        }
    }

    /// The error for a request that is not sent: the gate is stopped, the
    /// budget is used up, or the quota is down to its reserve and does not
    /// reset soon.
    fn refusal(&self, s: &GateState, now: Instant) -> Option<ApiError> {
        if let Some((_, reset_at)) = s.stopped.filter(|(until, _)| *until > now) {
            return Some(ApiError::RateLimited { reset_at });
        }
        let resource = self.resource.name();
        if let Some(budget) = s.budget.filter(|b| s.used >= *b) {
            return Some(ApiError::BudgetSpent { resource, budget });
        }
        s.quota
            .filter(|q| s.reached(now, 0) && q.resumes() > now + MAX_RESERVE_WAIT)
            .map(|q| ApiError::QuotaReserve {
                resource,
                reserve: q.reserve(),
                reset_at: q.reset_at,
            })
    }

    /// What the next request waits for, or `None` when it may go at once.
    /// Nothing goes during a pause. While recovering from a limit, a
    /// request goes at least `spacing` after the previous paced request;
    /// `paced` stays set once a request has been paced, so a request that
    /// started waiting during the pacing keeps to the spacing after it too.
    /// A quota down to its reserve holds the request
    /// until the reset; one that would come down to it with the requests in
    /// flight, until one of them is answered.
    fn next(s: &GateState, now: Instant, spacing: Duration, paced: &mut bool) -> Option<Wait> {
        *paced |= s.recover_until.is_some_and(|t| t > now);
        let spaced = s.last_paced.filter(|_| *paced).map(|t| t + spacing);
        let reserve = s.quota.filter(|_| s.reached(now, 0)).map(|q| q.resumes());
        let until = [s.paused_until, spaced, reserve]
            .into_iter()
            .flatten()
            .reduce(Instant::max)
            .filter(|t| *t > now);
        if let Some(t) = until {
            return Some(Wait::Until(t));
        }
        s.reached(now, s.pending).then_some(Wait::Answer)
    }

    /// Waits until a request may be sent. Takes no turn: another request
    /// may still take this one first. Fails when the request is not to be
    /// sent (see [`Self::refusal`]). Returns whether the request had to
    /// wait.
    async fn ready(&self, spacing: Duration, paced: &mut bool) -> Result<bool, ApiError> {
        let mut waited = false;
        loop {
            // Taken before the state is read, so that an answer in between
            // is not missed.
            let answered = self.answered.notified();
            let now = Instant::now();
            let next = {
                let s = self.state();
                if let Some(e) = self.refusal(&s, now) {
                    return Err(e);
                }
                Self::next(&s, now, spacing, paced)
            };
            match next {
                None => return Ok(waited),
                Some(Wait::Until(t)) => tokio::time::sleep_until(t.into()).await,
                Some(Wait::Answer) => answered.await,
            }
            waited = true;
        }
    }

    /// Takes the turn to send a request now, if it is free. Returns the
    /// wave it is sent in, and the request counted as in flight.
    fn take_turn(
        &self,
        spacing: Duration,
        paced: &mut bool,
    ) -> Result<Option<(u64, Sent<'_>)>, ApiError> {
        let mut s = self.state();
        let now = Instant::now();
        if let Some(e) = self.refusal(&s, now) {
            return Err(e);
        }
        if Self::next(&s, now, spacing, paced).is_some() {
            return Ok(None);
        }
        if *paced {
            s.last_paced = Some(now);
        }
        s.pending += 1;
        s.used = s.used.saturating_add(1);
        Ok(Some((s.wave, Sent(self))))
    }
}

fn shutting_down(_: AcquireError) -> ApiError {
    ApiError::Network("client is shutting down".into())
}

/// The slot a request holds while it is sent: a request slot or, for a
/// search, the search slot.
#[expect(dead_code, reason = "the slots are held until the request is done")]
enum Permits<'a> {
    Request(SemaphorePermit<'a>),
    Search(SearchPermit<'a>),
}

/// What clients sent and what each rate limit had left, as the responses
/// reported it. Clients given the same one (see [`ClientConfig::usage`])
/// add up into it.
#[derive(Default)]
pub struct ApiUsage {
    stats: Mutex<ApiStats>,
    /// The quota every response reported per [`Resource`], including rate
    /// limited ones; only shown, never used to hold requests.
    reported: Mutex<[Option<Quota>; 3]>,
}

impl std::fmt::Debug for ApiUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiUsage")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl ApiUsage {
    /// Returns cumulative request statistics.
    pub fn stats(&self) -> ApiStats {
        self.stats.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// What is left of each rate limit a response was received for.
    pub fn rate_limits(&self) -> Vec<RateLimitSnapshot> {
        let reported = *self.reported.lock().unwrap_or_else(PoisonError::into_inner);
        [Resource::Core, Resource::Graphql, Resource::Search]
            .into_iter()
            .zip(reported)
            .filter_map(|(resource, quota)| {
                let quota = quota?;
                Some(RateLimitSnapshot {
                    resource: resource.name(),
                    remaining: quota.remaining,
                    limit: quota.limit,
                    reset_at: quota.reset_at,
                })
            })
            .collect()
    }
}

pub(crate) struct Transport {
    http: reqwest::Client,
    token: Option<Secret>,
    pub config: ClientConfig,
    semaphore: Semaphore,
    /// Lets one search at a time be in flight: GitHub answers searches
    /// sent together with secondary rate limits. A search takes no request
    /// slot, so other requests never hold it up.
    search: SearchQueue,
    pub activity: Arc<Activity>,
    usage: Arc<ApiUsage>,
    api_base: Url,
    graphql_url: Url,
    jitter_state: AtomicU64,
    /// One gate per [`Resource`], in its order.
    gates: [RateLimitGate; 3],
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
        let gates = [Resource::Core, Resource::Graphql, Resource::Search]
            .map(|r| RateLimitGate::new(r, config.api_budget.of(r.name())));
        Ok(Self {
            http,
            token: credentials.map(|c| c.token),
            semaphore: Semaphore::new(config.concurrency),
            search: SearchQueue::default(),
            activity: Arc::new(Activity::new(config.concurrency + 1)),
            usage: config.usage.clone().unwrap_or_default(),
            config,
            api_base,
            graphql_url,
            jitter_state: AtomicU64::new(seed),
            gates,
            responses: ResponseStore::default(),
        })
    }

    /// The fingerprint of the credentials, under which responses are stored.
    pub(crate) fn credential_fingerprint(&self) -> String {
        conditional::credential_fingerprint(self.token.as_ref().map(Secret::expose))
    }

    pub(crate) fn stats(&self) -> ApiStats {
        self.usage.stats()
    }

    pub(crate) fn rate_limits(&self) -> Vec<RateLimitSnapshot> {
        self.usage.rate_limits()
    }

    fn report_quota(&self, resource: Resource, headers: &HeaderMap) {
        let Some(quota) = Quota::from_headers(headers, Instant::now()) else {
            return;
        };
        let slot = &mut self
            .usage
            .reported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)[resource as usize];
        if slot.is_none_or(|old| quota.newer_than(&old)) {
            *slot = Some(quota);
        }
    }

    fn with_stats(&self, f: impl FnOnce(&mut ApiStats)) {
        if let Ok(mut s) = self.usage.stats.lock() {
            f(&mut s);
        }
    }

    const fn gate(&self, resource: Resource) -> &RateLimitGate {
        &self.gates[resource as usize]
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
        let (value, headers, _) = self.get_stored_json(url, false).await?;
        Ok((value, headers))
    }

    /// `GET` of the first page of a listing the caller pages through
    /// itself, returning the page and the URL of the next page. Like
    /// [`Self::get_json`], but the page is stored and asked conditionally
    /// even when it links onward. A 304 carries no `Link` header, so a
    /// reused page is followed by its second page exactly when it is full.
    pub(crate) async fn get_first_page(&self, url: &Url) -> Result<(Value, Option<Url>), ApiError> {
        let (value, headers, reused) = self.get_stored_json(url, true).await?;
        let next = if reused {
            conditional::is_full_page(url, &value).then(|| {
                let mut next = url.clone();
                next.query_pairs_mut().append_pair("page", "2");
                next
            })
        } else {
            self.next_link(&headers)?
        };
        Ok((value, next))
    }

    /// [`Self::get_json`], also telling whether the stored body was reused.
    async fn get_stored_json(
        &self,
        url: &Url,
        first_page: bool,
    ) -> Result<(Value, HeaderMap, bool), ApiError> {
        let validators = if self.is_search(url) {
            None
        } else {
            self.responses.validators(url, first_page)
        };
        let resp = self
            .send(Method::GET, url, None, None, validators.as_ref(), None)
            .await?;
        if resp.not_modified
            && let Some(v) = validators
        {
            let value = parse_json(&v.body, url)?;
            self.responses.reused(url, &v);
            self.with_stats(|s| s.not_modified += 1);
            return Ok((value, resp.headers, true));
        }
        let value = parse_json(&resp.body, url)?;
        if !self.is_search(url) {
            self.responses
                .answered(url, &resp.headers, &resp.body, &value, first_page);
        }
        Ok((value, resp.headers, false))
    }

    /// The turn of a search of `rank` that starts now.
    pub(crate) fn search_turn(&self, rank: SearchRank) -> SearchTurn {
        self.search.turn(rank)
    }

    /// `GET` of a search page, sent in `turn` among the waiting searches.
    pub(crate) async fn get_search(
        &self,
        url: &Url,
        turn: SearchTurn,
    ) -> Result<(Value, HeaderMap), ApiError> {
        let resp = self
            .send(Method::GET, url, None, None, None, Some(turn))
            .await?;
        let value = parse_json(&resp.body, url)?;
        Ok((value, resp.headers))
    }

    /// Follows `Link: rel="next"` until absent, collecting the items each page
    /// yields through `extract`, in page order. Any failing page fails the
    /// whole call. When the first page also links to the last page, the
    /// pages in between are fetched at once (still limited by the
    /// transport's concurrency) from the `next` link with only its page
    /// number changed.
    ///
    /// `extract` takes each page as soon as it arrives, so a page is not
    /// kept once its items are taken out of it.
    pub(crate) async fn get_paginated<T>(
        &self,
        first: Url,
        extract: impl Fn(Value) -> Option<Vec<T>>,
    ) -> Result<Vec<T>, ApiError> {
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let take = |items: &mut Vec<T>, url: &Url, page: Option<Vec<T>>| {
            let page = page.ok_or_else(|| {
                ApiError::InvalidResponse(format!("unexpected response shape from {}", url.path()))
            })?;
            items.extend(page);
            Ok::<_, ApiError>(())
        };
        let get = |url: &Url| {
            let url = url.clone();
            let extract = &extract;
            async move {
                let (value, headers) = self.get_json(&url).await?;
                Ok::<_, ApiError>((extract(value), headers))
            }
        };
        seen.insert(first.to_string());
        let (page, mut headers) = get(&first).await?;
        take(&mut items, &first, page)?;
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
            let pages = futures::future::try_join_all(urls.iter().map(get)).await?;
            for (url, (page, h)) in urls.iter().zip(pages) {
                seen.insert(url.to_string());
                take(&mut items, url, page)?;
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
            let (page, h) = get(&url).await?;
            take(&mut items, &url, page)?;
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
            .send(Method::POST, &url, Some(&body), operation, None, None)
            .await?;
        let value = parse_json(&resp.body, &url)?;
        if !value.is_object() {
            return Err(ApiError::InvalidResponse(
                "GraphQL response is not an object".into(),
            ));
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

    /// The rate limit a request counts against.
    fn resource(&self, url: &Url, graphql: bool) -> Resource {
        if graphql {
            Resource::Graphql
        } else if self.is_search(url) {
            Resource::Search
        } else {
            Resource::Core
        }
    }

    /// Sends a request with retries. Returns only 2xx responses.
    /// `operation` is set for GraphQL requests: the operation name, shown
    /// in the debug log.
    ///
    /// Every request passes the [`RateLimitGate`] of its resource. Once a
    /// response reports that a resource's quota is down to its reserve,
    /// nothing more of it is sent until the reset, and the requests fail
    /// at once when the reset is not near. A primary rate limit on one
    /// request, or a secondary limit on a search, holds all requests of
    /// the resource; any other secondary limit, a Retry-After (on a search
    /// too) or too many requests holds the requests of every resource. After the
    /// wait the requests of the limited resource are paced two backoff
    /// bases apart (two seconds by default, the search limit's 30 requests
    /// a minute) for a minute; the other resources go at once. A request
    /// gives up after [`MAX_LIMITS_IN_A_ROW`] rate limits in a row, or when
    /// the wait would be longer than `max_rate_limit_wait`; then nothing
    /// more of the resource (or of every resource, for a limit that holds
    /// them all) is sent until the limit is expected to be over.
    ///
    /// With `validators`, the request is conditional and a `304 Not
    /// Modified` answer is returned (with an empty body) instead of failing.
    /// A search is sent in `turn` among the waiting searches; one sent
    /// without a turn goes after the others.
    async fn send(
        &self,
        method: Method,
        url: &Url,
        body: Option<&[u8]>,
        operation: Option<&str>,
        validators: Option<&Validators>,
        turn: Option<SearchTurn>,
    ) -> Result<RawResponse, ApiError> {
        if !self.config.allow_requests {
            return Err(ApiError::NotAllowed);
        }
        let graphql = operation.is_some();
        let max_attempts = self.config.max_attempts.max(1);
        let mut resource = self.resource(url, graphql);
        // Fixed by the URL: a retry may wait at another resource's gate.
        let search = (resource == Resource::Search)
            .then(|| turn.unwrap_or_else(|| self.search.turn(SearchRank::Commits)));
        let spacing = self.config.backoff_base.saturating_mul(2);
        let mut attempt: u32 = 0;
        let mut limited_in_a_row: u32 = 0;
        loop {
            attempt += 1;
            let (permits, held, wave, sent) = self.slot(resource, search, spacing).await?;
            // Boxed to keep the futures of every request small.
            let decision = match Box::pin(
                self.attempt(permits, &method, url, body, operation, held, validators),
            )
            .await
            {
                Ok(resp) => {
                    self.report_quota(
                        Resource::named(&resp.headers).unwrap_or(resource),
                        &resp.headers,
                    );
                    self.decide(
                        resp,
                        url,
                        &method,
                        attempt,
                        resource,
                        graphql,
                        validators.is_some(),
                    )
                }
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
            if let Decision::Done(r) = &decision {
                let named = Resource::named(&r.headers).unwrap_or(resource);
                self.gate(named).observe(&r.headers);
                if r.not_modified {
                    self.gate(resource).refund();
                }
                if let Some(cost) = graphql.then(|| body_graphql_cost(&r.body)).flatten() {
                    self.with_stats(|s| s.graphql_points += cost);
                    self.gate(Resource::Graphql).charge(cost);
                }
            }
            // Answered, once the quota it reports and the cost of a GraphQL
            // query are known.
            drop(sent);
            match decision {
                Decision::Done(r) => {
                    self.gate(resource).succeeded(wave);
                    return Ok(r);
                }
                Decision::Fail(e) => return Err(e),
                Decision::GiveUp {
                    error,
                    resource,
                    hold,
                    every_resource,
                } => return Err(self.give_up(resource, hold, error, every_resource)),
                Decision::Retry {
                    delay,
                    error,
                    rate_limit: None,
                } => {
                    limited_in_a_row = 0;
                    if attempt >= max_attempts {
                        return Err(error);
                    }
                    Self::log_retry(attempt, delay, url, operation, None, None);
                    self.with_stats(|s| s.retries += 1);
                    tokio::time::sleep(delay).await;
                }
                Decision::Retry {
                    mut delay,
                    error,
                    rate_limit: Some(wait),
                } => {
                    limited_in_a_row += 1;
                    // The wave counts only at the gate it was taken from.
                    let wave = (wait.resource == resource).then_some(wave);
                    resource = wait.resource;
                    let gate = self.gate(resource);
                    if wait.grows {
                        delay = gate.secondary_wait(wave, self.minute());
                    }
                    let every_resource = wait.holds_every_resource();
                    if limited_in_a_row >= MAX_LIMITS_IN_A_ROW
                        || delay > self.config.max_rate_limit_wait
                    {
                        return Err(self.give_up(resource, delay, error, every_resource));
                    }
                    // The limit holds the other requests of the resource
                    // too, even when this one gives up. A secondary limit
                    // outside search counts every request, so it holds
                    // every resource; only the limited one is paced after
                    // the wait.
                    let pause = if every_resource {
                        self.gates
                            .iter()
                            .map(|g| {
                                let pacing = if g.resource == resource {
                                    self.minute()
                                } else {
                                    Duration::ZERO
                                };
                                g.pause(delay, pacing)
                            })
                            .fold(Duration::ZERO, Duration::max)
                    } else {
                        gate.pause(delay, self.minute())
                    };
                    if attempt >= max_attempts {
                        return Err(error);
                    }
                    Self::log_retry(attempt, delay, url, operation, Some(&wait), Some(pause));
                    self.with_stats(|s| {
                        s.retries += 1;
                        s.rate_limit_waits += 1;
                    });
                    // The request waits at the gate, which holds it at
                    // least as long.
                }
            }
        }
    }

    /// Stops sending requests of `resource`, or of `every_resource`, for
    /// `hold` and returns `error`, the error the request gives up with.
    fn give_up(
        &self,
        resource: Resource,
        hold: Duration,
        error: ApiError,
        every_resource: bool,
    ) -> ApiError {
        let reset_at = match &error {
            ApiError::RateLimited { reset_at } => *reset_at,
            _ => None,
        };
        tracing::debug!(
            resource = resource.name(),
            hold_ms = millis(hold),
            every_resource,
            "giving up on the rate limit; holding the resource"
        );
        if every_resource {
            for gate in &self.gates {
                gate.stop(hold, reset_at);
            }
        } else {
            self.gate(resource).stop(hold, reset_at);
        }
        error
    }

    fn log_retry(
        attempt: u32,
        delay: Duration,
        url: &Url,
        operation: Option<&str>,
        rate_limit: Option<&RateLimitWait>,
        pause: Option<Duration>,
    ) {
        let detail = rate_limit.and_then(|w| w.detail.as_ref());
        tracing::debug!(
            attempt,
            delay_ms = millis(delay),
            path = url.path(),
            operation,
            wait = rate_limit.map(|w| w.kind),
            resource = rate_limit.map(|w| w.resource.name()),
            pause_ms = pause.map(millis),
            ratelimit_resource = detail.and_then(|d| d.resource.as_deref()),
            ratelimit_remaining = detail.and_then(|d| d.remaining.as_deref()),
            ratelimit_reset = detail.and_then(|d| d.reset.as_deref()),
            ratelimit_used = detail.and_then(|d| d.used.as_deref()),
            retry_after = detail.and_then(|d| d.retry_after.as_deref()),
            error_message = detail.and_then(|d| d.message.as_deref()),
            "retrying GitHub request"
        );
    }

    /// Waits for a request slot and the request's turn at the gate of
    /// `resource`. The turn is taken while the slot is held, so the spacing
    /// holds from when the requests are actually sent. A request never
    /// holds a slot while it waits at the gate: that would hold up requests
    /// of the other resources. Returns the slot, how long the gate held the
    /// request (zero when it was not paced), for the debug log, and the
    /// wave the request is sent in. Fails without sending when the gate is
    /// stopped.
    ///
    /// A `search` takes the search slot in its turn instead of a request
    /// slot, so that it is not held up by other requests.
    async fn slot(
        &self,
        resource: Resource,
        search: Option<SearchTurn>,
        spacing: Duration,
    ) -> Result<(Permits<'_>, Duration, u64, Sent<'_>), ApiError> {
        let gate = self.gate(resource);
        let start = Instant::now();
        let mut paced = false;
        let mut waited = false;
        loop {
            // Boxed to keep the futures of every request small.
            waited |= Box::pin(gate.ready(spacing, &mut paced)).await?;
            let permits = match search {
                Some(turn) => Permits::Search(Box::pin(self.search.acquire(turn)).await),
                None => Permits::Request(self.semaphore.acquire().await.map_err(shutting_down)?),
            };
            let turn = gate.take_turn(spacing, &mut paced)?;
            if let Some((wave, sent)) = turn {
                let held = if paced || waited {
                    start.elapsed()
                } else {
                    Duration::ZERO
                };
                return Ok((permits, held, wave, sent));
            }
            // Another request took the turn while this one waited for the
            // slot; give the slot back and wait for the next turn.
            drop(permits);
        }
    }

    /// One attempt, holding `_permits`. `held` is how long the rate-limit
    /// gate held it, for the debug log.
    async fn attempt(
        &self,
        _permits: Permits<'_>,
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
                gate_ms = (!held.is_zero()).then(|| millis(held)),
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
        let resource = self.resource(url, operation.is_some());
        self.with_stats(|s| {
            s.requests += 1;
            match resource {
                Resource::Core => s.core_requests += 1,
                Resource::Search => s.search_requests += 1,
                Resource::Graphql => s.graphql_requests += 1,
            }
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
        resource: Resource,
        graphql: bool,
        conditional: bool,
    ) -> Decision {
        let Attempted {
            status,
            headers,
            body,
        } = resp;
        // The limited resource, as the response names it.
        let resource = Resource::named(&headers).unwrap_or(resource);
        let path = url.path().to_string();
        if (200..300).contains(&status) {
            if graphql && graphql_rate_limited(&body) {
                let detail =
                    RateLimitDetail::for_log(&headers, || graphql_rate_limit_message(&body));
                return self.primary_limit(&headers, attempt, resource, detail);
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
                // GitHub's Retry-After comes first, even with nothing left
                // of the primary limit, and it holds every resource, even
                // when it comes with a secondary limit on a search.
                if let Some(secs) =
                    header_str(&headers, "retry-after").and_then(|v| v.trim().parse::<u64>().ok())
                {
                    let wait = Duration::from_secs(secs);
                    let reset_at = Timestamp::now()
                        + SignedDuration::from_secs(i64::try_from(secs).unwrap_or(i64::MAX));
                    let error = ApiError::RateLimited {
                        reset_at: Some(reset_at),
                    };
                    if wait > self.config.max_rate_limit_wait {
                        return Decision::GiveUp {
                            error,
                            resource,
                            hold: wait,
                            every_resource: true,
                        };
                    }
                    return Decision::Retry {
                        delay: wait,
                        error,
                        rate_limit: Some(RateLimitWait {
                            kind: "retry-after",
                            resource,
                            grows: false,
                            detail,
                        }),
                    };
                }
                if header_str(&headers, "x-ratelimit-remaining") == Some("0") {
                    return self.primary_limit(&headers, attempt, resource, detail);
                }
                let secondary = message.as_deref().is_some_and(|m| {
                    let m = m.to_ascii_lowercase();
                    m.contains("secondary rate limit") || m.contains("abuse detection")
                });
                if secondary || status == 429 {
                    // Without Retry-After GitHub asks clients to wait at least a
                    // minute (scaled by the backoff base), longer each time
                    // the limit is hit again; the gate works out how long.
                    return Decision::Retry {
                        delay: self.minute(),
                        error: ApiError::RateLimited { reset_at: None },
                        rate_limit: Some(RateLimitWait {
                            kind: if secondary {
                                "secondary"
                            } else {
                                "too-many-requests"
                            },
                            resource,
                            grows: true,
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
        resource: Resource,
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
        let error = ApiError::RateLimited { reset_at };
        if delay > self.config.max_rate_limit_wait {
            return Decision::GiveUp {
                error,
                resource,
                hold: delay,
                every_resource: false,
            };
        }
        Decision::Retry {
            delay,
            error,
            rate_limit: Some(RateLimitWait {
                kind: "primary",
                resource,
                grows: false,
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

/// [`graphql_cost`] read from a response body, without the rest of it.
fn body_graphql_cost(body: &[u8]) -> Option<u64> {
    #[derive(Deserialize)]
    struct Response {
        data: Option<Data>,
    }
    #[derive(Deserialize)]
    struct Data {
        #[serde(rename = "rateLimit")]
        rate_limit: Option<RateLimit>,
    }
    #[derive(Deserialize)]
    struct RateLimit {
        cost: Option<u64>,
    }
    serde_json::from_slice::<Response>(body)
        .ok()?
        .data?
        .rate_limit?
        .cost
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

/// The items of a JSON array, taken out of it without copying them.
pub(crate) fn into_array(value: Value) -> Option<Vec<Value>> {
    match value {
        Value::Array(items) => Some(items),
        _ => None,
    }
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

    /// A quota reported at `seen`, resetting `reset_in` later.
    fn quota(seen: Instant, reset_in: Duration, remaining: u64, limit: u64) -> Quota {
        Quota {
            reset: seen + reset_in,
            reset_at: Timestamp::now(),
            remaining,
            limit,
        }
    }

    #[test]
    fn a_report_of_a_later_window_replaces_an_earlier_one() {
        let now = Instant::now();
        let earlier = quota(now, Duration::from_secs(600), 100, 5000);
        let later = quota(now, Duration::from_mins(20), 4000, 5000);
        assert!(later.newer_than(&earlier));
        assert!(!earlier.newer_than(&later));
    }

    #[test]
    fn in_the_same_window_the_report_with_less_left_wins() {
        let now = Instant::now();
        let more = quota(now, Duration::from_secs(600), 40, 5000);
        // Reset times are whole seconds, so the same window can be a second
        // apart.
        let less = quota(now, Duration::from_secs(601), 30, 5000);
        assert!(less.newer_than(&more));
        assert!(!more.newer_than(&less));
    }

    #[test]
    fn resets_less_than_two_seconds_apart_are_the_same_window() {
        let now = Instant::now();
        let less = quota(now, Duration::from_secs(600), 30, 5000);
        // A second later and more left: an older report of the same window.
        let more = quota(now, Duration::from_secs(601), 40, 5000);
        assert!(!more.newer_than(&less));
        assert!(less.newer_than(&more));
        // Two seconds later is the next window, whatever is left in it.
        let next = quota(now, Duration::from_secs(602), 40, 5000);
        assert!(next.newer_than(&less));
        assert!(!less.newer_than(&next));
    }

    /// Rate-limit headers reporting `remaining` of 5000 core requests left
    /// until `reset_in_secs` from now.
    fn quota_headers(remaining: u64, reset_in_secs: i64) -> HeaderMap {
        let reset = Timestamp::now().as_second() + reset_in_secs;
        let mut h = HeaderMap::new();
        h.insert("x-ratelimit-limit", HeaderValue::from_static("5000"));
        h.insert("x-ratelimit-remaining", HeaderValue::from(remaining));
        h.insert("x-ratelimit-reset", HeaderValue::from(reset));
        h
    }

    fn remaining_after(reports: &[(u64, i64)]) -> Option<u64> {
        let gate = RateLimitGate::new(Resource::Core, None);
        for &(remaining, reset_in_secs) in reports {
            gate.observe(&quota_headers(remaining, reset_in_secs));
        }
        gate.state().quota.map(|q| q.remaining)
    }

    #[test]
    fn the_gate_keeps_the_newest_report_of_the_quota() {
        // Less left in the same window, then a later window.
        assert_eq!(remaining_after(&[(40, 600)]), Some(40));
        assert_eq!(remaining_after(&[(40, 600), (30, 600)]), Some(30));
        assert_eq!(remaining_after(&[(40, 600), (4900, 3600)]), Some(4900));
        // Responses that arrive late do not replace a newer report: more
        // left in the same window, or an earlier window.
        assert_eq!(remaining_after(&[(30, 600), (40, 600)]), Some(30));
        assert_eq!(remaining_after(&[(4900, 3600), (40, 600)]), Some(4900));
    }

    #[test]
    fn the_reserve_is_a_tenth_of_the_limit() {
        let now = Instant::now();
        let until = Duration::from_secs(500);
        assert_eq!(quota(now, until, 0, 5000).reserve(), 500);
        assert_eq!(quota(now, until, 0, 30).reserve(), 3);
        assert_eq!(quota(now, until, 0, 1000).reserve(), 100);
        assert_eq!(quota(now, until, 0, 5).reserve(), 1);
    }

    #[test]
    fn the_reserve_counts_the_requests_in_flight() {
        let now = Instant::now();
        let until = Duration::from_secs(500);
        let q = quota(now, until, 508, 5000);
        assert!(!q.reached(now, 7, 1));
        assert!(q.reached(now, 8, 1));
        assert!(quota(now, until, 500, 5000).reached(now, 0, 1));
        // After the reset the quota no longer holds anything.
        assert!(!quota(now, until, 500, 5000).reached(now + until, 0, 1));
        // A request of a higher cost spends the reserve sooner.
        assert!(!q.reached(now, 0, 8));
        assert!(q.reached(now, 0, 9));
    }

    /// A gate whose quota reports `remaining` of 5000 left until
    /// `reset_in_secs` from now, with `budget`.
    fn gate(remaining: u64, reset_in_secs: i64, budget: Option<u64>) -> RateLimitGate {
        let gate = RateLimitGate::new(Resource::Core, budget);
        gate.observe(&quota_headers(remaining, reset_in_secs));
        gate
    }

    fn turn(gate: &RateLimitGate) -> Result<bool, ApiError> {
        let mut paced = false;
        gate.take_turn(Duration::ZERO, &mut paced).map(|t| {
            // Kept in flight.
            t.map(|(_, sent)| std::mem::forget(sent)).is_some()
        })
    }

    #[test]
    fn requests_go_until_the_reserve_and_a_distant_reset_stops_the_resource() {
        let g = gate(502, 600, None);
        assert!(turn(&g).unwrap());
        assert!(turn(&g).unwrap());
        // Two in flight: one more would spend the reserve, so it waits for
        // their answers.
        assert!(!turn(&g).unwrap());
        g.observe(&quota_headers(500, 600));
        g.state().pending = 0;
        match turn(&g) {
            Err(ApiError::QuotaReserve {
                resource: "core",
                reserve: 500,
                ..
            }) => {}
            other => panic!("expected QuotaReserve, got {other:?}"),
        }
    }

    #[test]
    fn a_reserve_with_a_near_reset_holds_the_requests_until_then() {
        let g = gate(500, 10, None);
        assert!(!turn(&g).unwrap());
        let mut paced = false;
        let wait = RateLimitGate::next(&g.state(), Instant::now(), Duration::ZERO, &mut paced);
        match wait {
            Some(Wait::Until(t)) => {
                assert!(t > Instant::now() + Duration::from_secs(9));
            }
            _ => panic!("expected a wait for the reset"),
        }
    }

    #[test]
    fn the_budget_stops_the_resource_and_not_modified_is_not_counted() {
        let g = RateLimitGate::new(Resource::Search, Some(2));
        assert!(turn(&g).unwrap());
        g.refund();
        assert!(turn(&g).unwrap());
        assert!(turn(&g).unwrap());
        match turn(&g) {
            Err(ApiError::BudgetSpent {
                resource: "search",
                budget: 2,
            }) => {}
            other => panic!("expected BudgetSpent, got {other:?}"),
        }
    }

    #[test]
    fn graphql_points_count_against_the_budget() {
        let g = RateLimitGate::new(Resource::Graphql, Some(10));
        assert!(turn(&g).unwrap());
        g.charge(9);
        assert!(turn(&g).unwrap());
        assert!(matches!(turn(&g), Err(ApiError::BudgetSpent { .. })));
    }

    #[tokio::test]
    async fn a_request_after_a_graphql_response_sees_the_cost_of_the_query() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let reset = Timestamp::now().as_second() + 600;
        // 150 points above the reserve of 500, less than the query cost.
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-ratelimit-limit", "5000")
                    .insert_header("x-ratelimit-remaining", "650")
                    .insert_header("x-ratelimit-reset", reset.to_string().as_str())
                    .set_body_json(serde_json::json!({"data": {"rateLimit": {"cost": 200}}})),
            )
            .mount(&server)
            .await;
        let config = ClientConfig {
            graphql_url: format!("{}/graphql", server.uri()),
            ..ClientConfig::default()
        };
        let t = Transport::new(None, config).unwrap();
        let url = t.graphql_url.clone();
        t.send(Method::POST, &url, Some(b"{}"), Some("q"), None, None)
            .await
            .unwrap();
        // Before the caller reads the response, a new query is held back.
        assert!(matches!(
            turn(t.gate(Resource::Graphql)),
            Err(ApiError::QuotaReserve { .. })
        ));
    }

    #[test]
    fn graphql_queries_in_flight_count_at_the_highest_cost_seen() {
        let g = RateLimitGate::new(Resource::Graphql, None);
        // 100 points above the reserve of 500.
        g.observe(&quota_headers(600, 600));
        g.charge(30);
        assert!(turn(&g).unwrap());
        assert!(turn(&g).unwrap());
        assert!(turn(&g).unwrap());
        // A fourth query of 30 points could spend the reserve.
        assert!(!turn(&g).unwrap());
    }

    /// Waits at `gate` like [`Transport::slot`], with no request slots,
    /// and returns when the request was sent.
    async fn send_through(gate: &RateLimitGate, spacing: Duration) -> Instant {
        let mut paced = false;
        loop {
            gate.ready(spacing, &mut paced).await.unwrap();
            if let Some((_, sent)) = gate.take_turn(spacing, &mut paced).unwrap() {
                drop(sent);
                return Instant::now();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_paced_during_the_recovery_is_not_overtaken_after_it() {
        const SPACING: Duration = Duration::from_millis(100);
        const PACING: Duration = Duration::from_millis(300);
        let gate = Arc::new(RateLimitGate::new(Resource::Graphql, None));
        let start = Instant::now();
        gate.pause(Duration::ZERO, PACING);
        // 50 ms before the pacing ends, one request goes and the next one
        // has to wait for the spacing, past the end.
        tokio::time::sleep_until((start + Duration::from_millis(250)).into()).await;
        send_through(&gate, SPACING).await;
        let g = gate.clone();
        let late = tokio::spawn(async move { send_through(&g, SPACING).await });
        // After the pacing, requests started later go one after another.
        tokio::time::sleep_until((start + PACING + Duration::from_millis(30)).into()).await;
        while start.elapsed() < PACING * 3 {
            send_through(&gate, SPACING).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let sent = late.await.unwrap();
        assert!(
            sent - start < PACING + SPACING + Duration::from_millis(50),
            "a request paced during the recovery was sent {:?} after it began",
            sent - start
        );
    }

    #[test]
    fn budgets_are_parsed_for_any_subset_of_the_rate_limits() {
        use crate::ApiBudget;
        let b: ApiBudget = "core=500,graphql=1000".parse().unwrap();
        assert_eq!(
            b,
            ApiBudget {
                core: Some(500),
                search: None,
                graphql: Some(1000),
            }
        );
        let b: ApiBudget = " search = 0 ".parse().unwrap();
        assert_eq!(b.search, Some(0));
        for bad in ["", "core", "core=x", "core=-1", "rest=1", "core=1,core=2"] {
            assert!(bad.parse::<ApiBudget>().is_err(), "{bad}");
        }
    }
}
