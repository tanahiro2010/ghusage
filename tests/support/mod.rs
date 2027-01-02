//! Shared helpers for end-to-end tests: an isolated `ghusage` process, a
//! mocked GitHub API (REST + GraphQL) and fixture builders whose JSON shapes
//! mirror what GitHub returns.
//!
//! The default fixture ("the world") is described in [`World::base`]; tests
//! derive expectations from that description, not from the implementation.

#![expect(
    dead_code,
    reason = "shared fixtures are only used by some integration test targets"
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{
    body_partial_json, body_string_contains, method, path, query_param, query_param_contains,
};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// A recognizable fake token; it must never appear in any output.
pub(crate) const SENTINEL_TOKEN: &str = "ghp_sentinelTOKENvalue1234567890abcdef";

/// The authenticated user whose activity is analyzed.
pub(crate) const ME: &str = "me";
pub(crate) const ME_ID: &str = "U_me";

/// A second account, with its own activity in [`World::other`].
pub(crate) const OTHER: &str = "other";
pub(crate) const OTHER_ID: &str = "U_other";

/// The fixed analysis period used by most tests: Monday 2024-03-04 through
/// Sunday 2024-03-10 (both days included), in UTC.
pub(crate) const SINCE: &str = "2024-03-04";
pub(crate) const UNTIL: &str = "2024-03-10";

pub(crate) const WIDGET_ID: &str = "R_widget";
pub(crate) const DOTFILES_ID: &str = "R_dotfiles";
pub(crate) const SECRET_ID: &str = "R_secret";

// ---------------------------------------------------------------------------
// Process helpers
// ---------------------------------------------------------------------------

/// Result of one `ghusage` invocation.
#[derive(Debug, Clone)]
pub(crate) struct Run {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: Vec<u8>,
}

impl Run {
    fn from_output(o: Output) -> Self {
        Self {
            code: o.status.code(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            stdout_bytes: o.stdout,
        }
    }

    pub(crate) fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not JSON ({e})\nstdout: {}\nstderr: {}",
                self.stdout, self.stderr
            )
        })
    }

    /// Asserts the exit code and returns `self` for chaining.
    #[track_caller]
    pub(crate) fn expect_code(&self, code: i32) -> &Self {
        assert_eq!(
            self.code,
            Some(code),
            "unexpected exit code\nstdout: {}\nstderr: {}",
            self.stdout,
            self.stderr
        );
        self
    }

    pub(crate) fn all_output(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }

    /// Fails if a panic message or the token shows up anywhere.
    #[track_caller]
    pub(crate) fn assert_clean(&self) {
        let all = self.all_output();
        assert!(!all.contains("panicked"), "process panicked: {all}");
        assert!(!all.contains("RUST_BACKTRACE"), "process panicked: {all}");
        assert!(!all.contains(SENTINEL_TOKEN), "token leaked: {all}");
        assert!(!all.contains("sentinelTOKEN"), "token leaked: {all}");
    }
}

/// An isolated data directory plus the API endpoint the binary talks to.
pub(crate) struct Env {
    pub dir: tempfile::TempDir,
    pub api_url: String,
}

impl Env {
    pub(crate) fn new(server: &MockServer) -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            api_url: server.uri(),
        }
    }

    pub(crate) fn data_dir(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn db_path(&self) -> PathBuf {
        self.dir.path().join("ghusage.db")
    }

    /// A command isolated from the developer's environment: private data
    /// directory, only the sentinel token, no `gh` on PATH, UTC.
    pub(crate) fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(bin());
        self.configure(&mut c);
        c.args(args);
        c
    }

    /// Applies the isolated environment to any command (e.g. a wrapper
    /// shell that then executes `ghusage`). Use of the GitHub API is
    /// allowed through `GHUSAGE_ALLOW_SYNC`; consent tests remove it.
    pub(crate) fn configure(&self, c: &mut Command) {
        c.env_clear();
        keep_system_env(c);
        c.env("PATH", self.dir.path().join("no-bin"))
            .env("GHUSAGE_DATA_DIR", self.dir.path())
            .env("TZ", "UTC")
            .env("GHUSAGE_BACKOFF_MS", "1")
            .env("GH_TOKEN", SENTINEL_TOKEN)
            .env("GHUSAGE_API_URL", &self.api_url)
            .env("NO_COLOR", "1")
            .env("GHUSAGE_ALLOW_SYNC", "1")
            .stdin(Stdio::null());
    }

    /// Runs an arbitrary prepared command to completion.
    pub(crate) async fn run_command(&self, mut c: Command) -> Run {
        tokio::task::spawn_blocking(move || Run::from_output(c.output().unwrap()))
            .await
            .unwrap()
    }

    /// Runs a command that must exit by itself within `limit`; otherwise
    /// the process is killed and the test fails instead of hanging.
    pub(crate) async fn run_command_within(&self, mut c: Command, limit: Duration) -> Run {
        tokio::task::spawn_blocking(move || {
            let mut child = c
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let read = |mut pipe: Box<dyn std::io::Read + Send>| {
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    pipe.read_to_end(&mut bytes).unwrap();
                    bytes
                })
            };
            let stdout = read(Box::new(child.stdout.take().unwrap()));
            let stderr = read(Box::new(child.stderr.take().unwrap()));
            let start = std::time::Instant::now();
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if start.elapsed() > limit {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    let stderr = String::from_utf8_lossy(&stderr.join().unwrap()).into_owned();
                    panic!("{c:?} was still running after {limit:?}\nstderr: {stderr}");
                }
                std::thread::sleep(Duration::from_millis(25));
            };
            Run::from_output(Output {
                status,
                stdout: stdout.join().unwrap(),
                stderr: stderr.join().unwrap(),
            })
        })
        .await
        .unwrap()
    }

    /// Runs `ghusage` to completion on a blocking thread.
    pub(crate) async fn run(&self, args: &[&str]) -> Run {
        let mut c = self.command(args);
        tokio::task::spawn_blocking(move || Run::from_output(c.output().unwrap()))
            .await
            .unwrap()
    }

    /// `sync` over the standard period.
    pub(crate) async fn sync(&self, extra: &[&str]) -> Run {
        let mut args = vec![
            "sync", "--since", SINCE, "--until", UNTIL, "--format", "json",
        ];
        args.extend_from_slice(extra);
        self.run(&args).await
    }

    /// An offline JSON report over the standard period.
    pub(crate) async fn offline_json(&self, cmd: &[&str]) -> Run {
        let mut args: Vec<&str> = cmd.to_vec();
        args.extend_from_slice(&[
            "--since",
            SINCE,
            "--until",
            UNTIL,
            "--offline",
            "--format",
            "json",
        ]);
        self.run(&args).await
    }
}

pub(crate) fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ghusage"))
}

