# Privacy

## What leaves your machine

- `ghusage` talks only to the GitHub API: `https://api.github.com` by
  default, or the endpoints set with `GHUSAGE_API_URL` /
  `GHUSAGE_GRAPHQL_URL`. Every request is a read; `ghusage` never changes
  anything on GitHub.
- There is **no telemetry**, no analytics and no update check.
- Your token is sent only to the configured API endpoint, in the
  `Authorization` header. Pagination links pointing to another host are
  rejected so the token cannot be forwarded elsewhere.
- Opening a link from the terminal UI (`o`) hands a `https://github.com` URL
  to your browser.
- Nothing is sent until you have allowed ghusage to use the GitHub API,
  either in the terminal or with `--yes`, `GHUSAGE_ALLOW_SYNC=1` or `CI`
  (see [Consent](../guide/syncing.md#consent-before-the-first-request)).
- With `--offline`, nothing is sent at all.

## What is stored locally

Fetched data is stored in a SQLite database, `ghusage.db`, in the data
directory (see [Syncing and the cache](../guide/syncing.md#data-directory)):
repositories, pull requests, issues, commits, reviews, comments, review
threads, timeline events, CI results, line counts of commits and pull
requests, coverage and sync history, for the accounts you analyzed. It may contain private repository names, titles and
metadata that your token can read. Commits you open with `ghusage commit` or
in the terminal UI are stored with their message, changed file names and
diffs (the file contents that changed), so they can be shown again offline.
Some REST responses (such as your account, your repository listing and the
commit lists of your repositories' default branches) are also kept as GitHub sent
them, to be [reused when they have not changed](../guide/syncing.md#unchanged-responses);
they are stored under a hash of the token, never the token itself.

- Tokens are **never** written to the cache, to logs or to output. Error
  messages do not include them.
- The cache is a normal file protected by your user account's file
  permissions. On macOS and Linux, `ghusage` keeps the default data
  directory readable only by you (`0700`), including one that already
  exists, and the database and lock files as `0600`. A directory you chose
  (with `--data-dir` or `GHUSAGE_DATA_DIR`) keeps its permissions, with a
  warning when other users can access it. Treat the cache like other files that contain your work
  data.
- `ghusage cache clear` deletes all cached GitHub data (the empty database
  file remains). Deleting the data directory removes everything.
- `--no-cache` keeps fetched data in memory only for the duration of one
  command.

### Consent file

Your answer to the consent question is stored in `consent.json` in the data
directory, with the same permissions as the database. Each entry holds the
API URL, the credential source (`gh`, `GH_TOKEN`, `GITHUB_TOKEN`, or the path
of the token file), the version of the consent text you agreed to, when you
agreed, and the login and node ID of the account the first request
confirmed. The token is not stored. `--yes`, `GHUSAGE_ALLOW_SYNC=1` and `CI`
store nothing. `ghusage consent` shows the entries and
`ghusage consent revoke` removes them.

## Exports

JSON, CSV and Markdown output are often shared or committed somewhere, so
by default they hide information about private and internal repositories: repository
names become `<owner>/repo-<hash>` (with `private` as owner for repositories
you do not own), pull request and issue titles become `[private]`, and URLs,
file paths, team slugs of review requests, label names, previous titles and CI check names are removed. The
numbers do not change.

Pass `--include-private` to include real names, titles and URLs.

The following are **not** hidden: logins of people (including other
participants in private repositories), GitHub node IDs, timestamps and
counts. Review an export before publishing it.

Table output and the terminal UI show real names, because they are displayed
only to you.

To exclude private repositories entirely, use `--public-only`: private
repositories are then neither fetched nor shown.

## Terminal safety

Text from GitHub (titles, logins, repository names, label names, commit
messages, file names, diffs, error messages) is stripped of control
characters and escape sequences before it is printed, so content on GitHub cannot inject terminal escape codes. CSV
cells that start with `=`, `+`, `-` or `@` are prefixed with `'` to prevent
spreadsheet formula injection.
