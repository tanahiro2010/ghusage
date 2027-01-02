# Syncing and the local cache

`ghusage` never computes reports directly from API responses. It first stores
GitHub data in a local SQLite database (the cache) and then builds every
report, in every format and in the terminal UI, from that cache.

## What a sync fetches

For the requested period, a sync fetches three kinds of data:

| Data kind | How it is found | What is stored |
|---|---|---|
| `commits` | Commits whose author is your account, by committer date: GitHub commit search, plus the default-branch commit list of each of your repositories pushed to in the period and each repository you are related to with your commits or pull requests. Copies of your commits are left out | Commits, plus your commits found inside synced pull requests |
| `pull_requests` | Issue search: pull requests that `involves:` you or are `reviewed-by:` you, updated in the period, plus pull requests merged in the period in repositories you own that you merged (`involves:` does not match the person who merged) | Each pull request with all of its commits (including their line counts), reviews, review threads and their comments, conversation comments, timeline events, the CI results of its head commit, its current diff and how it was merged |
| `issues` | Issue search: issues that `involves:` you, updated in the period | Each issue with its open/close/reopen history |

Each pull request and issue is written in its own transaction, so an
interrupted sync keeps everything written so far and the next run continues
with what is missing. The same goes for the commit list of each default
branch: the next run lists a default branch again only when the period now
reaches further, and then only from three days before the end of what was
listed. A repository from your repository list is skipped even then if it
was not pushed to since the earlier run started or since the end of its
period, whichever came first; any other repository is listed again. A
period that now starts earlier lists every default branch again. Commit
search is repeated, and the commits are reported as covered only once the
whole period is.

Pull requests are fetched up to five per GraphQL query, issues up to ten,
and repositories whose details are not known yet (such as your permission
on them) up to twenty, as long as enough queries remain to run `--jobs` of
them at once. Further pages of a pull request's commits, reviews, comments
and timeline, and its head commit's checks when they come from REST, are
fetched per pull request, and further pages of an issue's timeline per
issue. If GitHub's answer to such a query cannot be
attributed to single pull requests, issues or repositories (for example
the request fails), those are fetched again one by one.

### How commits are found

GitHub's commit search index can silently miss commits, even in repositories
it has indexed. `ghusage` therefore also lists commits directly:

1. It lists your repositories that were pushed to since the start of the
   missing range (`GET /user/repos`, newest push first, stopping at the first older
   repository). With `--user`, only the other user's own repositories are
   visible (`GET /users/{login}/repos`).
2. It adds repositories of the pull requests found by the sync, and
   repositories in which commit search found your commits if you are
   related to them: repositories you own, repositories in the list of
   step 1, and repositories with your pull requests or issues.
3. For each of these repositories (forks excluded, and private ones
   excluded with `--public-only`) it lists your commits on the default
   branch in the range (`GET /repos/{owner}/{repo}/commits?author=...`).

Commit search leaves out the repositories you own (`-user:`), because step 1
already lists them: a commit dated in the range was pushed after the range
started, so its repository is in the list. Like commit search, the listings
cover default branches only and skip forks. Your own repositories are
searched as well (`user:`) when the repository list fails, or when listing
one of them fails or is incomplete. With `--user`, the other user's own
repositories stay in commit search unless `--public-only` is given, since
their repository list has only public repositories.

Commit search also finds your commits in repositories you are not known to
be related to. Some of them are legitimate: with `--user`, for example, a
repository where the other user pushes directly as a collaborator is not in
their repository list. Others only contain a copy of your commits, such as
someone else's project uploaded again as a new repository instead of forked
(GitHub does not mark those as forks). The two cannot always be told apart,
so search results in these repositories are kept, from search alone (their
default branches are not listed), except copies: a commit whose SHA is also
found in a repository you are related to is skipped.

A commit found by search, by a listing and inside a pull request is stored
once. This costs at least one request per repository, so the number of API
requests grows with the number of repositories you were active in.
Commits coverage is `complete` only when commit search and every listing
succeeded. Commits coverage recorded by older versions, which relied on
commit search alone or counted copies of your commits, is not reused: the
next sync fetches those ranges again and removes the copies stored for
them.

### Line counts