/// Polls `cond` until it is true or `timeout` elapses.
pub(crate) async fn wait_until<F, Fut>(timeout: Duration, mut cond: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if cond().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

// ---------------------------------------------------------------------------
// Request inspection
// ---------------------------------------------------------------------------

/// Stores consent for the API of `env` and the credential `source`, given
/// for `account` (login, node ID) when set.
pub(crate) fn write_consent(env: &Env, source: &str, account: Option<(&str, &str)>) {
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

pub(crate) async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap_or_default()
}

pub(crate) fn body_str(r: &Request) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

/// Number of `PullRequestDetail` queries for pull request `number`.
pub(crate) fn pr_detail_requests(reqs: &[Request], number: u64) -> usize {
    reqs.iter()
        .filter(|r| r.url.path() == "/graphql")
        .filter(|r| {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            v["query"]
                .as_str()
                .is_some_and(|q| q.contains("query PullRequestDetail"))
                && v["variables"]["number"].as_u64() == Some(number)
        })
        .count()
}

pub(crate) fn all_pr_detail_requests(reqs: &[Request]) -> usize {
    reqs.iter()
        .filter(|r| r.url.path() == "/graphql" && body_str(r).contains("query PullRequestDetail"))
        .count()
}

// ---------------------------------------------------------------------------
// REST fixtures
// ---------------------------------------------------------------------------

pub(crate) fn rest_user(login: &str, node_id: &str, kind: &str) -> Value {
    json!({
        "login": login,
        "id": 1000,
        "node_id": node_id,
        "avatar_url": "https://avatars.githubusercontent.com/u/1000?v=4",
        "gravatar_id": "",
        "url": format!("https://api.github.com/users/{login}"),
        "html_url": format!("https://github.com/{login}"),
        "type": kind,
        "user_view_type": "public",
        "site_admin": false
    })
}

pub(crate) fn rest_repo(
    node_id: &str,
    owner: &str,
    owner_type: &str,
    name: &str,
    private: bool,
) -> Value {
    json!({
        "id": 4242,
        "node_id": node_id,
        "name": name,
        "full_name": format!("{owner}/{name}"),
        "private": private,
        "owner": rest_user(owner, &format!("{owner}_node"), owner_type),
        "html_url": format!("https://github.com/{owner}/{name}"),
        "description": null,
        "fork": false,
        "url": format!("https://api.github.com/repos/{owner}/{name}"),
        "commits_url": format!("https://api.github.com/repos/{owner}/{name}/commits{{/sha}}")
    })
}

/// A 40-character hex SHA derived from `n`.
pub(crate) fn sha(n: u64) -> String {
    format!("{n:040x}")
}

/// Author of a commit search result: `(login, node_id, type)` or nobody.
pub(crate) type RestAuthor<'a> = Option<(&'a str, &'a str, &'a str)>;

/// One item of `GET /search/commits`.
pub(crate) fn search_commit(
    repo: &Value,
    sha: &str,
    author: RestAuthor<'_>,
    committer_date: &str,
    parents: usize,
) -> Value {
    let full = repo["full_name"].as_str().unwrap();
    let parents: Vec<Value> = (0..parents)
        .map(|i| {
            let p = self::sha(9000 + i as u64);
            json!({
                "url": format!("https://api.github.com/repos/{full}/commits/{p}"),
                "html_url": format!("https://github.com/{full}/commit/{p}"),
                "sha": p
            })
        })
        .collect();
    json!({
        "url": format!("https://api.github.com/repos/{full}/commits/{sha}"),
        "sha": sha,
        "node_id": format!("C_{sha}"),
        "html_url": format!("https://github.com/{full}/commit/{sha}"),
        "comments_url": format!("https://api.github.com/repos/{full}/commits/{sha}/comments"),
        "commit": {
            "url": format!("https://api.github.com/repos/{full}/git/commits/{sha}"),
            "author": { "date": committer_date, "name": "Author", "email": "author@example.com" },
            "committer": { "date": committer_date, "name": "GitHub", "email": "noreply@github.com" },
            "message": "Change things",
            "tree": { "url": "https://api.github.com/repos/x/y/git/trees/abc", "sha": "abc" },
            "comment_count": 0
        },
        "author": author.map(|(l, id, kind)| rest_user(l, id, kind)),
        "committer": rest_user("web-flow", "MDQ6VXNlcjE5ODY0NDQ3", "User"),
        "parents": parents,
        "repository": repo,
        "score": 1.0
    })
}

/// One item of `GET /repos/{owner}/{name}/commits`: the same shape as a
/// commit search result without `repository` and `score`.
pub(crate) fn list_commit(
    repo: &Value,
    sha: &str,
    author: RestAuthor<'_>,
    committer_date: &str,
    parents: usize,
) -> Value {
    let mut v = search_commit(repo, sha, author, committer_date, parents);
    let obj = v.as_object_mut().unwrap();
    obj.remove("repository");
    obj.remove("score");
    v
}

/// A repository of `GET /user/repos`: the REST repository object with the
/// viewer's permissions and the time of the last push.
pub(crate) fn listed_repo(rest: &Value, permission: &str, pushed_at: &str) -> Value {
    let level = |l: &str| {
        let order = ["pull", "triage", "push", "maintain", "admin"];
        let have = order.iter().position(|x| *x == permission).unwrap();
        order.iter().position(|x| *x == l).unwrap() <= have
    };
    let mut v = rest.clone();
    v["pushed_at"] = json!(pushed_at);
    v["visibility"] = json!(if v["private"] == true {
        "private"
    } else {
        "public"
    });
    v["permissions"] = json!({
        "admin": level("admin"), "maintain": level("maintain"), "push": level("push"),
        "triage": level("triage"), "pull": level("pull")
    });
    v
}

pub(crate) fn search_page(items: Vec<Value>) -> Value {
    json!({ "total_count": items.len(), "incomplete_results": false, "items": items })
}

/// One item of `GET /search/issues`.
pub(crate) fn search_issue(
    owner: &str,
    name: &str,
    number: u64,
    node_id: &str,
    is_pr: bool,
    updated_at: &str,
) -> Value {
    let mut v = json!({
        "url": format!("https://api.github.com/repos/{owner}/{name}/issues/{number}"),
        "repository_url": format!("https://api.github.com/repos/{owner}/{name}"),
        "html_url": format!("https://github.com/{owner}/{name}/issues/{number}"),
        "id": number * 10,
        "node_id": node_id,
        "number": number,
        "title": "Something",
        "user": rest_user("alice", "U_alice", "User"),
        "labels": [],
        "state": "open",
        "locked": false,
        "comments": 0,
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": updated_at,
        "closed_at": null,
        "author_association": "OWNER",
        "draft": false,
        "body": null,
        "score": 1.0
    });
    if is_pr {
        v["pull_request"] = json!({
            "url": format!("https://api.github.com/repos/{owner}/{name}/pulls/{number}"),
            "html_url": format!("https://github.com/{owner}/{name}/pull/{number}"),
            "diff_url": format!("https://github.com/{owner}/{name}/pull/{number}.diff"),
            "patch_url": format!("https://github.com/{owner}/{name}/pull/{number}.patch"),
            "merged_at": null
        });
        v["html_url"] = json!(format!("https://github.com/{owner}/{name}/pull/{number}"));
    }
    v
}

pub(crate) fn check_run(
    node_id: &str,
    head: &str,
    name: &str,
    conclusion: &str,
    at: &str,
) -> Value {
    json!({
        "id": 1, "node_id": node_id, "head_sha": head, "name": name, "status": "completed",
        "conclusion": conclusion, "started_at": at, "completed_at": at,
        "html_url": "https://github.com/acme/widget/actions/runs/1/job/1",
        "check_suite": { "id": 901 },
        "app": { "id": 15368, "slug": "github-actions", "node_id": "MDM6QXBwMTUzNjg=", "name": "GitHub Actions",
                 "owner": rest_user("github", "O_github", "Organization") },
        "output": { "title": null, "summary": null }
    })
}

// ---------------------------------------------------------------------------
// GraphQL fixtures
// ---------------------------------------------------------------------------

pub(crate) fn gql_actor(typename: &str, login: &str, id: &str) -> Value {
    json!({ "__typename": typename, "login": login, "id": id })
}

