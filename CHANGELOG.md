# Changelog

## [v0.6.0](https://github.com/tanahiro2010/ghusage/compare/v0.5.2...v0.6.0) - 2027-01-02

- perf(github): ask the first page of the repository list conditionally by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/199
- feat(app): say in the result when it was not fetched from GitHub by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/200
- fix(cache): hide private repository names in cache status output by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/202
- fix(sync): do not recheck open pull requests of unreadable repositories by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/204
- test(github): make the unpaced search pages test independent of machine speed by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/205
- fix(pr): hide team slugs of private repositories in redacted timelines by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/203

## [v0.5.2](https://github.com/tanahiro2010/ghusage/compare/v0.5.1...v0.5.2) - 2027-01-02

- perf(storage): lower the SQLite page cache to 2 MiB by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/194
- fix(sync): do not record time after the sync started as complete by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/196
- test: add Kani, Lean and TLA+ verification of core logic by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/197

## [v0.5.1](https://github.com/tanahiro2010/ghusage/compare/v0.5.0...v0.5.1) - 2026-12-31

- perf(core): map instants to local dates through precomputed day starts by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/189
- ci: run tests with cargo-nextest and save Rust caches only from dev by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/183
- ci(bench): build both sides in parallel and cache the base binaries by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/181
- perf(app): hand the loaded dataset to reports without copying it by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/192

## [v0.5.0](https://github.com/tanahiro2010/ghusage/compare/v0.4.0...v0.5.0) - 2026-12-31

- ci(release): publish the packages built for the tag by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/136
- ci(release): publish the platform packages in parallel by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/138
- feat(app): store sync consent per API host and authentication source by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/148
- fix(core): count instants in a fold across midnight on the day that contains them by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/149
- fix(core): keep truncated text within its width with emoji presentation selectors by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/150
- perf(github): send search requests one at a time by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/151
- feat!: ask for consent before the first GitHub API request by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/152
- feat(github): keep a rate limit reserve and add an API budget by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/153
- feat(sync)!: ask before a large sync and report what a sync used by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/154
- docs: describe consent, rate limit care and upgrading scripts by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/155
- fix(github): pace only the limited resource after a secondary rate limit by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/159
- fix(github): show the GraphQL quota that GraphQL reports by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/160
- perf(sync): send pull request searches first and without waiting for other requests by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/161
- perf(github): pause only searches after a secondary limit on a search by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/166
- perf(sync): leave the user's own repositories out of commit search by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/167
- perf(sync): search pull requests and issues again only from an hour before by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/168
- perf(sync): fetch commit line counts while pull requests are fetched by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/169
- perf(sync): fetch pull requests as each involves search page arrives by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/173
- perf(tui): reuse report datasets between views by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/175
- test(tui): check responsiveness without a wall-clock limit by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/185
- fix(tui): refuse to open the screen when stdout is not a terminal by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/187

## [v0.4.0](https://github.com/tanahiro2010/ghusage/compare/v0.3.0...v0.4.0) - 2026-12-28

- docs: add japanese contribute guideline by @T-b-t-nchos in https://github.com/tanahiro2010/ghusage/pull/97
- chore(deps): bump the cargo-minor-and-patch group with 2 updates by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/98
- chore(deps): bump rusqlite from 0.43.0 to 0.44.0 by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/99
- chore(deps): bump the cargo-minor-and-patch group with 3 updates by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/101
- perf(github): reuse unchanged REST responses with conditional requests by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/102
- fix(sync): send the account check conditionally by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/103
- perf(github): continue commit search from the last committer date by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/104
- ci: build test binaries with line tables only by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/105
- test: serve several accounts from the end-to-end fixture by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/106
- perf: halve report and TUI peak memory by not copying the dataset by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/111
- perf(sync): read public repository names without loading events by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/112
- perf(tui): build only the table rows that fit on screen by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/109
- fix(sync): keep a searched repository when its name leads to another one by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/108
- perf(sync): start commit listings before the repository list arrives by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/110
- fix(github): hold every request of a rate-limited resource by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/107
- feat(report): add a commit list report by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/113
- fix(sync): count pull requests the subject only merged by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/114
- perf(storage): avoid copying event ids and text columns when loading a period by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/115
- perf(github): stop keeping copies of fetched JSON during sync by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/117
- perf(github): spread requests when little rate limit is left by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/116
- test(sync): make the issue search rate limit test independent of request order by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/118
- perf(core): store rarely set event details out of line by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/119
- chore(deps): bump the cargo-minor-and-patch group with 3 updates by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/120
- perf(sync): keep default branch listings of an interrupted sync by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/121
- docs(metrics): state that PR commits cover synced pull requests only by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/122
- test(github): cover unreadable search results and rate-limit quota reports by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/123
- fix(sync): keep stored commits and permissions independent of fetch order by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/124
- refactor(sync): own the store and report cells in the shared sync state by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/125
- perf(sync): skip lookups of repositories in the repository list by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/127
- perf(github): fetch issues and repository details several per query by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/128
- fix(sync): keep the visibility of listed repositories found by commit search by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/129
- ci: cut releases from dev with tagpr by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/131
- chore: merge the release branch into dev by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/132
- fix(ci): make the version script executable by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/134
- ci(release): label pull requests with their version bump by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/135

## [v0.3.0](https://github.com/tanahiro2010/ghusage/compare/v0.2.0...v0.3.0) - 2026-12-09

