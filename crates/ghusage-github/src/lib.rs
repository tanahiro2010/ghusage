//! GitHub API access for ghusage: authentication, HTTP with pagination,
//! rate limits and retries, discovery via search, and normalization of
//! pull requests, issues, commits and checks into the core event model.

mod activity;
mod auth;
mod commit;
mod conditional;
mod gql;
mod http;
mod issue;
mod line_counts;
mod mergers;
mod pull_request;
mod queries;
mod repos;
mod repository;
mod search;
mod search_queue;
mod url;

use std::time::Duration;

use ghusage_core::coverage::CoverageStatus;
use ghusage_core::metrics::{LineCounts, PrDiff};
use ghusage_core::model::{
    ActivityEvent, Collection, Issue, PullRequest, Repository, ReviewThread,
};
use ghusage_core::time::Period;
use jiff::Timestamp;
use serde::Deserialize;

pub use activity::{Activity, ActivitySnapshot, InFlight};
pub use auth::{AuthError, Credentials, Secret, TokenSource, gh_cli_token, resolve_credentials};
pub use conditional::{ResponseChanges, ResponseScope, StoredResponse};
pub use http::ApiUsage;
pub use line_counts::CommitRef;
pub use url::{parse_commit_ref, parse_pr_url};

/// Most pull requests [`GitHubClient::fetch_pull_requests`] asks for in one
/// query.
pub const PULL_REQUEST_BATCH: usize = pull_request::BATCH;
/// Most issues [`GitHubClient::fetch_issues`] asks for in one query.
pub const ISSUE_BATCH: usize = issue::BATCH;
/// Most repositories [`GitHubClient::repositories`] asks for in one query.
pub const REPOSITORY_BATCH: usize = repository::BATCH;

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Settings for GitHub API endpoints, concurrency, retry, and response limits.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// REST base, default `https://api.github.com`.
    pub api_base: String,
    /// GraphQL endpoint, default `https://api.github.com/graphql`.
    pub graphql_url: String,
    /// Maximum concurrent requests (1..=16).
    pub concurrency: usize,
    /// Maximum attempts per request, including the first.
    pub max_attempts: u32,
    /// Timeout applied to each request.
    pub request_timeout: Duration,
    /// Longest single wait for a rate-limit reset before giving up.
    pub max_rate_limit_wait: Duration,
    /// Base delay for exponential backoff (tests use a tiny value).
    pub backoff_base: Duration,
    /// Maximum response body size accepted from the API.
    pub max_response_bytes: usize,
    /// User-Agent header sent with requests.
    pub user_agent: String,
    /// Whether requests may be sent. When `false`, every request fails with
    /// [`ApiError::NotAllowed`] before anything is sent.
    pub allow_requests: bool,
    /// The most of each rate limit the client may use.
    pub api_budget: ApiBudget,
    /// Where the client counts its requests; its own when `None`.
    pub usage: Option<std::sync::Arc<ApiUsage>>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            api_base: "https://api.github.com".into(),
            graphql_url: "https://api.github.com/graphql".into(),
            concurrency: 8,
            max_attempts: 5,
            request_timeout: Duration::from_secs(30),
            max_rate_limit_wait: Duration::from_mins(15),
            backoff_base: Duration::from_secs(1),
            max_response_bytes: 50 * 1024 * 1024,
            user_agent: concat!("ghusage/", env!("CARGO_PKG_VERSION")).into(),
            allow_requests: true,
            api_budget: ApiBudget::default(),
            usage: None,
        }
    }
}

/// The most of each GitHub rate limit one run may use (`--api-budget`).
///
/// Requests for `core` and `search`, points for `graphql`. Requests
/// answered with `304 Not Modified` are not counted, as GitHub does not
/// count them. A GraphQL query's cost is known only once it is answered,
/// so the queries in flight when the budget runs out can go past it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApiBudget {
    /// REST requests other than searches.
    pub core: Option<u64>,
    /// REST searches.
    pub search: Option<u64>,
    /// GraphQL points.
    pub graphql: Option<u64>,
}

impl ApiBudget {
    /// The budget of the rate limit named `resource`.
    #[must_use]
    pub fn of(&self, resource: &str) -> Option<u64> {
        match resource {
            "core" => self.core,
            "search" => self.search,
            "graphql" => self.graphql,
            _ => None,
        }
    }
}

impl std::str::FromStr for ApiBudget {
    type Err = String;