pub(crate) fn user(login: &str) -> Value {
    gql_actor("User", login, &format!("U_{login}"))
}

pub(crate) fn bot(login: &str) -> Value {
    gql_actor("Bot", login, &format!("BOT_{login}"))
}

/// The `checkSuites` connection of a head commit in the pull request query
/// carrying the same check runs as the REST `check-runs` fixtures: one suite
/// per `check_suite.id` with the suite's app, enum values in upper case and
/// the REST `html_url` as the run's `permalink`.
pub(crate) fn gql_check_suites(runs: &[Value]) -> Value {
    let mut suites: Vec<(Value, Value, Vec<Value>)> = Vec::new();
    for r in runs {
        let id = r["check_suite"]["id"].clone();
        let run = json!({
            "id": r["node_id"],
            "name": r["name"],
            "status": r["status"].as_str().map(str::to_ascii_uppercase),
            "conclusion": r["conclusion"].as_str().map(str::to_ascii_uppercase),
            "startedAt": r["started_at"],
            "completedAt": r["completed_at"],
            "permalink": r["html_url"],
        });
        if let Some((_, _, list)) = suites.iter_mut().find(|(s, _, _)| *s == id) {
            list.push(run);
        } else {
            let app = if r["app"].is_null() {
                Value::Null
            } else {
                json!({ "id": r["app"]["node_id"], "slug": r["app"]["slug"] })
            };
            suites.push((id, app, vec![run]));
        }
    }
    let nodes = suites
        .into_iter()
        .map(|(id, app, runs)| json!({ "databaseId": id, "app": app, "checkRuns": connection(runs) }))
        .collect();
    connection(nodes)
}

pub(crate) fn page_info(has_next: bool, cursor: Option<&str>) -> Value {
    json!({ "hasNextPage": has_next, "endCursor": cursor })
}

pub(crate) fn connection(nodes: Vec<Value>) -> Value {
    json!({ "pageInfo": page_info(false, Some("end")), "nodes": nodes })
}

pub(crate) fn gql_repo(
    id: &str,
    owner: Value,
    name: &str,
    visibility: &str,
    permission: &str,
) -> Value {
    let login = owner["login"].as_str().unwrap().to_string();
    json!({
        "id": id,
        "name": name,
        "url": format!("https://github.com/{login}/{name}"),
        "visibility": visibility,
        "isFork": false,
        "viewerPermission": permission,
        "owner": owner
    })
}

/// Commit author for a pull request commit: `(login, id)` or no linked user.
pub(crate) type GitUser<'a> = Option<(&'a str, &'a str)>;

pub(crate) fn pr_commit(
    repo: &str,
    number: u64,
    oid: &str,
    author: GitUser<'_>,
    committed: &str,
) -> Value {
    let user = match author {
        Some((login, id)) => json!({ "user": { "id": id, "login": login } }),
        None => json!({ "user": null }),
    };
    json!({
        "url": format!("https://github.com/{repo}/pull/{number}/commits/{oid}"),
        "commit": {
            "oid": oid,
            "committedDate": committed,
            "authoredDate": committed,
            "url": format!("https://github.com/{repo}/commit/{oid}"),
            "parents": { "totalCount": 1 },
            "author": user,
            "committer": user
        }
    })
}

pub(crate) fn review(
    id: &str,
    state: &str,
    body: &str,
    submitted_at: &str,
    author: Value,
    comments: Vec<Value>,
) -> Value {
    json!({
        "id": id,
        "state": state,
        "body": body,
        "submittedAt": submitted_at,
        "url": format!("https://github.com/acme/widget/pull/1#pullrequestreview-{id}"),
        "author": author,
        "comments": { "nodes": comments }
    })
}

pub(crate) fn review_comment(
    id: &str,
    author: Value,
    created_at: &str,
    review_id: &str,
    reply_to: Option<&str>,
) -> Value {
    json!({
        "id": id,
        "state": "SUBMITTED",
        "createdAt": created_at,
        "lastEditedAt": null,
        "url": format!("https://github.com/acme/widget/pull/1#discussion_{id}"),
        "author": author,
        "replyTo": reply_to.map(|r| json!({ "id": r })),
        "pullRequestReview": { "id": review_id }
    })
}

pub(crate) fn thread(id: &str, resolved: bool, comments: Vec<Value>) -> Value {
    let n = comments.len();
    json!({
        "id": id,
        "isResolved": resolved,
        "isOutdated": false,
        "path": "src/lib.rs",
        "resolvedBy": null,
        "comments": {
            "totalCount": n,
            "pageInfo": page_info(false, Some("end")),
            "nodes": comments
        }
    })
}

pub(crate) fn issue_comment(
    id: &str,
    author: Value,
    created_at: &str,
    edited: Option<&str>,
) -> Value {
    json!({
        "id": id,
        "createdAt": created_at,
        "lastEditedAt": edited,
        "url": format!("https://github.com/acme/widget/pull/1#issuecomment-{id}"),
        "author": author
    })
}

pub(crate) fn tl(typename: &str, id: &str, created_at: &str, actor: Value, extra: Value) -> Value {
    let mut v =
        json!({ "__typename": typename, "id": id, "createdAt": created_at, "actor": actor });
    if let (Some(obj), Some(extra)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in extra {
            obj.insert(k.clone(), val.clone());
        }
    }
    v
}

// ---------------------------------------------------------------------------
// The mocked world
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct RepoFixture {
    pub owner: String,
    pub name: String,
    /// GraphQL `RepositoryFields`.
    pub gql: Value,
    /// REST repository object embedded in commit search results.
    pub rest: Value,
    /// Item of `GET /user/repos` (with permissions and `pushed_at`).
    pub listed: Value,
    /// My commits on the default branch (`GET /repos/{owner}/{name}/commits`).
    pub default_branch: Vec<Value>,
}

#[derive(Debug, Clone)]
pub(crate) struct PrFixture {
    pub owner: String,
    pub name: String,
    pub number: u64,
    pub node_id: String,
    /// `updated_at` reported by search.
    pub updated_at: String,
    /// The `pullRequest` GraphQL object.
    pub gql: Value,
    pub check_runs: Vec<Value>,
    /// Found by `reviewed-by:` as well as `involves:`.
    pub reviewed_by_me: bool,
}

impl PrFixture {
    pub(crate) fn head(&self) -> String {
        self.gql["headRefOid"].as_str().unwrap().to_string()
    }

    pub(crate) fn url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.owner, self.name, self.number
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IssueFixture {
    pub owner: String,
    pub name: String,
    pub number: u64,
    pub node_id: String,
    pub updated_at: String,
    /// The `issueOrPullRequest` GraphQL object.
    pub gql: Value,
}

/// A GitHub user a token can belong to.
#[derive(Debug, Clone)]
pub(crate) struct Account {
    pub login: String,
    pub id: u64,
    pub node_id: String,
    pub name: String,
}

impl Account {
    pub(crate) fn me() -> Self {
        Self {
            login: ME.into(),
            id: 1,
            node_id: ME_ID.into(),
            name: "Me".into(),
        }
    }

    pub(crate) fn other() -> Self {
        Self {
            login: OTHER.into(),
            id: 2,
            node_id: OTHER_ID.into(),
            name: "Other".into(),
        }
    }

