# Formal verification

```sh
scripts/verify.sh              # everything
scripts/verify.sh kani         # or: lean, tla
```

`.github/workflows/proofs.yml` runs the same on pull requests that touch the
verified code, weekly and on demand. It is not a required check. Tool versions:
Kani 0.69.0, Lean as in `lean/lean-toolchain`, TLA+ tools 1.7.4.

On a 10-core Apple silicon Mac a full run took about 23 minutes (Kani, 16
harnesses, 945 s), and 44 minutes while the machine was heavily loaded (Kani
2098 s, TLA+ about 9 minutes).

## What is proved

### Kani (bounded, on the Rust code)

Each result holds for every input within the bound, and says nothing beyond it.

| Code | Property | Bound |
|---|---|---|
| `CoverageStatus::combine` | complete only if non-empty and all complete; order does not matter | 3 statuses |
| coverage kernel, one step (`core/src/coverage.rs`) | the step advances within the range; a point's status is that of the latest records covering it; record order does not matter | 3 records, `u8` times, `start <= end` |
| overall coverage status | complete only if every segment is complete | 7 segments |
| whole coverage kernel | the segments partition the range and have the right status | **1 record** |
| ranges to fetch (`app/src/sync/coverage.rs`) | every gap is covered; ranges stay in the period, are ordered and disjoint | 1 to 4 gaps, `u8` times |
| search splitting (`github/src/search.rs`) | the parts are non-empty, narrower and inside the range; halves partition it; only seconds already returned are left out, except with `CrowdedFirstSecond`, which also skips the first second although it may hold results the search cannot return (the sync reports this) | 5 results, cap 3 |
| `enclosing` (day lookup) | finds the interval of ascending starts | 5 starts |
| `sanitize_line` kernel | no unsafe character in the output; sanitizing twice changes nothing | 4 characters |

That the coverage segments partition the range for 3 records follows from the
step proofs by induction on paper; Kani does not check that argument. The
proofs decide a segment with the status part of the closure in `summarize` only,
so the merging of reasons is not proved.

### Lean (any length, on a model)

`lean/` proves that `sanitize` returns no unsafe or control character, is
idempotent and leaves safe text unchanged. `scripts/verify.sh` fails if they
depend on any axiom other than `propext`, `Classical.choice` and `Quot.sound`.
The theorems are about a
hand-written model. Its agreement with `sanitize_line` is tested, not proved:
`lean/cases.txt` holds 5081 inputs with the Rust output.

### TLA+ (all interleavings, on a model)

`tla/` checks the sync protocol with two processes, one item of each kind, a
clock of 4 ticks and crashes between any two transactions. See
[tla/README.md](tla/README.md); it models a fix that is a separate pull request.

## Not proved

- Anything beyond the bounds above.
- That the Lean and TLA+ models match the Rust code.
- Aggregation, counting, deduplication in SQL, migrations, API decoding, the CLI
  and the TUI. These are covered by tests only.
- Termination of the sync or of `next`-link paging, and that GitHub returns
  results in the order the search assumes.
- Time zones: Kani proves only the lookup. Day boundaries of all zones from 1970
  to 2100 are tested in `crates/ghusage-core/tests/core_platform/zone_transitions.rs`,
  against the tzdata of the machine that runs it.
- That `SyncLock` is needed: the model without it was not checked to the end.