    /// Parses `core=N,search=N,graphql=N`, any subset in any order.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut budget = Self::default();
        for part in s.split(',') {
            let (name, value) = part
                .split_once('=')
                .ok_or_else(|| format!("expected RESOURCE=N, got `{part}`"))?;
            let name = name.trim();
            let value: u64 = value
                .trim()
                .parse()
                .map_err(|_| format!("`{value}` is not a whole number"))?;
            let slot = match name {
                "core" => &mut budget.core,
                "search" => &mut budget.search,
                "graphql" => &mut budget.graphql,
                _ => {
                    return Err(format!(
                        "unknown rate limit `{name}`; expected core, search or graphql"
                    ));
                }
            };
            if slot.replace(value).is_some() {
                return Err(format!("`{name}` is given more than once"));
            }
        }
        Ok(budget)
    }
}

/// Errors from the GitHub API. Messages never contain the token.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    /// GitHub rejected the credentials.
    #[error("GitHub rejected the credentials (HTTP 401)")]
    Unauthorized,
    /// The authenticated user lacks permission for the resource.
    #[error("access denied: {0}")]
    Forbidden(String),
    /// The resource does not exist or is not accessible.
    #[error("not found or not accessible: {0}")]
    NotFound(String),
    /// A GitHub API rate limit prevented the request.
    #[error("GitHub rate limit exceeded; resets at {reset_at:?}")]
    RateLimited {
        /// Time when the rate limit resets, when GitHub reported it.
        reset_at: Option<Timestamp>,
    },
    /// The request exceeded its configured timeout.
    #[error("request timed out after {attempts} attempt(s)")]
    Timeout {
        /// Number of attempts made before timing out.
        attempts: u32,
    },
    /// GitHub returned an unsuccessful HTTP status.
    #[error("GitHub API returned HTTP {status} after {attempts} attempt(s)")]
    Http {
        /// HTTP status returned by GitHub.
        status: u16,
        /// Number of attempts made.
        attempts: u32,
    },
    /// The request failed at the network layer.
    #[error("network error: {0}")]
    Network(String),
    /// The response could not be decoded or lacked required fields.
    #[error("unexpected API response: {0}")]
    InvalidResponse(String),
    /// The response body exceeded the configured limit.
    #[error("API response exceeded the size limit of {limit} bytes")]
    TooLarge {
        /// Configured maximum response size in bytes.
        limit: usize,
    },
    /// GitHub returned a GraphQL operation error.
    #[error("GraphQL error: {0}")]
    Graphql(String),
    /// Requests are not allowed for this client; nothing was sent.
    #[error("GitHub was not contacted: requests are not allowed without consent")]
    NotAllowed,
    /// The request was not sent: the rate limit's quota is down to the
    /// reserve kept for other tools, and does not reset soon.
    #[error(
        "stopped sending GitHub {resource} requests to keep {reserve} of the rate limit in reserve; it resets at {reset_at}"
    )]
    QuotaReserve {
        /// The rate limit: `core`, `search` or `graphql`.
        resource: &'static str,
        /// What is kept unspent.
        reserve: u64,
        /// When the quota resets.
        reset_at: Timestamp,
    },
    /// The request was not sent: the run's budget for the rate limit
    /// (`--api-budget`) is used up.
    #[error("stopped sending GitHub {resource} requests: the API budget of {budget} is used up")]
    BudgetSpent {
        /// The rate limit: `core`, `search` or `graphql`.
        resource: &'static str,
        /// The budget.
        budget: u64,
    },
}

impl ApiError {
    /// Whether the error means credentials are invalid (exit code 3).
    #[must_use]
    pub const fn is_auth(&self) -> bool {
        matches!(self, Self::Unauthorized)
    }

    /// Whether ghusage stopped sending requests of a rate limit to protect
    /// its quota. Every later request of it fails the same way, so a sync
    /// stops the phase instead of trying each item.
    #[must_use]
    pub const fn is_quota_stop(&self) -> bool {
        matches!(self, Self::QuotaReserve { .. } | Self::BudgetSpent { .. })
    }
}