    /// The account as `GET /user` returns it.
    pub(crate) fn rest(&self) -> Value {
        json!({
            "login": self.login, "id": self.id, "node_id": self.node_id,
            "type": "User", "name": self.name
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct World {
    /// The account whose activity this is: searches and default-branch
    /// commit listings answer for its login.
    pub account: Account,
    pub repos: Vec<RepoFixture>,
    pub commits: Vec<Value>,
    pub prs: Vec<PrFixture>,
    pub issues: Vec<IssueFixture>,
}

pub(crate) fn widget() -> RepoFixture {
    RepoFixture {
        owner: "acme".into(),
        name: "widget".into(),
        gql: gql_repo(
            WIDGET_ID,
            gql_actor("Organization", "acme", "O_acme"),
            "widget",
            "PUBLIC",
            "WRITE",
        ),
        rest: rest_repo(WIDGET_ID, "acme", "Organization", "widget", false),
        listed: listed_repo(
            &rest_repo(WIDGET_ID, "acme", "Organization", "widget", false),
            "push",
            "2024-03-08T09:00:00Z",
        ),
        default_branch: vec![],
    }
}

pub(crate) fn dotfiles() -> RepoFixture {
    RepoFixture {
        owner: ME.into(),
        name: "dotfiles".into(),
        gql: gql_repo(DOTFILES_ID, user(ME), "dotfiles", "PUBLIC", "ADMIN"),
        rest: rest_repo(DOTFILES_ID, ME, "User", "dotfiles", false),
        listed: listed_repo(
            &rest_repo(DOTFILES_ID, ME, "User", "dotfiles", false),
            "admin",
            "2024-03-08T00:00:00Z",
        ),
        default_branch: vec![],
    }
}

pub(crate) fn secret() -> RepoFixture {
    RepoFixture {
        owner: "acme".into(),
        name: "secret".into(),
        gql: gql_repo(
            SECRET_ID,
            gql_actor("Organization", "acme", "O_acme"),
            "secret",
            "PRIVATE",
            "READ",
        ),
        rest: rest_repo(SECRET_ID, "acme", "Organization", "secret", true),
        listed: listed_repo(
            &rest_repo(SECRET_ID, "acme", "Organization", "secret", true),
            "pull",
            "2024-03-05T00:00:00Z",
        ),
        default_branch: vec![],
    }
}

/// Pull request acme/widget#10 by me (open in the base world).
///
/// - opened 2024-03-04T09:00Z by me; review requested from bob at 09:05
/// - commits: sha 11 (me, 03-04 08:30), sha 12 (me, 03-05 09:30),
///   sha 13 (dependabot[bot], 03-05 10:00), sha 14 (no linked user,
///   03-05 11:00, head)
/// - reviews: bob APPROVED 03-06 10:00 (no body); carol `CHANGES_REQUESTED`
///   03-05 14:00 with body "Please fix" and inline comment `PRRC_A1`
///   (03-05 13:59); my COMMENTED review 03-05 15:00 without body that only
///   contains my reply `PRRC_A2` in carol's thread
/// - conversation comments: `IC_A1` me 03-04 10:30, `IC_A2` bob 03-04 11:00,
///   `IC_A3` github-actions bot 03-04 11:05
/// - one successful check run on the head commit, completed 03-05 11:10
pub(crate) fn pr_a() -> PrFixture {
    let repo = "acme/widget";
    let carol_c = review_comment(
        "PRRC_A1",
        user("carol"),
        "2024-03-05T13:59:00Z",
        "PRR_A2",
        None,
    );
    let my_reply = review_comment(
        "PRRC_A2",
        user(ME),
        "2024-03-05T15:00:00Z",
        "PRR_A3",
        Some("PRRC_A1"),
    );
    PrFixture {
        owner: "acme".into(),
        name: "widget".into(),
        number: 10,
        node_id: "PR_A".into(),
        updated_at: "2024-03-06T12:00:00Z".into(),
        reviewed_by_me: false,
        check_runs: vec![check_run(
            "CR_A1",
            &sha(14),
            "build",
            "success",
            "2024-03-05T11:10:00Z",
        )],
        gql: json!({
            "id": "PR_A",
            "number": 10,
            "title": "Add widget",
            "url": "https://github.com/acme/widget/pull/10",
            "state": "OPEN",
            "isDraft": false,
            "createdAt": "2024-03-04T09:00:00Z",
            "updatedAt": "2024-03-06T12:00:00Z",
            "closedAt": null,
            "mergedAt": null,
            "headRefOid": sha(14),
            "author": user(ME),
            "mergedBy": null,
            "headCommit": { "nodes": [ { "commit": { "oid": sha(14), "statusCheckRollup": { "state": "SUCCESS" } } } ] },
            "commits": connection(vec![
                pr_commit(repo, 10, &sha(11), Some((ME, ME_ID)), "2024-03-04T08:30:00Z"),
                pr_commit(repo, 10, &sha(12), Some((ME, ME_ID)), "2024-03-05T09:30:00Z"),
                pr_commit(repo, 10, &sha(13), Some(("dependabot[bot]", "BOT_dependabot")), "2024-03-05T10:00:00Z"),
                pr_commit(repo, 10, &sha(14), None, "2024-03-05T11:00:00Z"),
            ]),
            "reviews": connection(vec![
                review("PRR_A1", "APPROVED", "", "2024-03-06T10:00:00Z", user("bob"), vec![]),
                review("PRR_A2", "CHANGES_REQUESTED", "Please fix", "2024-03-05T14:00:00Z", user("carol"), vec![carol_c.clone()]),
                review("PRR_A3", "COMMENTED", "", "2024-03-05T15:00:00Z", user(ME), vec![my_reply.clone()]),
            ]),
            "reviewThreads": connection(vec![thread("PRRT_A1", false, vec![carol_c, my_reply])]),
            "comments": connection(vec![
                issue_comment("IC_A1", user(ME), "2024-03-04T10:30:00Z", None),
                issue_comment("IC_A2", user("bob"), "2024-03-04T11:00:00Z", None),
                issue_comment("IC_A3", bot("github-actions"), "2024-03-04T11:05:00Z", None),
            ]),
            "timelineItems": connection(vec![
                tl("ReviewRequestedEvent", "RRE_A1", "2024-03-04T09:05:00Z", user(ME), json!({ "requestedReviewer": { "login": "bob" } })),
            ])
        }),
    }
}

/// Pull request me/dotfiles#3 by me: opened 2024-03-06T08:00Z, one commit
/// by me (sha 21, 03-06 07:50), merged and closed by me at 03-06 09:00.
pub(crate) fn pr_b() -> PrFixture {
    PrFixture {
        owner: ME.into(),
        name: "dotfiles".into(),
        number: 3,
        node_id: "PR_B".into(),
        updated_at: "2024-03-06T09:00:00Z".into(),
        reviewed_by_me: false,
        check_runs: vec![],
        gql: json!({
            "id": "PR_B",
            "number": 3,
            "title": "Tidy shell config",
            "url": "https://github.com/me/dotfiles/pull/3",
            "state": "MERGED",
            "isDraft": false,
            "createdAt": "2024-03-06T08:00:00Z",
            "updatedAt": "2024-03-06T09:00:00Z",
            "closedAt": "2024-03-06T09:00:00Z",
            "mergedAt": "2024-03-06T09:00:00Z",
            "headRefOid": sha(21),
            "author": user(ME),
            "mergedBy": user(ME),
            "headCommit": { "nodes": [ { "commit": { "oid": sha(21), "statusCheckRollup": null } } ] },
            "commits": connection(vec![
                pr_commit("me/dotfiles", 3, &sha(21), Some((ME, ME_ID)), "2024-03-06T07:50:00Z"),
            ]),
            "reviews": connection(vec![]),
            "reviewThreads": connection(vec![]),
            "comments": connection(vec![]),
            "timelineItems": connection(vec![
                tl("MergedEvent", "ME_B", "2024-03-06T09:00:00Z", user(ME), json!({ "url": "https://github.com/me/dotfiles/pull/3#event-1" })),
                tl("ClosedEvent", "CE_B", "2024-03-06T09:00:00Z", user(ME), json!({ "url": "https://github.com/me/dotfiles/pull/3#event-2" })),
            ])
        }),
    }
}

/// Pull request acme/widget#20 by bob, reviewed by me: opened
/// 2024-03-05T08:00Z with one commit by bob (sha 31); bob comments at
/// 08:10; my `CHANGES_REQUESTED` review with body "Needs tests" at
/// 2024-03-07T09:00Z containing inline comment `PRRC_C1` (08:59).
pub(crate) fn pr_c() -> PrFixture {
    let my_c = review_comment("PRRC_C1", user(ME), "2024-03-07T08:59:00Z", "PRR_C1", None);
    PrFixture {
        owner: "acme".into(),
        name: "widget".into(),
        number: 20,
        node_id: "PR_C".into(),
        updated_at: "2024-03-07T09:00:00Z".into(),
        reviewed_by_me: true,
        check_runs: vec![],
        gql: json!({
            "id": "PR_C",
            "number": 20,
            "title": "Bob's refactor",
            "url": "https://github.com/acme/widget/pull/20",
            "state": "OPEN",
            "isDraft": false,
            "createdAt": "2024-03-05T08:00:00Z",
            "updatedAt": "2024-03-07T09:00:00Z",
            "closedAt": null,
            "mergedAt": null,
            "headRefOid": sha(31),
            "author": user("bob"),
            "mergedBy": null,
            "headCommit": { "nodes": [ { "commit": { "oid": sha(31), "statusCheckRollup": null } } ] },
            "commits": connection(vec![
                pr_commit("acme/widget", 20, &sha(31), Some(("bob", "U_bob")), "2024-03-05T07:00:00Z"),
            ]),
            "reviews": connection(vec![
                review("PRR_C1", "CHANGES_REQUESTED", "Needs tests", "2024-03-07T09:00:00Z", user(ME), vec![my_c.clone()]),
            ]),
            "reviewThreads": connection(vec![thread("PRRT_C1", false, vec![my_c])]),
            "comments": connection(vec![
                issue_comment("IC_C1", user("bob"), "2024-03-05T08:10:00Z", None),
            ]),
            "timelineItems": connection(vec![])
        }),
    }
}

fn gql_issue(
    id: &str,
    number: u64,
    title: &str,
    repo: &str,
    author: Value,
    created: &str,
    closed: Option<&str>,
    timeline: Vec<Value>,
) -> Value {
    json!({
        "__typename": "Issue",
        "id": id,
        "number": number,
        "title": title,
        "url": format!("https://github.com/{repo}/issues/{number}"),
        "state": if closed.is_some() { "CLOSED" } else { "OPEN" },
        "createdAt": created,
        "closedAt": closed,
        "author": author,
        "timelineItems": connection(timeline)
    })
}

/// Issue me/dotfiles#5 opened by me 2024-03-05T07:00Z, closed by me
/// 2024-03-07T07:00Z.
pub(crate) fn issue_1() -> IssueFixture {
    IssueFixture {
        owner: ME.into(),
        name: "dotfiles".into(),
        number: 5,
        node_id: "I_1".into(),
        updated_at: "2024-03-07T07:00:00Z".into(),
        gql: gql_issue(
            "I_1",
            5,
            "Shell is slow",
            "me/dotfiles",
            user(ME),
            "2024-03-05T07:00:00Z",
            Some("2024-03-07T07:00:00Z"),
            vec![tl(
                "ClosedEvent",
                "CLE_1",
                "2024-03-07T07:00:00Z",
                user(ME),
                json!({ "url": "https://github.com/me/dotfiles/issues/5#event-1" }),
            )],
        ),
    }
}

/// Issue acme/widget#7 opened by bob 2024-02-20 (before the period),
/// closed by me 2024-03-06T06:00Z and reopened by bob at 07:00.
pub(crate) fn issue_2() -> IssueFixture {
    IssueFixture {
        owner: "acme".into(),
        name: "widget".into(),
        number: 7,
        node_id: "I_2".into(),
        updated_at: "2024-03-06T07:00:00Z".into(),
        gql: gql_issue(
            "I_2",
            7,
            "Widget breaks",
            "acme/widget",
            user("bob"),
            "2024-02-20T07:00:00Z",
            None,
            vec![
                tl(
                    "ClosedEvent",
                    "CLE_2",
                    "2024-03-06T06:00:00Z",
                    user(ME),
                    json!({ "url": "https://github.com/acme/widget/issues/7#event-1" }),
                ),
                tl(
                    "ReopenedEvent",
                    "REE_2",
                    "2024-03-06T07:00:00Z",
                    user("bob"),
                    json!({}),
                ),
            ],
        ),
    }
}

impl World {
    /// The base fixture.
    ///
    /// Commit search (`author:me`) returns:
    /// - sha 1 in acme/widget, committed 2024-03-04T10:00Z
    /// - sha 2 in me/dotfiles, 2024-03-05T12:00Z, a merge commit (2 parents)
    /// - sha 3 in me/dotfiles, 2024-03-07T23:30Z
    /// - sha 4 in acme/widget by dependabot[bot] (a bot), 2024-03-05T08:00Z
    /// - sha 5 in acme/widget without a linked GitHub user, 2024-03-06T08:00Z
    ///
    /// The default branches (`GET /repos/{owner}/{name}/commits?author=me`)
    /// hold my commits sha 1 (acme/widget) and sha 2, sha 3 (me/dotfiles),
    /// the same ones commit search finds; acme/secret has none of mine.
    /// `GET /user/repos` lists acme/widget (last push 03-08), me/dotfiles
    /// (03-08) and acme/secret (03-05).
    ///
    /// Pull requests: [`pr_a`], [`pr_b`], [`pr_c`]. Issues: [`issue_1`],
    /// [`issue_2`].
    pub(crate) fn base() -> Self {
        let mut w = widget();
        let mut d = dotfiles();
        let mine = Some((ME, ME_ID, "User"));
        w.default_branch = vec![list_commit(
            &w.rest,
            &sha(1),
            mine,
            "2024-03-04T10:00:00Z",
            1,
        )];
        d.default_branch = vec![
            list_commit(&d.rest, &sha(3), mine, "2024-03-07T23:30:00Z", 1),
            list_commit(&d.rest, &sha(2), mine, "2024-03-05T12:00:00Z", 2),
        ];
        let me = Some((ME, ME_ID, "User"));
        let commits = vec![
            search_commit(&w.rest, &sha(1), me, "2024-03-04T10:00:00Z", 1),
            search_commit(&d.rest, &sha(2), me, "2024-03-05T12:00:00Z", 2),
            search_commit(&d.rest, &sha(3), me, "2024-03-07T23:30:00Z", 1),
            search_commit(
                &w.rest,
                &sha(4),
                Some(("dependabot[bot]", "BOT_dependabot", "Bot")),
                "2024-03-05T08:00:00Z",
                1,
            ),
            search_commit(&w.rest, &sha(5), None, "2024-03-06T08:00:00Z", 1),
        ];
        Self {
            account: Account::me(),
            repos: vec![w, d, secret()],
            commits,
            prs: vec![pr_a(), pr_b(), pr_c()],
            issues: vec![issue_1(), issue_2()],
        }
    }

    /// The activity of [`OTHER`], a second account, in the week before the
    /// standard period (2024-02-26 through 2024-03-04):
    ///
    /// - repository other/notes, owned by other, last push 03-01
    /// - commit search (`author:other`) and the default branch of
    ///   other/notes: sha 61 (02-27T10:00Z) and sha 62 (03-01T09:00Z)
    /// - pull request other/notes#1 by other: opened 02-28T09:00Z with one
    ///   commit by other (sha 63, 02-28T08:50Z), merged by other
    ///   02-29T10:00Z
    /// - issue other/notes#2 opened by other 03-01T12:00Z, still open
    ///
    /// None of it involves me, and none of my activity involves other.
    pub(crate) fn other() -> Self {
        let rest = rest_repo("R_notes", OTHER, "User", "notes", false);
        let theirs = Some((OTHER, OTHER_ID, "User"));
        let notes = RepoFixture {
            owner: OTHER.into(),
            name: "notes".into(),
            gql: gql_repo("R_notes", user(OTHER), "notes", "PUBLIC", "ADMIN"),
            listed: listed_repo(&rest, "admin", "2024-03-01T09:00:00Z"),
            default_branch: vec![
                list_commit(&rest, &sha(62), theirs, "2024-03-01T09:00:00Z", 1),
                list_commit(&rest, &sha(61), theirs, "2024-02-27T10:00:00Z", 1),
            ],
            rest: rest.clone(),
        };
        let pr = PrFixture {
            owner: OTHER.into(),
            name: "notes".into(),
            number: 1,
            node_id: "PR_O".into(),
            updated_at: "2024-02-29T10:00:00Z".into(),
            reviewed_by_me: false,
            check_runs: vec![],
            gql: json!({
                "id": "PR_O",
                "number": 1,
                "title": "Start notes",
                "url": "https://github.com/other/notes/pull/1",
                "state": "MERGED",
                "isDraft": false,
                "createdAt": "2024-02-28T09:00:00Z",
                "updatedAt": "2024-02-29T10:00:00Z",
                "closedAt": "2024-02-29T10:00:00Z",
                "mergedAt": "2024-02-29T10:00:00Z",
                "headRefOid": sha(63),
                "author": user(OTHER),
                "mergedBy": user(OTHER),
                "headCommit": { "nodes": [ { "commit": { "oid": sha(63), "statusCheckRollup": null } } ] },
                "commits": connection(vec![
                    pr_commit("other/notes", 1, &sha(63), Some((OTHER, OTHER_ID)), "2024-02-28T08:50:00Z"),
                ]),
                "reviews": connection(vec![]),
                "reviewThreads": connection(vec![]),
                "comments": connection(vec![]),
                "timelineItems": connection(vec![
                    tl("MergedEvent", "ME_O", "2024-02-29T10:00:00Z", user(OTHER), json!({ "url": "https://github.com/other/notes/pull/1#event-1" })),
                    tl("ClosedEvent", "CE_O", "2024-02-29T10:00:00Z", user(OTHER), json!({ "url": "https://github.com/other/notes/pull/1#event-2" })),
                ])
            }),
        };
        let issue = IssueFixture {
            owner: OTHER.into(),
            name: "notes".into(),
            number: 2,
            node_id: "I_O".into(),
            updated_at: "2024-03-01T12:00:00Z".into(),
            gql: gql_issue(
                "I_O",
                2,
                "Notes are empty",
                "other/notes",
                user(OTHER),
                "2024-03-01T12:00:00Z",
                None,
                vec![],
            ),
        };
        Self {
            account: Account::other(),
            commits: vec![
                search_commit(&rest, &sha(61), theirs, "2024-02-27T10:00:00Z", 1),
                search_commit(&rest, &sha(62), theirs, "2024-03-01T09:00:00Z", 1),
            ],
            repos: vec![notes],
            prs: vec![pr],
            issues: vec![issue],
        }
    }

    pub(crate) fn repo_mut(&mut self, owner: &str, name: &str) -> &mut RepoFixture {
        self.repos
            .iter_mut()
            .find(|r| r.owner == owner && r.name == name)
            .unwrap()
    }

    pub(crate) fn pr_mut(&mut self, number: u64) -> &mut PrFixture {
        self.prs.iter_mut().find(|p| p.number == number).unwrap()
    }

    fn repo_gql(&self, owner: &str, name: &str) -> Value {
        self.repos
            .iter()
            .find(|r| r.owner == owner && r.name == name)
            .map_or_else(
                || panic!("no repo fixture {owner}/{name}"),
                |r| r.gql.clone(),
            )
    }

    /// Mounts every endpoint the sync touches (default priority, so tests
    /// can override single responses with a higher priority).
    pub(crate) async fn mount(&self, server: &MockServer) {
        mount_accounts(server, std::slice::from_ref(self)).await;
    }

    /// The repositories of `GET /user/repos`, newest push first, as GitHub
    /// sorts them.
    pub(crate) fn repo_listing(&self) -> Value {
        let mut listed: Vec<Value> = self.repos.iter().map(|r| r.listed.clone()).collect();
        listed.sort_by(|a, b| {
            b["pushed_at"]
                .as_str()
                .unwrap_or("")
                .cmp(a["pushed_at"].as_str().unwrap_or(""))
        });
        Value::Array(listed)
    }

    /// Makes the token belong to this world's account from now on:
    /// `GET /user` and `GET /user/repos` answer for it, at priority 1.
    pub(crate) async fn mount_token_owner(&self, server: &MockServer, delay: Duration) {
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(self.account.rest())
                    .set_delay(delay),
            )
            .with_priority(1)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/user/repos"))
            .respond_with(ResponseTemplate::new(200).set_body_json(self.repo_listing()))
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// The pull and issue searches of this world's account.
    async fn mount_issue_searches(&self, server: &MockServer) {
        let login = self.account.login.as_str();
        let involved = |p: &PrFixture| -> bool {
            let authored = p.gql["author"]["login"].as_str() == Some(login);
            let participated = ["reviews", "comments"]
                .iter()
                .filter_map(|key| p.gql[*key]["nodes"].as_array())
                .flatten()
                .any(|node| node["author"]["login"].as_str() == Some(login));
            let requested = p.gql["timelineItems"]["nodes"]
                .as_array()
                .is_some_and(|nodes| {
                    nodes
                        .iter()
                        .any(|node| node["requestedReviewer"]["login"].as_str() == Some(login))
                });
            p.reviewed_by_me || authored || participated || requested
        };
        let pr_items = |only_reviewed: bool| -> Vec<Value> {
            self.prs
                .iter()
                .filter(|p| {
                    if only_reviewed {
                        p.reviewed_by_me
                    } else {
                        involved(p)
                    }
                })
                .map(|p| search_issue(&p.owner, &p.name, p.number, &p.node_id, true, &p.updated_at))
                .collect()
        };
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .and(query_param_contains("q", format!("involves:{login} is:pr")))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_page(pr_items(false))))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .and(query_param_contains(
                "q",
                format!("reviewed-by:{login} is:pr"),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_page(pr_items(true))))
            .mount(server)
            .await;
        // Merged pull requests the account is not involved in, in
        // repositories it owns, and who merged them.
        let owned_merged: Vec<&PrFixture> = self
            .prs
            .iter()
            .filter(|p| p.owner == login && !p.gql["mergedAt"].is_null() && !involved(p))
            .collect();
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .and(query_param_contains(
                "q",
                format!("user:{login} -involves:{login} merged:>="),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(search_page(
                    owned_merged
                        .iter()
                        .map(|p| {
                            search_issue(
                                &p.owner,
                                &p.name,
                                p.number,
                                &p.node_id,
                                true,
                                &p.updated_at,
                            )
                        })
                        .collect(),
                )),
            )
            .mount(server)
            .await;
        let nodes: Vec<Value> = owned_merged
            .iter()
            .map(|p| json!({ "id": p.gql["id"], "mergedBy": p.gql["mergedBy"] }))
            .collect();
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_string_contains("query PullRequestMergers"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "data": { "nodes": nodes } })),
            )
            .mount(server)
            .await;
        let issue_items: Vec<Value> = self
            .issues
            .iter()
            .map(|i| {
                search_issue(
                    &i.owner,
                    &i.name,
                    i.number,
                    &i.node_id,
                    false,
                    &i.updated_at,
                )
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .and(query_param_contains(
                "q",
                format!("involves:{login} is:issue"),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_page(issue_items)))
            .mount(server)
            .await;
    }

    /// The repositories, pull requests and issues of every world, each
    /// once: the first world that has one describes it.
    fn shared(worlds: &[Self]) -> Self {
        let mut all = worlds[0].clone();
        for w in &worlds[1..] {
            for r in &w.repos {
                if !all
                    .repos
                    .iter()
                    .any(|a| a.owner == r.owner && a.name == r.name)
                {
                    all.repos.push(r.clone());
                }
            }
            for p in &w.prs {
                let same =
                    |a: &PrFixture| a.owner == p.owner && a.name == p.name && a.number == p.number;
                if !all.prs.iter().any(same) {
                    all.prs.push(p.clone());
                }
            }
            for i in &w.issues {
                let same = |a: &IssueFixture| {
                    a.owner == i.owner && a.name == i.name && a.number == i.number
                };
                if !all.issues.iter().any(same) {
                    all.issues.push(i.clone());
                }
            }
        }
        all
    }

    /// The repository, pull request and issue details of this world.
    async fn mount_details(&self, server: &MockServer) {
        for r in &self.repos {
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .and(body_string_contains("query RepositoryDetail"))
                .and(body_partial_json(
                    json!({ "variables": { "owner": r.owner, "name": r.name } }),
                ))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "data": { "repository": r.gql } })),
                )
                .mount(server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_string_contains("query PullRequestBatch"))
            .respond_with(PrBatch {
                prs: self
                    .prs
                    .iter()
                    .map(|p| {
                        let body = self.pr_body(p);
                        (
                            (p.owner.clone(), p.name.clone(), p.number),
                            body["data"]["repository"].clone(),
                        )
                    })
                    .collect(),
            })
            .with_priority(5)
            .mount(server)
            .await;
        for p in &self.prs {
            self.mount_pr(
                server,
                p,
                ResponseTemplate::new(200).set_body_json(self.pr_body(p)),
            )
            .await;
            Mock::given(method("GET"))
                .and(path(format!(
                    "/repos/{}/{}/commits/{}/check-runs",
                    p.owner,
                    p.name,
                    p.head()
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "total_count": p.check_runs.len(),
                    "check_runs": p.check_runs
                })))
                .mount(server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!(
                    "/repos/{}/{}/commits/{}/statuses",
                    p.owner,
                    p.name,
                    p.head()
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .mount(server)
                .await;
        }
        for i in &self.issues {
            let mut repo = self.repo_gql(&i.owner, &i.name);
            repo["issueOrPullRequest"] = i.gql.clone();
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .and(body_string_contains("query IssueDetail"))
                .and(body_partial_json(json!({
                    "variables": { "owner": i.owner, "name": i.name, "number": i.number }
                })))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "data": { "repository": repo } })),
                )
                .mount(server)
                .await;
        }
    }

    /// The `PullRequestDetail` response body of a pull request.
    /// The `PullRequestDetail` response. The head commit carries the
    /// fixture's check runs and no commit statuses, like the REST mocks.
    pub(crate) fn pr_body(&self, p: &PrFixture) -> Value {
        let mut repo = self.repo_gql(&p.owner, &p.name);
        let mut pr = p.gql.clone();
        if let Some(head) = pr["headCommit"]["nodes"][0]["commit"].as_object_mut() {
            head.entry("status").or_insert(Value::Null);
            head.entry("checkSuites")
                .or_insert_with(|| gql_check_suites(&p.check_runs));
        }
        repo["pullRequest"] = pr;
        json!({ "data": { "repository": repo } })
    }

    /// Mounts a `PullRequestDetail` response for one pull request.
    pub(crate) async fn mount_pr(
        &self,
        server: &MockServer,
        p: &PrFixture,
        resp: ResponseTemplate,
    ) {
        pr_detail_mock(&p.owner, &p.name, p.number, resp, 5)
            .mount(server)
            .await;
    }
}