[Lines changed](../reference/metrics.md#lines-changed) needs the number of
lines each of your commits added and deleted.

- **Commits inside pull requests** and each **pull request's diff** come
  with the pull request query of every sync. They cost no extra requests.
- **Other commits** (found only on default branches) need
  `ghusage sync --diff-stats`. The first sync of an account (syncs that
  failed, or in which one data kind failed as a whole, do not count), and
  every sync in CI (when `CI` is set, as GitHub Actions does), fetch them without the
  flag; this includes the sync a report runs on its own. `--no-diff-stats`
  turns that off. Fetched this way, a failure only prints a warning and the
  sync or report still succeeds. Syncs of the [terminal UI](./tui.md) do
  not fetch line counts this way; a report with `--no-cache` starts from an
  empty cache every time, so each such report is a first sync and fetches
  them. The sync looks for your non-merge commits in the period (by
  committer or author date) whose line counts are not in the cache yet, and
  fetches them through GraphQL, 100 commits per query, with several queries
  in parallel (up to `--jobs`). Once the commits are synced, it asks for the
  commits of repositories with no pull request left to fetch while the pull
  requests are still being fetched; the other commits wait for their pull
  requests, which may already contain their line counts, so no commit is
  asked for twice. Commits whose changes are
  [counted through other commits](../reference/metrics.md#commits-counted-through-other-commits)
  are skipped, because they do not go into the totals; so are commits of
  non-public repositories with `--public-only`.
- Line counts already in the cache are reused and never fetched again, so
  running `--diff-stats` again only asks for what is still missing. As a
  rough guide, about 1,100 commits took about 12 requests.
- Commits that GitHub does not return (for example because the repository
  is no longer accessible) stay unknown (`unavailable` in the output); the
  next `--diff-stats` run asks for them again.

```text
$ ghusage sync --since 1y --diff-stats
...
  status: complete
  line counts: 1084 commits (already known 212, fetched 872, unavailable 0)
```

Line counts that are not known are never shown as zero; reports say how
many commits the sums cover. Pull requests synced by a version that did not
record line counts, diffs or merge methods get them when they are fetched
again; pull requests that have not changed are skipped by a normal sync, so
use `ghusage sync --full` for the period.

## Running a sync

```sh
ghusage sync                       # last 30 days
ghusage sync --since 2026-01-01    # from a date until now
ghusage sync --since 90d --full    # refetch everything in the period
```

```text
Synced octocat for 2026-10-23 00:00 → 2026-11-21 19:30
  commits found: 690
  pull requests found: 83 (fetched 83, unchanged 0)
  issues found: 19 (fetched 19, unchanged 0)
  API requests: 279 (retries 0, 40812 ms)
  status: complete
```

Progress is shown on stderr when stderr is a terminal (see [Progress](#progress)). `--format json`
prints the sync result as JSON (see [JSON output](../reference/json.md#sync)).

After every sync, including the one a report command runs, one line on
stderr says how many requests went to each rate limit, what is left of each
limit when GitHub reported it, and whether the sync was complete. A sync
that fails after sending requests still prints it, ending in `sync failed`:

```text
API usage: 279 requests (core 52, search 31, GraphQL 196 using 196 points); remaining: core 4911/5000, search 29/30, graphql 4804/5000; sync complete
```

Exit codes of `sync`:

- `0`: everything was fetched completely;
- `7`: there is no consent to use the GitHub API (see
  [Consent](#consent-before-the-first-request)), or a
  [large sync](#large-syncs) was not allowed;
- `4`: the sync finished but some data could not be fetched completely
  (failed or partially fetched pull requests or issues, repositories whose
  commits could not be listed, search caps, a search that failed);
  the `incomplete:` lines explain what is missing;
- `6` instead of `4` when `--require-complete` is given;
- `3`: authentication failed; `5`: cache error (including another sync
  running).

## Consent before the first request

A first sync can use a large part of your GitHub API rate limit, which other
tools using the same token share. So before ghusage sends its first request,
it shows a notice with the API host and the credential source, and asks:

```text
GitHub API usage notice

ghusage needs to fetch your GitHub activity to generate this report. The initial sync may consume a significant portion of your GitHub API rate limit, depending on your activity. This may temporarily affect other tools sharing your GitHub API quota.

  API: https://api.github.com
  Credentials: gh auth token

Your answer is remembered for this API and credential source; `ghusage consent revoke` withdraws it.

Allow automatic GitHub API synchronization? [y/N]
```

Only `y` or `yes` allows it; Enter, end of input and any other answer refuse.
The answer `yes` is remembered in `consent.json` in the data directory, for
this API host and credential source only: another GitHub Enterprise host,
another token variable, `gh auth token` or another token file asks again. The
first `GET /user` after consent records the account; when the token later
belongs to another account, ghusage stops before syncing and asks again. If
the account cannot be recorded (for example, `consent.json` is not
writable), ghusage stops before syncing and exits with code 7, so that a
later account change is not missed. `ghusage tui` checks the account before
the screen opens.

The question is asked only when stdin and stderr are both terminals, and
`ghusage tui` asks before it opens. Without a terminal, the run may use the
GitHub API only with `--yes`, `GHUSAGE_ALLOW_SYNC=1`, or `CI=true`; these
allow that run without remembering anything. Otherwise nothing is sent:

- report commands, `pr`, `commit` and `tui` show the cache with a note on
  how to allow syncing, and exit with code 7 when nothing is cached;
- `sync` and `auth status` exit with code 7;
- `doctor` skips its GitHub checks.

Caches from earlier versions have no consent yet, so the first run asks once.
`--offline` never contacts GitHub, whatever is allowed. `ghusage consent`
shows the stored consents, and `ghusage consent revoke` (or `--all`) withdraws
them. With `--offline`, `ghusage consent` does not mark the current
credentials and `ghusage consent revoke` needs `--all`, because finding the
current credentials may run `gh`.

The consent belongs to the credential source, not to one token: a new token
in the same environment variable or file uses it too. The account check
still catches a token of another account. `--yes`, `GHUSAGE_ALLOW_SYNC=1`
and `CI=true` allow the run without that check, so with them a token of
another account is used without asking.

### Large syncs

When more than 90 days of the period are not cached yet (counting the dates
that some kind of data still lacks; with `--full`, the whole period), ghusage
asks before it starts, even with a stored consent:

```text
Large GitHub sync

This sync fetches 182 days that are not cached yet (2026-05-24 to 2026-11-21). Estimate: about 1900 GitHub API requests; the actual number depends on your activity.

  API: https://api.github.com
  Credentials: gh auth token

Your answer is not remembered. --yes skips this question, and a shorter --since fetches less.

Start this sync? [y/N]
```

The estimate is 10 requests for each of those days, rounded up to a hundred;
the 30-day sync above sent 279. An account with more activity sends more.
On a first run the consent notice includes the same paragraph, so one answer
covers both. `--yes`, `GHUSAGE_ALLOW_SYNC=1` and `CI=true` skip the question.
Without a terminal and without them, nothing is sent: `sync` exits with code
7, and report commands and `tui` show the cache with a note (exit code 7 when
nothing is cached). Report commands sync more than 90 days only for a longer
`--since` or by default for `monthly` and `yearly`; the presets inside the TUI
never exceed 90 days, so only the period `ghusage tui` starts with can ask,
and it asks before the screen opens.

## Scripts, cron and CI

Runs without a terminal never ask. One of these lets such a run use the
GitHub API:

| Permission | What it allows |
|---|---|
| `--yes` (`-y`) | This run, including a [large sync](#large-syncs). Nothing is stored |
| `GHUSAGE_ALLOW_SYNC=1` | The same as `--yes`, for every run with it in the environment. Other values do not allow anything |
| `CI` set to anything but empty, `false` or `0` | The same as `--yes`. GitHub Actions and most CI services set `CI=true` |
| A stored consent | Syncs of up to 90 days that are not cached yet. A larger sync is not started without a terminal |

A consent is stored in the data directory, so answering the question once in
a terminal, with the same data directory, API host and credential source,
also covers a cron job that uses them. `--offline` wins over all of these.

Without permission, nothing is sent: report commands show what is cached
with a `note:` on stderr, and exit with code 7 when nothing is cached; `sync`
and `auth status` exit with code 7. Add `--require-complete` to a report when
a script must not use data that is out of date or missing.

### Upgrading from v0.4 or earlier

Earlier versions contacted GitHub whenever a report needed data. Check
scripts and scheduled jobs for these changes:

- **Runs without a terminal** (scripts, cron, git hooks, editor
  integrations) no longer contact GitHub unless they have a permission from
  the table above. Add `--yes` or set `GHUSAGE_ALLOW_SYNC=1`. Otherwise a
  report keeps working from the cache but no longer updates it.
- **CI** that sets `CI=true`, such as GitHub Actions, needs no change.
- **Exit code 7** is new. It means that ghusage did not contact GitHub
  because it was not allowed to; it is not a GitHub error.
- **Long first syncs.** The first `monthly` run (6 months by default),
  the first `yearly` run (3 years), and any period with more than 90 days
  that are not cached yet are [large syncs](#large-syncs). On a
  terminal they ask even with a stored consent; without a terminal, a stored
  consent alone does not start them (`sync` exits with code 7, reports show
  the cache). Pass `--yes` or set `GHUSAGE_ALLOW_SYNC=1` for these runs, or
  run them once in a terminal. Later runs only fetch what is missing.
- **Rate limit reserve.** A tenth of each rate limit is left for other
  tools, so a sync on a token that is nearly used up stops sooner than
  before. The rest is marked `partial`, `sync` exits with code 4 (6 with
  `--require-complete`), and the next sync after the reset continues. See
  [Network behavior](#network-behavior).
- **stderr.** Every sync prints an [`API usage:` line](#running-a-sync) on
  stderr. Read results from stdout (for example `--format json`), not from
  stderr.
- **`auth status --offline`** now fails with exit code 2, because checking
  credentials needs GitHub.
- People who run ghusage in a terminal are asked once, the first time it
  would contact GitHub. Caches from earlier versions are kept.

## Automatic sync in report commands

Report commands (`overview`, `daily`, `prs`, ...) check the coverage of the
requested period first. If any data kind has a gap and ghusage may use the
GitHub API (see [Consent](#consent-before-the-first-request)), they sync the
missing ranges and then show the report. Without consent they show what is
cached, with a note on how to allow syncing. If that sync fails for a reason other than
authentication, they print a warning and show what is in the cache:

```text
warning: sync failed, showing cached data: ...
```

If only some of the data could be fetched, they print what is missing as
warnings (for example `warning: issue sync failed: ...`) and show the
report, whose coverage tells which data kinds are incomplete.

### Recently synced data

When the requested period was fully synced a moment ago and only the last
few minutes are missing, report commands do not sync again. They show the
data as of the last sync and say so on stderr:

```text
note: showing data synced 2 min ago (up to 2026-11-21 23:41); use --max-age 0 to fetch the latest
```

The period then ends at that sync. `--max-age` (default `5m`, or the
`GHUSAGE_MAX_AGE` environment variable) sets how old the data may be;
`--max-age 0` always fetches the latest data.

### Progress

While a sync runs and stderr is a terminal, `ghusage` shows a spinner with
how many requests run in parallel (out of `--jobs` plus one search), how many have
finished, and the state of pull requests, commits and issues. Below it are
the requests in flight with how long each has been running (up to four, the
rest counted), and the latest step (the repository or pull request just
fetched). A query for several pull requests, issues or repositories shows
the first one and how many more, for example `octo/app#16 +4`. All of it is
erased when the sync ends, so the report output stays clean.

```text
⠹ Syncing with GitHub 0:04 · 6/8 in parallel · 31 requests done · pull requests 1/2 · commits 9/22
  ▸ search commits p4 0.8s
  ▸ octo/app#16 2.3s
  ▸ octo/app commits p2 0.4s
  ▸ octo/tool commits 0.3s
  … 2 more
  ↳ commits in octo/site: 12 found
```

### When GitHub is not reachable

Without `--offline`, report commands first identify your account through the
API. If GitHub cannot be reached at that point (network error, timeout, or
HTTP 5xx after retries), they print a warning and continue as if `--offline`
had been given, using the account of the last online run (or `--user`):

```text
warning: GitHub is not reachable (network error: could not connect to GitHub); showing cached data
```

The report then shows what is in the cache, with coverage telling you which
ranges are missing. This fallback needs a cached account; with an empty cache
and no `--user` the command fails with exit code 4. If GitHub rejects the
token (HTTP 401), the command fails with exit code 3 instead of falling back.

`ghusage sync` cannot fall back: it needs GitHub, so it exits with code 4.
`ghusage pr` warns and shows the cached copy of the pull request when GitHub
is unreachable, and fails if the pull request was never cached.

When the whole period is already covered, report commands do not fetch any
activity data. To pick up changes in a period that is already covered (for
example a pull request that was merged since), run `ghusage sync` or
`ghusage sync --full` for that period.

## Incremental sync

The cache remembers, per account and data kind, which time ranges were
fetched and how completely. This is the coverage of the cache.

- A normal sync only fetches ranges that are not yet `complete`. Each missing
  range is extended backwards to pick up items GitHub indexed late: 3 days
  for commits, 1 hour for pull requests and issues. Pull requests and issues
  are searched by their current update time, which moves on with every
  change, so a longer overlap would only find items that are then skipped as
  unchanged.
- Pull requests whose `updated_at` has not changed since they were last
  fetched completely are skipped (`unchanged` in the sync output).
- Open pull requests that have not been refreshed for 7 days are refetched
  even if search does not report them as updated.
- `--full` ignores existing coverage and refetches the whole period,
  including unchanged pull requests.

### Unchanged responses

Some REST responses are kept in the cache with the `ETag` (or
`Last-Modified`) GitHub sent, for example `GET /user`, the repository
listing and the default-branch commit lists. The next sync asks for them conditionally
(`If-None-Match` / `If-Modified-Since`). When GitHub answers
`304 Not Modified`, the kept response is used exactly as if GitHub had sent
it again, so the result is the same as with a full answer. A 304 does not
count against the primary rate limit of 5,000 requests per hour, and has
no body to download. It does not make a sync noticeably faster: GitHub
takes about as long to answer a 304 as a full response.

- A response that changed is answered in full and replaces the kept one.
- Only responses that are complete in themselves are kept: a page that
  links to other pages, or that holds as many items as a page can, is
  always fetched in full (a 304 does not say whether pages were added
  after it). The exception is the first page of the repository listing
  when it is full and links to a next page: it is kept, and when it is
  answered with 304 the second page is still fetched unless the first page
  already reaches repositories pushed before the range.
- Searches (`/search/...`) and GraphQL queries are never conditional.
- Kept responses belong to the token they were fetched with: they are
  stored under a fingerprint (a SHA-256 hash) of the token, never the token
  itself, and another token never uses them.
- A kept response that cannot be read is ignored and fetched again in full.
  Responses not used for 7 days are deleted, and at most 32 MiB of them are
  kept (the least recently used go first).
- To make this possible, the default-branch commit lists ask for whole UTC
  days around the range (the range widened by one day on each side, then
  out to midnight). Only commits inside the range are kept, so the result
  does not change.

`api.not_modified` in the [JSON output](../reference/json.md#sync) counts
the requests answered with 304. They are also part of `api.requests`.

### How search periods are handled

GitHub's `updated:` search qualifier matches a pull request's or issue's
*current* update time. A pull request that was active last month and updated
again today would not be found by a search for last month. To compensate,
`ghusage` searches pull requests and issues updated at or after the start
of the missing range, with no upper bound, and then counts each event by the
time it actually happened. Without an upper bound, an item updated while the
sync runs (for example while a search waits for a rate limit) is still
found.

GitHub returns at most 1000 results per search query. When a commit search
has more, `ghusage` reads the first 1000 in committer-date order and
continues with a new query from the committer date of the last one; commits
in that second are fetched twice and counted once. Pull request and issue
searches split the time range in halves until each part fits instead. If a
single second has more than 1000 results, only the first 1000 are available
and the range is marked `partial`.

## Coverage

Every report shows coverage per data kind for the requested period:

| Status | Meaning |
|---|---|
| `complete` | Everything in scope was fetched for the whole range. |
| `partial` | Something is missing: a search hit a cap or failed, GitHub reported incomplete results, a repository's commits could not be listed, a pull request or issue failed or was only partially fetched. The reason is shown. |
| `not_yet_synced` | The range has never been synced for this account. |
| `not_available` | The data cannot be obtained. |
| `unknown` | The status could not be determined. |

The overall status of a report is `complete` only if every data kind is
`complete` for every instant of the period. When a range was synced several
times, the most recent sync decides its status.

"Complete" always refers to a stated scope. For commits, for example, the
scope is "commits authored by you on the default branches of repositories you
pushed to or contributed to (repository listing + commit search; other
repositories by commit search alone, copies excluded), plus commits of
synced pull requests". The
scope strings are included in JSON output. See
[Known limitations](../reference/limitations.md) for what lies outside these
scopes.

### `--require-complete`

With `--require-complete`, any report whose overall coverage is not
`complete` exits with code 6 after printing the report:

```text
error: data for the requested period is not_yet_synced (--require-complete)
```

For `ghusage pr`, the coverage of that pull request is used.

## `--offline`

`--offline` uses only the cache and never contacts GitHub (no credentials are
needed). It cannot be combined with `sync` or `--no-cache`.

- Ranges that were never synced show as `not_yet_synced`; for table output a
  note is printed to stderr:
  `note: offline mode; some of the period has not been synced`.
- Offline mode needs to know who "you" are. It uses the account of the last
  online run, or `--user`. With an empty cache and no `--user`, it fails:
  `error: no cached data for the authenticated user; run `ghusage sync` online first or pass --user`.
- `ghusage pr --offline` only works for pull requests already in the cache.

## Results that were not fetched {#not-fetched}

When a report is built from the cache without asking GitHub (`--offline`,
data newer than `--max-age`, no consent, a large sync that was not allowed,
GitHub not reachable, or a sync that failed), the result says so. Tables and
Markdown show a line such as
`Not fetched from GitHub! (--offline; last sync: 2026-01-02 09:30)`, JSON has
`not_fetched_from_github`, and the TUI status bar shows the same line,
shortened on narrow terminals so that progress and errors stay visible. CSV is
unchanged, and the warnings on stderr stay. A run that synced shows nothing.

## `--no-cache`

`--no-cache` fetches the requested period into a temporary in-memory database
that is discarded when the command exits. The local cache is neither read
nor written. Reports are computed exactly the same way. Because nothing is
reused, every run fetches the whole period again.

## Data directory

The cache is a single SQLite file, `ghusage.db`, in the data directory. The
data directory is chosen in this order:

1. `--data-dir <PATH>`
2. the `GHUSAGE_DATA_DIR` environment variable (if not empty)
3. the operating system's user data directory:

| OS | Default data directory |
|---|---|
| macOS | `~/Library/Application Support/dev.ghusage.ghusage` |
| Linux | `$XDG_DATA_HOME/ghusage`, or `~/.local/share/ghusage` |
| Windows | `%APPDATA%\ghusage\ghusage\data` |

The directory is created if it does not exist. SQLite also keeps `-wal` and
`-shm` files next to the database while it is open.

```sh
ghusage cache status          # location, size, counts, last sync, 30-day coverage
ghusage cache status --format json
ghusage cache clear           # delete all cached GitHub data
```

`cache clear` removes all cached data (pull requests, events, coverage, sync
history, kept [unchanged responses](#unchanged-responses)) but keeps the
database file and its schema. Credentials are not
stored in the cache and are not affected.

When the database schema changes in a newer version, `ghusage` migrates the
cache automatically and keeps a backup copy next to it
(`ghusage.db.bak-v<old version>`). A cache created by a newer version is
refused rather than modified. A damaged database is reported as corrupt
(exit code 5); move or delete the file to start over.

## Sync lock

Only one sync can run per data directory at a time. A sync takes an exclusive
lock on `sync.lock` in the data directory. A second sync fails immediately
with exit code 5:

```text
error: another ghusage sync is already running (lock: /path/to/sync.lock)
```

Report commands that need to sync while another sync is running print a
warning and show the cached data instead. Reading the cache does not need the
lock, so reports and the terminal UI work while a sync runs.

## Multiple accounts

Coverage, pull requests, issues and events are associated with the account
they were fetched for (your account, or the `--user` you analyzed), so
syncing another user does not mark your own periods as synced. Pull requests
are shared between accounts when both were involved.

A pull request you look up with `ghusage pr <URL>` is cached so that it can be
shown again (also with `--offline`). If you are not involved in it (not its
author, no activity of yours in it, not requested as reviewer, not assigned),
it is stored separately and never becomes part of your reports or activity.
Viewing a PR does not replace shared PR, event, repository, or commit data and
does not apply sync snapshots that could mark previously stored activity as
removed. Missing detail is cached for offline viewing; a normal sync updates
the account's activity.

Schema v5 repairs v4 viewed-only relationships when the cache contains reliable
evidence of participation, such as authorship, an account-linked PR event,
review/comment authorship, or a PR commit authored by the account. If the cache
does not prove participation, the relationship stays viewed-only rather than
being guessed. To rebuild ambiguous history, sync the required date range with
`--full` into a separate data directory, inspect the resulting reports, and
use that cache only if it contains all the accounts and periods you need. Keep
the original cache until the replacement has been checked.
Schema v4 did not record whether a repository association existed before a PR
was viewed, so migration retains those ambiguous repository links to avoid
deleting a repository that was already in the account's cache.

## Network behavior

- Up to `--jobs` REST and GraphQL requests run in parallel (default 8,
  maximum 16), plus one search request. Search requests are sent one at a
  time, because several searches at once soon hit GitHub's secondary rate
  limits; searches and the other requests do not hold each other up. Of
  the searches waiting, pull request searches go first, then issue
  searches, then commit searches, and the next page of a search goes
  before a new search.
- Each request times out after 30 seconds and is retried up to 5 attempts in
  total with exponential backoff for timeouts, network errors and HTTP
  500/502/503/504.
- When the primary rate limit is exhausted, `ghusage` waits for the reset if
  it is at most 15 minutes away; otherwise the request fails with a
  rate-limit error. Secondary rate limits and `Retry-After` are honored.
  An exhausted limit holds every request of the same kind (REST, search or
  GraphQL). A secondary limit on a search holds only the searches; REST and
  GraphQL requests go on meanwhile. Any other secondary limit, and any
  `Retry-After` (also on a search), holds every request. A request gives up
  after three rate limits in a row.
- A tenth of each rate limit is kept for the other tools that use the same
  token. Once a response reports that only that much is left (counting the
  requests still in flight, each GraphQL query at the highest cost of a
  query seen so far; the cost of a query is known only once it is
  answered, so before the first answer it is taken as one point),
  `ghusage` sends nothing more of that kind: if
  the reset is at most a minute away it waits for it, otherwise the
  remaining requests of that kind fail without being sent, and the data
  they would fetch is marked `partial` with a reason that names the rate
  limit (`core`, `search` or `graphql`) and its reset time. Until then no
  request is held, so a sync that does not get near the limit is not slowed
  down.
- `--api-budget core=N,search=N,graphql=N` (any of them) caps what one run
  may use of each rate limit: requests for `core` and `search`, points for
  `graphql`. Once a budget is used up, requests of that kind stop the same
  way. Responses `304 Not Modified` are not counted. A GraphQL query's cost
  is known only once it is answered, so the queries in flight when the
  budget runs out can go a little past it.
- Pull requests, commits and issues are synced at the same time. If one of
  them fails as a whole, for example because its search keeps failing (a
  rate limit too far away, or an error that persists after the retries),
  only that data kind is marked `partial`, with the error as reason, and the
  others are still fetched to the end. The error is printed as
  `warning: <kind> sync failed: ...` on stderr and listed in `failures`,
  `sync` exits with code 4, and `cache status` shows the run as
  `incomplete`. Commits use the
  repositories found by the pull request and issue searches, so when one of
  those fails, commits coverage is `partial` as well and says which
  repositories are unknown. The next sync fetches what is missing. A
  rejected token (HTTP 401) stops the whole sync with exit code 3.
- While a search waits for the search rate limit, work that does not need
  its results goes on. For example, the default branches of the repositories
  from step 1 of [How commits are found](#how-commits-are-found) are listed
  without waiting for the commit, pull request and issue searches, and the
  pull requests found by the `involves:` search are fetched while the
  `reviewed-by:` search waits. Pull requests on each page of the
  `involves:` search are fetched as soon as that page arrives, without
  waiting for its later pages. The totals shown for commits and pull requests
  in the progress can therefore grow once the searches finish.
- `GHUSAGE_LOG=debug` (or any `tracing` filter such as
  `ghusage_github=debug`) prints diagnostic logs to stderr.
  At the debug level each GitHub request is logged with its method, path,
  GraphQL operation name, status, duration and size, and a GraphQL query
  also with the rate-limit points it used (`graphql_cost`). A 403 or 429 response
  also shows the `x-ratelimit-*` and `Retry-After` headers and a shortened
  error message, including a 403 that is not a rate limit (for example
  missing permission). A retry for a rate limit shows the same details and
  which limit is waited for (`primary`, `secondary`, `retry-after` or
  `too-many-requests`), and both show when the limit resets
  (`ratelimit_reset`). A GraphQL response with errors shows the type and
  code of each error (`graphql_errors`), but not the error messages. The token
  and GraphQL variables are never logged, but request paths contain
  repository names, so review a log before sharing it.
- At the debug level, a request held back because another request of the
  same kind was rate limited shows how long it was held (`gate_ms`), and a
  rate-limit retry shows which kind is held (`resource`) and for how long
  (`pause_ms`). See
  [Rate limits and network](../reference/limitations.md#rate-limits-and-network).