/// Counters for API performance reporting.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ApiStats {
    /// Number of HTTP requests sent.
    pub requests: u64,
    /// Of those, REST requests other than searches (the `core` rate limit).
    pub core_requests: u64,
    /// Of those, REST searches (the `search` rate limit).
    pub search_requests: u64,
    /// Of those, GraphQL queries (the `graphql` rate limit, which counts
    /// points: see `graphql_points`).
    pub graphql_requests: u64,
    /// Number of retry attempts after the initial request.
    pub retries: u64,
    /// Number of waits caused by rate limits.
    pub rate_limit_waits: u64,
    /// Cumulative time spent in API requests, in milliseconds.
    pub total_api_time_ms: u64,
    /// Total response bytes received.
    pub bytes_received: u64,
    /// GraphQL rate-limit points used: the sum of the `rateLimit.cost` each
    /// GraphQL response reports.
    pub graphql_points: u64,
    /// Requests answered with `304 Not Modified`, whose stored response was
    /// reused. They are part of `requests` and do not count against the
    /// primary rate limit.
    pub not_modified: u64,
}

/// Identity of the authenticated GitHub account.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Viewer {
    /// GitHub node ID.
    pub id: String,
    /// GitHub login.
    pub login: String,
    /// OAuth scopes from `X-OAuth-Scopes`, when reported.
    pub scopes: Option<Vec<String>>,
}

/// Public identity information for a GitHub account.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UserInfo {
    /// GitHub node ID.
    pub id: String,
    /// GitHub login.
    pub login: String,
    /// Whether GitHub classifies the account as a bot.
    pub is_bot: bool,
}

/// Remaining quota and reset data for GitHub API resources.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RateLimitInfo {
    /// Remaining core REST requests.
    pub core_remaining: u64,
    /// Core REST request limit.
    pub core_limit: u64,
    /// Time the core REST quota resets.
    pub core_reset: Timestamp,
    /// Remaining search requests.
    pub search_remaining: u64,
    /// Search request limit.
    pub search_limit: u64,
    /// Remaining GraphQL points.
    pub graphql_remaining: u64,
    /// GraphQL point limit.
    pub graphql_limit: u64,
    /// Time the GraphQL quota resets.
    pub graphql_reset: Timestamp,
    /// Where the GraphQL quota comes from.
    pub graphql_source: GraphqlQuotaSource,
}

/// Where [`RateLimitInfo`] reads the GraphQL quota from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphqlQuotaSource {
    /// A GraphQL response: the latest one this client received, or a
    /// `rateLimit` query.
    Graphql,
    /// `GET /rate_limit`, used only when the GraphQL query failed. It can
    /// report far more points left than GraphQL responses do.
    RateLimit,
}

impl GraphqlQuotaSource {
    /// A short note for text output.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Graphql => "from GraphQL",
            Self::RateLimit => "from /rate_limit",
        }
    }
}

/// What is left of one rate limit, as the latest response of this client
/// reported it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RateLimitSnapshot {
    /// `core`, `search` or `graphql`.
    pub resource: &'static str,
    /// Requests (points for `graphql`) left until the reset.
    pub remaining: u64,
    /// Requests (points) per window.
    pub limit: u64,
    /// When the limit resets.
    pub reset_at: Timestamp,
}

/// Items plus how completely they were fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched<T> {
    /// Data returned by the fetch operation.
    pub items: T,
    /// Completeness of the fetch.
    pub status: CoverageStatus,
    /// Explanation when `status` is not complete.
    pub reason: Option<String>,
}

/// One commit authored by the searched user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRecord {
    /// Repository containing the commit.
    pub repository: Repository,
    /// A `CommitAuthored` event (`occurred_at` = committer date).
    pub event: ActivityEvent,
}

/// A repository with the time of its last push.
/// A repository found during discovery together with its last push time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushedRepository {
    /// Repository metadata.
    pub repository: Repository,
    /// Last push time, when GitHub reported it.
    pub pushed_at: Option<Timestamp>,
}

/// Repositories a commit search covers, by whether the commit author owns
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitSearchScope {
    /// Every repository.
    All,
    /// Repositories the author does not own (`-user:`).
    OthersRepositories,
    /// Repositories the author owns (`user:`).
    OwnRepositories,
}

/// Distinguishes search results representing issues from pull requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    /// Search result is a pull request.
    PullRequest,
    /// Search result is an issue.
    Issue,
}

/// A pull request or issue found by search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRef {
    /// GitHub node ID.
    pub node_id: String,
    /// Repository owner login.
    pub owner: String,
    /// Repository name.
    pub name: String,
    /// Issue or pull request number.
    pub number: u64,
    /// Whether the search result is an issue or pull request.
    pub kind: IssueKind,
    /// Last update time reported by GitHub.
    pub updated_at: Timestamp,
}