/// Answers a `PullRequestBatch` query (alias `r<i>` for the pull request
/// with variables `o<i>`, `n<i>`, `k<i>`) with the same repository and pull
/// request values as the single query, and `NOT_FOUND` for unknown ones.
struct PrBatch {
    prs: Vec<((String, String, u64), Value)>,
}

impl wiremock::Respond for PrBatch {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let vars = &body["variables"];
        let mut data = serde_json::Map::new();
        let mut errors = Vec::new();
        for i in 0.. {
            let (Some(owner), Some(name), Some(number)) = (
                vars[format!("o{i}")].as_str(),
                vars[format!("n{i}")].as_str(),
                vars[format!("k{i}")].as_u64(),
            ) else {
                break;
            };
            let found = self
                .prs
                .iter()
                .find(|((o, n, k), _)| o == owner && n == name && *k == number);
            if let Some((_, repo)) = found {
                data.insert(format!("r{i}"), repo.clone());
            } else {
                data.insert(format!("r{i}"), Value::Null);
                errors.push(json!({
                    "type": "NOT_FOUND",
                    "path": [format!("r{i}")],
                    "message": format!("Could not resolve to a Repository with the name '{owner}/{name}'.")
                }));
            }
        }
        let mut out = json!({ "data": data });
        if !errors.is_empty() {
            out["errors"] = Value::Array(errors);
        }
        ResponseTemplate::new(200).set_body_json(out)
    }
}