- perf(metrics): aggregate report sections in one pass by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/52
- perf(storage): increase SQLite page cache by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/53
- fix(metrics): count own commits in squash-merged pull requests of others by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/54
- feat(cli): rename --concurrency to -j/--jobs and read GHUSAGE_JOBS by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/55
- perf(sync): check the remembered account while the sync starts by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/56
- feat(sync): fetch line counts by default on the first sync and in CI by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/58
- perf(github): fetch pull requests in batches by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/59
- feat(github): log GraphQL operations and rate-limit details at debug level by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/65
- perf(sync): keep fetching while a search waits for a rate limit by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/68
- perf(github): lower the GraphQL cost of pull request queries by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/67
- fix(sync): keep the other phases when one phase fails by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/69
- ci: mark benchmark changes only when the median moves too by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/71
- fix(sync): find pull requests and issues updated during a sync by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/72
- fix(storage): attribute shared check runs to one pull request deterministically by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/73
- ci: run platform-independent tests on one runner for dev by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/74
- perf(github): pause all searches after a search rate limit by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/75
- refactor(metrics): avoid single-use lifetime warnings on the MSRV compiler by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/76
- fix(storage): tighten the permissions of an existing default data directory by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/77
- ci: check that the terminal UI restores the terminal after q, SIGTERM and SIGHUP by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/78
- test(github): pass the search start to the rate limit tests by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/80
- ci: ignore benchmark changes below the timer resolution by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/79
- fix(cli): decide again whether to sync after the account changes by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/81
- fix(storage): notice removed checks of a shared head from any pull request by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/82
- test(github): keep searches queued before the pacing ends spaced by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/83
- ci: say the latency bench reports times in 0.1 ms steps by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/84
- fix(github): keep paced searches spaced while they wait for a request slot by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/85
- chore(deps): replace the yanked pin-project-lite 0.2.18 with 0.2.19 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/90
- chore(deps): bump the cargo-minor-and-patch group with 3 updates by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/88
- chore(deps): bump actions/download-artifact from 7 to 8 by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/86
- chore(deps): bump actions/github-script from 8 to 9 by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/87
- chore(deps): bump the cargo-minor-and-patch group with 3 updates by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/94
- chore(deps): update serde_json to 1.0.157 and replace the yanked serde 1.0.229 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/95
- ci: build the integration tests of each crate as one binary by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/89
- perf(sync): fetch repository details concurrently by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/91
- chore(release): prepare 0.3.0 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/93
- chore(release): release 0.3.0 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/96

## [v0.2.0](https://github.com/tanahiro2010/ghusage/compare/v0.1.6...v0.2.0) - 2026-11-24

- feat(time): prototype Jiff migration by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/18
- feat(time): complete chrono to jiff migration by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/19
- chore(deps): bump signal-hook from 0.3.18 to 0.4.6 by @dependabot[bot] in https://github.com/tanahiro2010/ghusage/pull/17
- ci: centralize Rust toolchain and dependency checks by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/21
- fix(ci): pin toolchain action with input support by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/22
- ci: add manual CI speed benchmark workflow by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/23
- test: tolerate additional timeout retries on ARM by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/24
- fix(ci): use runner temp path in benchmark workflow by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/25
- fix(ci): support binary-only packages in split benchmark by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/26
- ci: reuse repository toolchain setup across workflows by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/27
- ci: establish workspace lint policy by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/28
- refactor(clippy): apply machine-applicable lint fixes by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/29
- fix(sync): skip copies of commits that commit search finds in other repositories by @yuu61 in https://github.com/tanahiro2010/ghusage/pull/12
- refactor(visibility): restrict unreachable public items by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/30
- refactor: split large application modules by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/31
- refactor: split remaining large modules by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/32
- refactor(tui): split app and ui modules by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/33
- refactor: complete issue 11 structural cleanup by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/41
- feat(domain): model coverage, viewed pull requests, and repository references by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/42
- fix(storage): isolate viewed pull requests from activity by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/44
- chore(ci): complete workspace lint rollout by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/47
- chore(workflow): add pull request merge guidance by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/48
- perf(report): reduce large cache report latency by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/49
- chore(release): prepare 0.2.0 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/50
- chore(release): release 0.2.0 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/51

## [v0.1.6](https://github.com/tanahiro2010/ghusage/compare/v0.1.5...v0.1.6) - 2026-11-22

- chore: release 0.1.6 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/10

## [v0.1.5](https://github.com/tanahiro2010/ghusage/compare/v0.1.4...v0.1.5) - 2026-11-22

- chore: release 0.1.5 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/9

## [v0.1.4](https://github.com/tanahiro2010/ghusage/compare/v0.1.3...v0.1.4) - 2026-11-22

- chore: release 0.1.4 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/7

## [v0.1.3](https://github.com/tanahiro2010/ghusage/compare/v0.1.2...v0.1.3) - 2026-11-22

- docs: note that primary rate-limit waits were checked against the real API by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/5
- chore: release 0.1.3 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/6

## [v0.1.2](https://github.com/tanahiro2010/ghusage/compare/v0.1.1...v0.1.2) - 2026-11-22

- docs: serve the documentation site from ghusage.under18.dev by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/3
- chore: release 0.1.2 by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/4

## [v0.1.1](https://github.com/tanahiro2010/ghusage/commits/v0.1.1) - 2026-11-21

- Release 0.1.1: faster sync, terminal UI dashboard and fixes by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/1
- ci: publish packed tarballs by path by @tanahiro2010 in https://github.com/tanahiro2010/ghusage/pull/2