/// All data of one pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrBundle {
    /// Repository containing the pull request.
    pub repository: Repository,
    /// Current pull request snapshot.
    pub pull_request: PullRequest,
    /// Normalized pull request activity events.
    pub events: Vec<ActivityEvent>,
    /// Current review thread snapshots.
    pub threads: Vec<ReviewThread>,
    /// SHAs currently in the pull request.
    pub current_commit_shas: Vec<String>,
    /// Lines added and deleted by the pull request's commits, by SHA.
    pub commit_stats: Vec<(String, LineCounts)>,
    /// The pull request's base-to-head diff when fetched (a snapshot).
    pub diff: Option<PrDiff>,
    /// Parents of the commit a merged pull request was merged with: 2 for a
    /// merge commit (its commits reach the base branch unchanged), 1 for a
    /// squash or rebase merge (its changes reach it as new commits).
    pub merge_commit_parents: Option<u64>,
    /// Collections fetched completely (all pages).
    pub complete_collections: Vec<Collection>,
    /// Overall coverage of this pull request's internal activity.
    /// Overall completeness of the fetched pull request data.
    pub status: CoverageStatus,
    /// Notes explaining partial or unavailable data.
    pub notes: Vec<String>,
}

/// All data of one issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueBundle {
    /// Repository containing the issue.
    pub repository: Repository,
    /// Current issue snapshot.
    pub issue: Issue,
    /// `IssueOpened`, `IssueClosed`, `IssueReopened` events.
    pub events: Vec<ActivityEvent>,
    /// Completeness of the fetched issue data.
    pub status: CoverageStatus,
}

/// Client for GitHub REST and GraphQL APIs.
pub struct GitHubClient {
    transport: http::Transport,
}