/// Number of `PullRequestBatch` queries.
pub(crate) fn pr_batch_requests(reqs: &[Request]) -> usize {
    reqs.iter()
        .filter(|r| r.url.path() == "/graphql" && body_str(r).contains("query PullRequestBatch"))
        .count()
}

/// A `PullRequestDetail` mock for one pull request at `priority` (1 is the
/// highest; the world uses the default 5).
pub(crate) fn pr_detail_mock(
    owner: &str,
    name: &str,
    number: u64,
    resp: ResponseTemplate,
    priority: u8,
) -> Mock {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("query PullRequestDetail"))
        .and(body_partial_json(json!({
            "variables": { "owner": owner, "name": name, "number": number }
        })))
        .respond_with(resp)
        .with_priority(priority)
}

/// Mounts several accounts, each with its own activity, on one server. The
/// token belongs to the first account until a test changes that (see
/// [`World::mount_token_owner`]): `GET /user` and `GET /user/repos` answer
/// for it. Commit and issue searches and the default-branch commit
/// listings answer for the account named in the query, so a sync for any
/// of them finds that account's activity. Repository, pull request and
/// issue details are served once for all accounts.
pub(crate) async fn mount_accounts(server: &MockServer, worlds: &[World]) {
    let owner = &worlds[0];
    let shared = World::shared(worlds);
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(owner.account.rest()))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rate_limit"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resources": {
                "core": { "limit": 5000, "remaining": 4999, "reset": 4_102_444_800_u64 },
                "search": { "limit": 30, "remaining": 30, "reset": 4_102_444_800_u64 },
                "graphql": { "limit": 5000, "remaining": 5000, "reset": 4_102_444_800_u64 }
            }
        })))
        .mount(server)
        .await;
    // GraphQL reports fewer points left than `/rate_limit`, as GitHub can.
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("query RateLimit"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "rateLimit": {
                "cost": 1, "limit": 5000, "remaining": 1004, "resetAt": "2100-01-01T00:00:00Z"
            } }
        })))
        .mount(server)
        .await;
    for w in worlds {
        let commits = w.commits.clone();
        let login = w.account.login.clone();
        Mock::given(method("GET"))
            .and(path("/search/commits"))
            .and(query_param_contains("q", format!("author:{login}")))
            .respond_with(move |req: &Request| {
                let items = commits_in_scope(&commits, &login, &search_query(req));
                ResponseTemplate::new(200).set_body_json(search_page(items))
            })
            .mount(server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(200).set_body_json(owner.repo_listing()))
        .mount(server)
        .await;
    // Every account's commits in every repository, so whichever account
    // the token belongs to can list any repository.
    for r in &shared.repos {
        for w in worlds {
            let commits = w
                .repos
                .iter()
                .find(|own| own.owner == r.owner && own.name == r.name)
                .map(|own| own.default_branch.clone())
                .unwrap_or_default();
            Mock::given(method("GET"))
                .and(path(format!("/repos/{}/{}/commits", r.owner, r.name)))
                .and(query_param("author", w.account.login.as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(commits)))
                .mount(server)
                .await;
        }
    }
    for w in worlds {
        w.mount_issue_searches(server).await;
    }
    shared.mount_details(server).await;
}

