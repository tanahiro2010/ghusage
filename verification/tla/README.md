# TLA+ model of the sync protocol

`Sync.tla` models `ghusage sync` as the code at the time of writing does it: one SQLite
transaction per action, crash between any two of them, then another sync.

## Run

Needs Java and `tla2tools.jar` from the
[tlaplus releases](https://github.com/tlaplus/tlaplus/releases) (v1.7.4 used).

```sh
java -XX:+UseParallelGC -cp /path/to/tla2tools.jar tlc2.TLC -workers auto Sync.tla
java -XX:+UseParallelGC -cp /path/to/tla2tools.jar tlc2.TLC -workers auto -config Future.cfg Sync.tla
```

| Config | Result |
|---|---|
| `Sync.cfg` (period ends now) | passes: 4,041,489 distinct states, about 1.5 min on 10 cores |
| `Future.cfg` (period ends ahead of now) | **violates `NoFalseComplete`** (see below) |

## Invariants

- `NoFalseComplete`: a time reported complete holds everything GitHub had there when it was recorded.
- `NotAhead`: nothing is reported complete for a time that had not come when it was recorded.
- `CursorSafe`: every listing cursor, issue cursor and complete pull request state stands for stored data.
- `NoDoubleCount`, `CountsKept`: a resync neither adds to nor lowers a count.

## Action to code

Paths are under `crates/`; `sync/` is `ghusage-app/src/sync/`.

| Action | Code |
|---|---|
| `Activity` | GitHub (not our code) |
| `Start` (lock) | `ghusage-app/src/session.rs:753`, `ghusage-storage/src/store/lock.rs:11` |
| `Start` (coverage, PR states, ranges) | `sync/batch.rs:230`, `:250`, `:256`, `sync/coverage.rs:22` |
| phases run concurrently | `sync/batch.rs:371` |
| `Search` (PRs) | `sync/prs.rs:51` (unchanged test at `:61`) |
| `Search` (issues) | `sync/issues.rs:19`, cursor read `:44` |
| `PhaseFails` | `sync/batch.rs:411` |
| `FetchComplete`, `FetchPartial` (PRs) | `sync/prs.rs:300`, `ghusage-storage/src/store/write.rs:3` |
| `FetchComplete`, `FetchPartial` (issues, cursor only if complete) | `sync/issues.rs:98`-`:111`, `write.rs:406` |
| `FetchError` | `sync/prs.rs:308`, `sync/issues.rs:119` |
| `WriteCoverage` | `sync/prs.rs:367`-`:404`, `sync/issues.rs:147` |
| `PlanListings` | `sync/commits.rs:368` |
| `Left` | `sync/commits.rs:904`, `:919`-`:936` |
| `ListComplete` | `sync/commits.rs:809`, `:831`-`:872` |
| `ListPartial`, `ListError` | `sync/commits.rs:806`-`:822` |
| `PersistRange` | `sync/commits.rs:21`, `:98`, `:176` |
| `Record` (latest record wins) | `ghusage-core/src/coverage.rs:247`, `write.rs:955` |
| `Upsert` (unique event id) | `write.rs:627` |
| `Crash`, `Finish` | any point; the OS releases the file lock |

## Left out

- One range per kind (the hull of the gaps), one tick of overlap, no push time margin.
- Own repositories only: commit search, stale open pull requests, early listings,
  line counts, `sync_runs`, viewed pull requests and removal snapshots are not modelled.
- `SyncLock` is modelled. `Mutation = "noLock"` found no violation before it was stopped
  after 5 minutes, so these invariants do not show that the lock is needed.

## Non-vacuity

Set `Mutation` in `Sync.cfg`; each is reported within seconds:

| Mutation | Violated |
|---|---|
| `coverageFirst` (coverage written before the data) | `NoFalseComplete` |
| `cursorFirst` (cursor written before the data) | `CursorSafe` |
| `cursorOnPartial` | `CursorSafe` |
| `noUnique` (no unique constraint) | `NoDoubleCount` |

## Finding: a period that ends in the future

`--until` is not clamped to the current time (`ghusage-core/src/time.rs:408`-`:411`; a date
such as `--until today` ends at the next midnight), and coverage is recorded up to that end
(`sync/batch.rs:12`).

1. Without any crash, times that have not come are recorded complete (`NotAhead`), so a
   later sync does not fetch them (`sync/coverage.rs:36`). The overlap before the next gap
   only partly makes up for it.
2. With a crash (`Future.cfg`, `NoFalseComplete`):
   1. A commit is pushed; a sync lists the repository and stores the cursor with `end`
      = the future period end.
   2. Another commit is pushed; the sync is killed before the range is written.
   3. The next sync with the same `--until` sees `self.end >= range.end`
      (`sync/commits.rs:928`), does not list the repository again, and records the range
      complete without the second commit.

Both were checked by reading the code; no Rust test reproduces them yet.