impl std::fmt::Debug for GitHubClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubClient")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RestUserInfo {
    login: Option<String>,
    node_id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RateResource {
    limit: Option<u64>,
    remaining: Option<u64>,
    reset: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct GqlRateLimit {
    limit: Option<u64>,
    remaining: Option<u64>,
    reset_at: Option<String>,
}

impl GitHubClient {
    /// `credentials` is `None` only for unauthenticated public access.
    /// `config.concurrency` is clamped to 1..=16 and `config.max_attempts`
    /// to at least 1.
    pub fn new(credentials: Option<Credentials>, config: ClientConfig) -> Result<Self, ApiError> {
        Ok(Self {
            transport: http::Transport::new(credentials, config)?,
        })
    }

    /// Returns cumulative request statistics.
    pub fn stats(&self) -> ApiStats {
        self.transport.stats()
    }

    /// What is left of each rate limit this client got a response for.
    pub fn rate_limits(&self) -> Vec<RateLimitSnapshot> {
        self.transport.rate_limits()
    }

    /// Which stored responses this client can use: those fetched with the
    /// same credentials (by fingerprint, never the token) and `Accept`
    /// header.
    pub fn response_scope(&self) -> ResponseScope {
        ResponseScope {
            credential: self.transport.credential_fingerprint(),
            accept: conditional::ACCEPT.into(),
        }
    }

    /// The URL `GET /user` ([`Self::viewer`]) requests.
    pub fn viewer_url(&self) -> String {
        self.transport.rest_url(&["user"], &[]).into()
    }

    /// Starts sending `GET /user` conditionally with `response` (stored for
    /// [`Self::response_scope`] and [`Self::viewer_url`]) and storing its
    /// new response; no other request is. Replaces what was loaded before
    /// and drops the changes not taken yet.
    pub fn reuse_viewer_response(&self, response: Option<StoredResponse>) {
        let url = self.transport.rest_url(&["user"], &[]);
        self.transport.responses.load_only(&url, response);
    }

    /// Starts sending REST `GET` requests conditionally with `responses`
    /// (stored for [`Self::response_scope`]) and storing new responses that
    /// can be reused. Until this is called nothing else is sent
    /// conditionally. Adds to what was loaded before: what was loaded or
    /// answered already, and the changes not taken yet, are kept.
    pub fn reuse_responses(&self, responses: Vec<StoredResponse>) {
        self.transport.responses.load(responses);
    }

    /// Takes what changed in the stored responses since they were first
    /// loaded or last taken, for the caller to save.
    pub fn take_response_changes(&self) -> ResponseChanges {
        self.transport.responses.take_changes()
    }

    /// The requests in flight, shared so a progress display can watch them.
    pub fn activity(&self) -> std::sync::Arc<Activity> {
        std::sync::Arc::clone(&self.transport.activity)
    }

    /// The authenticated user (`GET /user`).
    pub async fn viewer(&self) -> Result<Viewer, ApiError> {
        let url = self.transport.rest_url(&["user"], &[]);
        let (value, headers) = self.transport.get_json(&url).await?;
        let user: RestUserInfo = serde_json::from_value(value)
            .map_err(|e| ApiError::InvalidResponse(format!("/user: {e}")))?;
        let scopes = headers
            .get("x-oauth-scopes")
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            });
        Ok(Viewer {
            id: user
                .node_id
                .ok_or_else(|| ApiError::InvalidResponse("/user is missing `node_id`".into()))?,
            login: user
                .login
                .ok_or_else(|| ApiError::InvalidResponse("/user is missing `login`".into()))?,
            scopes,
        })
    }

    /// A user by login (`GET /users/{login}`).
    pub async fn user(&self, login: &str) -> Result<UserInfo, ApiError> {
        let url = self.transport.rest_url(&["users", login], &[]);
        let (value, _) = self.transport.get_json(&url).await?;
        let user: RestUserInfo = serde_json::from_value(value)
            .map_err(|e| ApiError::InvalidResponse(format!("/users: {e}")))?;
        let login = user
            .login
            .ok_or_else(|| ApiError::InvalidResponse("user is missing `login`".into()))?;
        Ok(UserInfo {
            id: user
                .node_id
                .ok_or_else(|| ApiError::InvalidResponse("user is missing `node_id`".into()))?,
            is_bot: user.kind.as_deref() == Some("Bot") || login.ends_with("[bot]"),
            login,
        })
    }

    /// Fetches current rate-limit information for the API resources: core
    /// and search from `GET /rate_limit`, GraphQL from the latest GraphQL
    /// response of this client or, when there was none, a `rateLimit`
    /// query. `/rate_limit` can report far more GraphQL points left than
    /// GraphQL responses do, so it is used for GraphQL only when the query
    /// fails.
    pub async fn rate_limit(&self) -> Result<RateLimitInfo, ApiError> {
        let url = self.transport.rest_url(&["rate_limit"], &[]);
        let (value, _) = self.transport.get_json(&url).await?;
        let resources = value.get("resources").ok_or_else(|| {
            ApiError::InvalidResponse("/rate_limit is missing `resources`".into())
        })?;
        let get = |name: &str| -> RateResource { gql::from_value(resources.get(name)) };
        let core = get("core");
        let search = get("search");
        let reset = |r: &RateResource| {
            r.reset
                .and_then(|r| Timestamp::from_second(r).ok())
                .unwrap_or_else(Timestamp::now)
        };
        let (graphql, graphql_source) = match self.graphql_quota().await {
            Ok(quota) => (quota, GraphqlQuotaSource::Graphql),
            Err(e @ (ApiError::Unauthorized | ApiError::NotAllowed)) => return Err(e),
            Err(_) => {
                let graphql = get("graphql");
                let quota = RateLimitSnapshot {
                    resource: "graphql",
                    remaining: graphql.remaining.unwrap_or(0),
                    limit: graphql.limit.unwrap_or(0),
                    reset_at: reset(&graphql),
                };
                (quota, GraphqlQuotaSource::RateLimit)
            }
        };
        Ok(RateLimitInfo {
            core_remaining: core.remaining.unwrap_or(0),
            core_limit: core.limit.unwrap_or(0),
            core_reset: reset(&core),
            search_remaining: search.remaining.unwrap_or(0),
            search_limit: search.limit.unwrap_or(0),
            graphql_remaining: graphql.remaining,
            graphql_limit: graphql.limit,
            graphql_reset: graphql.reset_at,
            graphql_source,
        })
    }

    /// What is left of the GraphQL rate limit: as the latest GraphQL
    /// response reported it, or else from a `rateLimit` query.
    async fn graphql_quota(&self) -> Result<RateLimitSnapshot, ApiError> {
        if let Some(seen) = self
            .rate_limits()
            .into_iter()
            .find(|r| r.resource == "graphql")
        {
            return Ok(seen);
        }
        let resp = self
            .transport
            .graphql(queries::RATE_LIMIT, serde_json::json!({}))
            .await?;
        let Some(rate) = resp.data.as_ref().and_then(|d| d.get("rateLimit")) else {
            return Err(gql::failure(&resp.errors, "rateLimit"));
        };
        let rate: GqlRateLimit = gql::from_value(Some(rate));
        let missing = |f: &str| ApiError::InvalidResponse(format!("rateLimit is missing `{f}`"));
        Ok(RateLimitSnapshot {
            resource: "graphql",
            remaining: rate.remaining.ok_or_else(|| missing("remaining"))?,
            limit: rate.limit.ok_or_else(|| missing("limit"))?,
            reset_at: gql::time(&rate.reset_at).ok_or_else(|| missing("resetAt"))?,
        })
    }

    /// Commits authored by `author_login` with committer date in `period`
    /// via `GET /search/commits`. When a query exceeds 1000 results, the
    /// search continues with a new query from the committer date of the
    /// last result read; reports `Partial` when more than 1000 results may
    /// share one second or GitHub reports `incomplete_results`.
    pub async fn search_commits(
        &self,
        author_login: &str,
        period: Period,
        public_only: bool,
    ) -> Result<Fetched<Vec<CommitRecord>>, ApiError> {
        let scope = CommitSearchScope::All;
        self.search_commits_in(author_login, period, public_only, scope, &[])
            .await
    }

    /// [`Self::search_commits`] limited to the repositories of `scope`,
    /// leaving out those in `excluded` (`owner/name`) whose commits the
    /// caller already has. Only as many of them are left out, from the
    /// start of the list, as fit in the query; when GitHub rejects the
    /// query (HTTP 422), none are.
    pub async fn search_commits_in(
        &self,
        author_login: &str,
        period: Period,
        public_only: bool,
        scope: CommitSearchScope,
        excluded: &[String],
    ) -> Result<Fetched<Vec<CommitRecord>>, ApiError> {
        search::commits(
            &self.transport,
            author_login,
            period,
            public_only,
            scope,
            excluded,
        )
        .await
    }

    /// Repositories pushed to at or after `pushed_since`, newest push first.
    /// With `user` = `None` these are the authenticated user's repositories
    /// (`GET /user/repos`: owned, collaborator and organization member);
    /// otherwise the repositories `user` owns (`GET /users/{login}/repos`).
    /// Paging stops at the first repository last pushed before
    /// `pushed_since`.
    pub async fn pushed_repositories(
        &self,
        user: Option<&str>,
        pushed_since: Timestamp,
    ) -> Result<Vec<PushedRepository>, ApiError> {
        repos::pushed_repositories(&self.transport, user, pushed_since).await
    }

    /// Commits on the default branch of `repository` authored by
    /// `author_login` with committer date in `period`
    /// (`GET /repos/{owner}/{name}/commits`), normalized like commit search
    /// results so both deduplicate by repository and SHA. An empty
    /// repository yields no commits; other failures (e.g. 403/404) are
    /// errors for the caller to report.
    pub async fn default_branch_commits(
        &self,
        repository: &Repository,
        author_login: &str,
        period: Period,
    ) -> Result<Fetched<Vec<CommitRecord>>, ApiError> {
        repos::default_branch_commits(&self.transport, repository, author_login, period).await
    }

    /// Pull requests or issues matching `qualifiers` (e.g.
    /// `involves:octocat`) updated at or after `since` via
    /// `GET /search/issues`, splitting the period in halves when a query
    /// exceeds 1000 results, with the same completeness rules. The search
    /// has no upper bound: GitHub matches `updated:` against the current
    /// update time, so an item updated again while the search runs (for
    /// example while it waits for a rate limit) would otherwise drop out of
    /// it.
    pub async fn search_issues(
        &self,
        qualifiers: &str,
        kind: IssueKind,
        since: Timestamp,
        public_only: bool,
    ) -> Result<Fetched<Vec<IssueRef>>, ApiError> {
        search::issues(
            &self.transport,
            qualifiers,
            kind,
            since,
            public_only,
            |_| {},
        )
        .await
    }

    /// Like [`Self::search_issues`], and passes the results of each page
    /// not returned before to `on_page` as soon as the page and the pages
    /// before it have arrived, so they can be used before the search ends.
    pub async fn search_issues_by_page(
        &self,
        qualifiers: &str,
        kind: IssueKind,
        since: Timestamp,
        public_only: bool,
        on_page: impl FnMut(&[IssueRef]),
    ) -> Result<Fetched<Vec<IssueRef>>, ApiError> {
        search::issues(
            &self.transport,
            qualifiers,
            kind,
            since,
            public_only,
            on_page,
        )
        .await
    }

    /// Who merged each of the pull requests with GraphQL node ids `ids`, as
    /// `(node id, merger)`, through one small query per 100 pull requests.
    /// Pull requests that are not merged, or whose merger GitHub does not
    /// report, are left out; one GitHub does not return makes the result
    /// partial.
    pub async fn pull_request_mergers(
        &self,
        ids: &[String],
    ) -> Result<Fetched<Vec<(String, ghusage_core::model::Actor)>>, ApiError> {
        mergers::fetch(&self.transport, ids).await
    }

    /// Fetches a pull request with every page of commits, reviews, review
    /// threads and their comments, conversation comments, timeline items
    /// and check runs of the head commit (GraphQL), plus the head commit's
    /// commit statuses when it has any (REST). Check runs that do not fit in
    /// the pull request query are fetched over REST.
    pub async fn fetch_pull_request(
        &self,
        owner: &str,
        name: &str,
        number: u64,
    ) -> Result<PrBundle, ApiError> {
        pull_request::fetch(&self.transport, owner, name, number).await
    }

    /// Fetches pull requests (`owner`, `name`, `number`) like
    /// [`Self::fetch_pull_request`], asking for up to
    /// [`PULL_REQUEST_BATCH`] of them in one query. Results are in the order
    /// of `prs`. When a batched response cannot be attributed to single pull
    /// requests (a failed request, an error without a path, a pull request
    /// left out without an error), the pull requests concerned are fetched
    /// again one by one; rejected credentials and exhausted rate limits fail
    /// all of them.
    pub async fn fetch_pull_requests(
        &self,
        prs: &[(&str, &str, u64)],
    ) -> Vec<Result<PrBundle, ApiError>> {
        pull_request::fetch_many(&self.transport, prs).await
    }

    /// Fetches an issue with its open/close/reopen history (GraphQL).
    /// Fails with `InvalidResponse` when the number belongs to a pull request.
    pub async fn fetch_issue(
        &self,
        owner: &str,
        name: &str,
        number: u64,
    ) -> Result<IssueBundle, ApiError> {
        issue::fetch(&self.transport, owner, name, number).await
    }

    /// Fetches each issue of `issues` (owner, name, number) as
    /// [`Self::fetch_issue`] does, up to [`ISSUE_BATCH`] of them in one
    /// query, in the order of `issues`. Batched responses that cannot be
    /// attributed to single issues are handled as in
    /// [`Self::fetch_pull_requests`].
    pub async fn fetch_issues(
        &self,
        issues: &[(&str, &str, u64)],
    ) -> Vec<Result<IssueBundle, ApiError>> {
        issue::fetch_many(&self.transport, issues).await
    }

    /// Fetches one commit with its message, people, parents, totals and
    /// every page of its changed files with their diffs
    /// (`GET /repos/{owner}/{name}/commits/{sha}`). `sha` may be abbreviated.
    /// The repository's visibility is not part of the response and is left
    /// `Unknown`. A missing commit is `NotFound`.
    pub async fn fetch_commit(
        &self,
        owner: &str,
        name: &str,
        sha: &str,
    ) -> Result<ghusage_core::commit::CommitDetail, ApiError> {
        commit::fetch(&self.transport, owner, name, sha).await
    }

    /// Lines added and deleted by each commit, fetched in batches of up to
    /// 100 commits per GraphQL query. `None` for a commit GitHub did not
    /// return.
    pub async fn commit_line_counts(
        &self,
        commits: &[CommitRef],
    ) -> Result<Vec<(CommitRef, Option<LineCounts>)>, ApiError> {
        line_counts::fetch(&self.transport, commits).await
    }

    /// Repository metadata by owner and name.
    pub async fn repository(&self, owner: &str, name: &str) -> Result<Repository, ApiError> {
        repository::fetch(&self.transport, owner, name).await
    }

    /// Metadata of each repository of `repos` (owner and name), up to
    /// [`REPOSITORY_BATCH`] of them in one query, in the order of `repos`.
    /// Batched responses that cannot be attributed to single repositories
    /// are handled as in [`Self::fetch_pull_requests`].
    pub async fn repositories(&self, repos: &[(&str, &str)]) -> Vec<Result<Repository, ApiError>> {
        repository::fetch_many(&self.transport, repos).await
    }
}