/// The `q` parameter of a search request.
pub(crate) fn search_query(req: &Request) -> String {
    req.url
        .query_pairs()
        .find(|(k, _)| k == "q")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// The commit search results of `commits` that a query with `user:` or
/// `-user:` for `login` and `-repo:` leaves in, as GitHub filters them by
/// repository owner and name.
pub(crate) fn commits_in_scope(commits: &[Value], login: &str, q: &str) -> Vec<Value> {
    let words: Vec<&str> = q.split(' ').collect();
    let own = |c: &Value| {
        c["repository"]["owner"]["login"]
            .as_str()
            .is_some_and(|o| o.eq_ignore_ascii_case(login))
    };
    let only_own = words.contains(&format!("user:{login}").as_str());
    let no_own = words.contains(&format!("-user:{login}").as_str());
    let excluded = |c: &Value| {
        let name = c["repository"]["full_name"].as_str().unwrap_or_default();
        words.iter().any(|w| {
            w.strip_prefix("-repo:")
                .is_some_and(|r| r.eq_ignore_ascii_case(name))
        })
    };
    commits
        .iter()
        .filter(|c| (!only_own || own(c)) && (!no_own || !own(c)) && !excluded(c))
        .cloned()
        .collect()
}

/// Starts a server serving several accounts (see [`mount_accounts`]).
pub(crate) async fn serve_accounts(worlds: &[World]) -> MockServer {
    let server = MockServer::start().await;
    mount_accounts(&server, worlds).await;
    server
}

/// Starts a server serving `world`.
pub(crate) async fn serve(world: &World) -> MockServer {
    let server = MockServer::start().await;
    world.mount(&server).await;
    server
}

/// Replaces everything the server serves (and forgets recorded requests).
pub(crate) async fn reserve(server: &MockServer, world: &World) {
    server.reset().await;
    world.mount(server).await;
}

// ---------------------------------------------------------------------------
// JSON report helpers
// ---------------------------------------------------------------------------

/// Status of one data kind in a report's `coverage` list.
pub(crate) fn coverage_status(report: &Value, kind: &str) -> String {
    report["coverage"]
        .as_array()
        .expect("coverage list")
        .iter()
        .find(|c| c["kind"] == kind)
        .unwrap_or_else(|| panic!("no coverage entry for {kind}: {report}"))["status"]
        .as_str()
        .unwrap()
        .to_string()
}

/// All segment reasons of one data kind.
pub(crate) fn coverage_reasons(report: &Value, kind: &str) -> Vec<String> {
    report["coverage"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["kind"] == kind)
        .flat_map(|c| c["segments"].as_array().cloned().unwrap_or_default())
        .filter_map(|s| s["reason"].as_str().map(String::from))
        .collect()
}

/// The breakdown bucket whose start date is `date` (YYYY-MM-DD).
pub(crate) fn bucket<'a>(report: &'a Value, date: &str) -> &'a Value {
    report["activity_breakdown"]
        .as_array()
        .expect("activity_breakdown")
        .iter()
        .find(|b| b["bucket"]["key"] == date)
        .unwrap_or_else(|| panic!("no bucket for {date}: {}", report["activity_breakdown"]))
}

