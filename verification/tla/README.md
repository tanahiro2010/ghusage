# TLA+ model of the sync protocol

`Sync.tla` models `ghusage sync`: one SQLite transaction per action, crash between any
two of them, then another sync.

**Depends on the `fix/future-coverage` pull request** (`fix(sync): do not record time after
the sync started as complete`). The model describes the code with that fix. Until it is
merged, the code behaves like `Mutation = "noClamp"` (`FutureOld.cfg`).

## Run

Needs Java and `tla2tools.jar` from the
[tlaplus releases](https://github.com/tlaplus/tlaplus/releases) (v1.7.4 used).

```sh
scripts/verify.sh tla    # from the repository root; runs every row below and the mutations
java -XX:+UseParallelGC -cp /path/to/tla2tools.jar tlc2.TLC -workers auto -config Future.cfg Sync.tla
```

| Config | Result |
|---|---|
| `Sync.cfg` (period ends now) | passes: 4,041,489 distinct states, about 1.5 min on 10 cores |
| `Future.cfg` (period ends ahead of now) | passes: 5,246,115 distinct states |
| `FutureOld.cfg` (the same, without the fix) | **violates `NoFalseComplete`** (see below) |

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
| `Cursor`, `Left` | `sync/commits.rs`, `ListedBefore::load` and `left_to_list` |
| `ListComplete` | `sync/commits.rs:809`, `:831`-`:872` |
| `ListPartial`, `ListError` | `sync/commits.rs:806`-`:822` |
| `PersistRange` | `sync/commits.rs:21`, `:98`, `:176` |
| `Record` (latest record wins, complete ends at the run start) | `ghusage-core/src/coverage.rs`, `write.rs:955`, `sync/batch.rs` `record` |
| `Upsert` (unique event id) | `write.rs:627` |
| `Crash`, `Finish` | any point; the OS releases the file lock |

## Left out

- One range per kind (the hull of the gaps), one tick of overlap, no push time margin.
- Own repositories only: commit search, stale open pull requests, early listings,
  line counts, `sync_runs`, viewed pull requests and removal snapshots are not modelled.
- `SyncLock` is modelled. `Mutation = "noLock"` found no violation before it was stopped
  after 5 minutes, so these invariants do not show that the lock is needed.

## Non-vacuity

Set `Mutation` in `Sync.cfg`; each is reported within seconds (`scripts/verify.sh` does):

| Mutation | Violated |
|---|---|
| `coverageFirst` (coverage written before the data) | `NoFalseComplete` |
| `cursorFirst` (cursor written before the data) | `CursorSafe` |
| `cursorOnPartial` | `CursorSafe` |
| `noUnique` (no unique constraint) | `NoDoubleCount` |

## Finding: a period that ends in the future

`--until` is not clamped to the current time (a date such as `--until today` ends at the
next midnight), and released versions recorded coverage up to that end.

1. Without any crash, times that have not come were recorded complete (`NotAhead`), so a
   later sync did not fetch them.
2. With a crash (`FutureOld.cfg`, `NoFalseComplete`):
   1. A commit is pushed; a sync lists the repository and stores the cursor with `end`
      = the future period end.
   2. Another commit is pushed; the sync is killed before the range is written.
   3. The next sync with the same `--until` does not list the repository again and
      records the range complete without the second commit.

The `fix/future-coverage` pull request reproduces both with Rust tests and fixes them: a
complete record ends at the run start, and a stored listing ends no later than when it was
made. It also cuts complete records written by older versions at their recording time; the
model starts from an empty cache and does not cover that.