/// Pull request numbers in a `prs` report.
pub(crate) fn pr_numbers(report: &Value) -> Vec<u64> {
    let mut v: Vec<u64> = report["pull_requests"]
        .as_array()
        .expect("pull_requests")
        .iter()
        .map(|p| p["number"].as_u64().unwrap())
        .collect();
    v.sort_unstable();
    v
}

/// Environment variables the OS needs to start a process with networking
/// (Windows cannot initialize sockets without them).
fn keep_system_env(c: &mut Command) {
    for k in [
        "SYSTEMROOT",
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "COMSPEC",
    ] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
}

/// The period of [`World::other`]'s activity, as `--since` and `--until`.
pub(crate) const OTHER_SINCE: &str = "2024-02-26";
pub(crate) const OTHER_UNTIL: &str = SINCE;

/// Checks an `overview` JSON report of [`OTHER`] over [`OTHER_SINCE`]
/// through [`OTHER_UNTIL`] against [`World::other`]: complete, and only
/// that account's activity.
#[track_caller]
pub(crate) fn assert_overview_of_other(o: &Value) {
    assert_eq!(o["account"]["login"], OTHER, "{o}");
    let m = &o["metrics"];
    // sha 61, 62 and the pull request commit sha 63; my sha 1 and pull
    // request A on 03-04 are not theirs.
    assert_eq!(m["commits"], 3, "{m}");
    assert_eq!(m["prs_created"], 1, "{m}");
    assert_eq!(m["prs_merged"], 1, "{m}");
    assert_eq!(m["merges_performed"], 1, "{m}");
    assert_eq!(m["issues_opened"], 1, "{m}");
    assert_eq!(m["comments_written"]["total"], 0, "{m}");
    assert_eq!(m["reviews_submitted"]["total"], 0, "{m}");
    // 02-27, 02-28, 02-29 and 03-01.
    assert_eq!(m["active_days"], 4, "{m}");
    assert_eq!(m["last_activity"], "2024-03-01T12:00:00Z", "{m}");
    for kind in ["commits", "pull_requests", "issues"] {
        assert_eq!(coverage_status(o, kind), "complete", "{kind}");
    }
}
