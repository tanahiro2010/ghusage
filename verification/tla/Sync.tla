-------------------------------- MODULE Sync --------------------------------
(* The ghusage sync protocol as the Rust code does it. Each action maps to  *)
(* file:line in README.md. Each action that changes `db' is one SQLite      *)
(* transaction, so a crash can only fall between actions.                   *)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
  Procs,       \* processes that may run `ghusage sync'
  Prs, Issues, Repos,
  MaxTime,     \* bound on the clock; each activity and each run takes a tick
  FutureUntil, \* TRUE: the period ends at MaxTime (a fixed --until ahead of now)
  Mutation     \* "none", or a deliberate bug used to check the invariants

VARIABLES
  clock, remote,  \* GitHub: times of the activity of each item
  db,             \* the SQLite cache
  lock, run       \* sync.lock and the in-memory state of each process

vars == <<clock, remote, db, lock, run>>

Kinds == {"prs", "commits", "issues"}
Items == Prs \cup Issues \cup Repos
ItemsOf(k) == CASE k = "prs" -> Prs [] k = "issues" -> Issues [] OTHER -> Repos
Times == 1..MaxTime
NoCov == [st |-> "none", at |-> 0]
NoList == [start |-> 0, end |-> 0, at |-> 0]
NoPr == [ver |-> 0, complete |-> FALSE]

Max(S) == IF S = {} THEN 0 ELSE CHOOSE x \in S : \A y \in S : y <= x
Min(S) == CHOOSE x \in S : \A y \in S : x <= y

Idle == [active |-> FALSE]

Init ==
  /\ clock = 0
  /\ remote = [x \in Items |-> {}]
  /\ db = [ events  |-> [x \in Items |-> [t \in Times |-> 0]],
            prState |-> [p \in Prs |-> NoPr],
            issueCur |-> [i \in Issues |-> 0],
            listCur |-> [r \in Repos |-> NoList],
            cov     |-> [k \in Kinds |-> [t \in Times |-> NoCov]] ]
  /\ lock = {}
  /\ run = [p \in Procs |-> Idle]

-----------------------------------------------------------------------------
(* GitHub changes at any moment, also while a sync runs. *)

Activity(x) ==
  /\ clock < MaxTime
  /\ clock' = clock + 1
  /\ remote' = [remote EXCEPT ![x] = @ \cup {clock + 1}]
  /\ UNCHANGED <<db, lock, run>>

-----------------------------------------------------------------------------
(* Writes *)

Upsert(d, x, S) ==
  [d EXCEPT !.events[x] =
     [t \in Times |-> IF t \in S
                      THEN IF Mutation = "noUnique" THEN d.events[x][t] + 1 ELSE 1
                      ELSE d.events[x][t]]]

\* The latest record wins; records of one run that disagree are not complete.
\* A complete record ends where the run started: later times were not observed.
\* Mutation "noClamp" keeps the whole period, as released versions did.
Record(d, k, S, status, now) ==
  LET T == IF status = "complete" /\ Mutation # "noClamp"
           THEN {t \in S : t <= now} ELSE S
  IN
  [d EXCEPT !.cov[k] =
     [t \in Times |->
        IF t \notin T THEN d.cov[k][t]
        ELSE IF d.cov[k][t].at = now /\ d.cov[k][t].st # status
             THEN [st |-> "partial", at |-> now]
             ELSE [st |-> status, at |-> now]]]

-----------------------------------------------------------------------------
(* A run *)

Gaps(k, end) == {t \in 1..end : db.cov[k][t].st # "complete"}

\* One range per kind, from one tick of overlap before the first gap.
RangeOf(k, end, full) ==
  IF full THEN 1..end
  ELSE IF Gaps(k, end) = {} THEN {}
  ELSE Max({1, Min(Gaps(k, end)) - 1}) .. Max(Gaps(k, end))

Start(p, full) ==
  /\ ~run[p].active
  /\ lock = {} \/ Mutation = "noLock"
  /\ clock < MaxTime
  /\ clock' = clock + 1
  /\ lock' = lock \cup {p}
  /\ LET now == clock + 1
         end == IF FutureUntil THEN MaxTime ELSE now
     IN run' = [run EXCEPT ![p] =
          [ active |-> TRUE, now |-> now, full |-> full,
            range |-> [k \in Kinds |-> RangeOf(k, end, full)],
            gaps  |-> [k \in Kinds |-> Gaps(k, end)],
            prState |-> db.prState,
            pc    |-> [k \in Kinds |-> IF RangeOf(k, end, full) = {} THEN "done" ELSE "search"],
            todo  |-> [k \in Kinds |-> {}],
            ok    |-> [k \in Kinds |-> TRUE],
            failed |-> {},
            held  |-> [r \in Repos |-> {}] ]]
  /\ UNCHANGED <<remote, db>>

\* `involves:' and the like match the current update time, from the range
\* start with no upper bound.
Found(p, k) == {x \in ItemsOf(k) : Max(remote[x]) >= Min(run[p].range[k])}

Unchanged(p, x) ==
  /\ ~run[p].full
  /\ IF x \in Prs
     THEN run[p].prState[x].complete /\ run[p].prState[x].ver = Max(remote[x])
     ELSE db.issueCur[x] = Max(remote[x])

\* A search answers completely or partially (some items missing).
Search(p, k, partial) ==
  /\ k # "commits"
  /\ run[p].active /\ run[p].pc[k] = "search"
  /\ \E S \in SUBSET Found(p, k) :
       /\ ~partial => S = Found(p, k)
       /\ run' = [run EXCEPT ![p].todo[k] = {x \in S : ~Unchanged(p, x)},
                             ![p].ok[k] = ~partial,
                             ![p].pc[k] = "fetch"]
  /\ db' = IF Mutation = "coverageFirst"
           THEN Record(db, k, run[p].range[k], "complete", run[p].now)
           ELSE db
  /\ UNCHANGED <<clock, remote, lock>>

\* The whole phase fails: partial coverage over what was not complete.
PhaseFails(p, k) ==
  /\ run[p].active /\ run[p].pc[k] \in {"search", "fetch"}
  /\ k # "commits"
  /\ db' = Record(db, k, run[p].gaps[k], "partial", run[p].now)
  /\ run' = [run EXCEPT ![p].pc[k] = "done", ![p].failed = @ \cup {k}]
  /\ UNCHANGED <<clock, remote, lock>>

StoreState(d, x, S, complete, ver) ==
  IF x \in Prs
  THEN [Upsert(d, x, S) EXCEPT !.prState[x] = [ver |-> ver, complete |-> complete]]
  ELSE IF complete \/ Mutation = "cursorOnPartial"
       THEN [Upsert(d, x, S) EXCEPT !.issueCur[x] = ver]
       ELSE Upsert(d, x, S)

FetchComplete(p, k, x) ==
  /\ run[p].active /\ run[p].pc[k] = "fetch" /\ x \in run[p].todo[k]
  /\ db' = StoreState(db, x, remote[x], TRUE, Max(remote[x]))
  /\ run' = [run EXCEPT ![p].todo[k] = @ \ {x}]
  /\ UNCHANGED <<clock, remote, lock>>

FetchPartial(p, k, x) ==
  /\ run[p].active /\ run[p].pc[k] = "fetch" /\ x \in run[p].todo[k]
  /\ \E S \in SUBSET remote[x] :
       /\ S # remote[x]
       /\ db' = StoreState(db, x, S, FALSE, Max(remote[x]))
  /\ run' = [run EXCEPT ![p].todo[k] = @ \ {x}, ![p].ok[k] = FALSE]
  /\ UNCHANGED <<clock, remote, lock>>

FetchError(p, k, x) ==
  /\ run[p].active /\ run[p].pc[k] = "fetch" /\ x \in run[p].todo[k]
  /\ run' = [run EXCEPT ![p].todo[k] = @ \ {x}, ![p].ok[k] = FALSE]
  /\ UNCHANGED <<clock, remote, db, lock>>

\* Mutation "cursorFirst": the cursor in its own transaction, before the data.
CursorFirst(p, x) ==
  /\ Mutation = "cursorFirst"
  /\ run[p].active /\ run[p].pc["issues"] = "fetch" /\ x \in run[p].todo["issues"]
  /\ db' = [db EXCEPT !.issueCur[x] = Max(remote[x])]
  /\ UNCHANGED <<clock, remote, lock, run>>

WriteCoverage(p, k) ==
  /\ k # "commits"
  /\ run[p].active /\ run[p].pc[k] = "fetch" /\ run[p].todo[k] = {}
  /\ db' = Record(db, k, run[p].range[k],
                  IF run[p].ok[k] THEN "complete" ELSE "partial", run[p].now)
  /\ run' = [run EXCEPT ![p].pc[k] = "done"]
  /\ UNCHANGED <<clock, remote, lock>>

-----------------------------------------------------------------------------
(* Commits: default branch listings with their resume cursors *)

\* A stored listing saw nothing after it started, whatever its period says.
Cursor(r) ==
  LET c == db.listCur[r]
  IN IF c = NoList \/ Mutation = "noClamp" THEN c
     ELSE [c EXCEPT !.end = Min({c.end, c.at})]

\* What is left to list, given the cursor of an interrupted sync.
Left(p, r) ==
  LET range == run[p].range["commits"]
      lo == Min(range)
      hi == Max(range)
      c == Cursor(r)
      usable == ~run[p].full /\ c # NoList /\ c.start <= lo /\ lo <= c.end
      since == Min({c.at, c.end})
      pushed == Max(remote[r])
  IN IF ~usable THEN range
     ELSE IF c.end >= hi \/ pushed < since THEN {}
     ELSE Max({lo, c.end - 1}) .. hi

\* The repository list arrives.
PlanListings(p) ==
  /\ run[p].active /\ run[p].pc["commits"] = "search"
  /\ run' = [run EXCEPT ![p].pc["commits"] = "fetch",
                        ![p].todo["commits"] = {r \in Repos : Max(remote[r]) >= Min(run[p].range["commits"])}]
  /\ UNCHANGED <<clock, remote, db, lock>>

\* A complete listing: commits and cursor in one transaction.
ListComplete(p, r) ==
  /\ run[p].active /\ run[p].pc["commits"] = "fetch" /\ r \in run[p].todo["commits"]
  /\ LET left == Left(p, r)
         c == Cursor(r)
         hi == Max(run[p].range["commits"])
         cur == IF ~run[p].full /\ c # NoList /\ c.start <= Min(run[p].range["commits"])
                   /\ Min(run[p].range["commits"]) <= c.end
                THEN [c EXCEPT !.end = hi]
                ELSE [start |-> Min(run[p].range["commits"]), end |-> hi, at |-> run[p].now]
     IN db' = IF left = {} THEN db
              ELSE [Upsert(db, r, remote[r] \cap left) EXCEPT !.listCur[r] = cur]
  /\ run' = [run EXCEPT ![p].todo["commits"] = @ \ {r}]
  /\ UNCHANGED <<clock, remote, lock>>

\* A partial listing is only kept in memory until the range is written.
ListPartial(p, r) ==
  /\ run[p].active /\ run[p].pc["commits"] = "fetch" /\ r \in run[p].todo["commits"]
  /\ Left(p, r) # {}
  /\ \E S \in SUBSET (remote[r] \cap Left(p, r)) : run' =
       [run EXCEPT ![p].todo["commits"] = @ \ {r}, ![p].ok["commits"] = FALSE,
                   ![p].held[r] = S]
  /\ UNCHANGED <<clock, remote, db, lock>>

ListError(p, r) ==
  /\ run[p].active /\ run[p].pc["commits"] = "fetch" /\ r \in run[p].todo["commits"]
  /\ Left(p, r) # {}
  /\ run' = [run EXCEPT ![p].todo["commits"] = @ \ {r}, ![p].ok["commits"] = FALSE]
  /\ UNCHANGED <<clock, remote, db, lock>>

RECURSIVE UpsertHeld(_, _, _)
UpsertHeld(d, held, R) ==
  IF R = {} THEN d
  ELSE LET r == CHOOSE r \in R : TRUE IN UpsertHeld(Upsert(d, r, held[r]), held, R \ {r})

\* One transaction: the rest of the commits, the listing cursors removed and
\* the coverage of the range. Waits for the pull request and issue searches.
PersistRange(p) ==
  /\ run[p].active /\ run[p].pc["commits"] = "fetch" /\ run[p].todo["commits"] = {}
  /\ run[p].pc["prs"] # "search" /\ run[p].pc["issues"] # "search"
  /\ LET d == UpsertHeld(db, run[p].held, Repos)
         status == IF run[p].ok["commits"] /\ run[p].failed = {} THEN "complete" ELSE "partial"
     IN db' = Record([d EXCEPT !.listCur = [r \in Repos |-> NoList]],
                     "commits", run[p].range["commits"], status, run[p].now)
  /\ run' = [run EXCEPT ![p].pc["commits"] = "done"]
  /\ UNCHANGED <<clock, remote, lock>>

-----------------------------------------------------------------------------

Stop(p) ==
  /\ run' = [run EXCEPT ![p] = Idle]
  /\ lock' = lock \ {p}
  /\ UNCHANGED <<clock, remote, db>>

Finish(p) == run[p].active /\ (\A k \in Kinds : run[p].pc[k] = "done") /\ Stop(p)

\* Killed, or an error that ends the sync (rejected token, cache not
\* writable). The OS drops the file lock.
Crash(p) == run[p].active /\ Stop(p)

Next ==
  \/ \E x \in Items : Activity(x)
  \/ \E p \in Procs :
       \/ \E full \in BOOLEAN : Start(p, full)
       \/ Finish(p) \/ Crash(p) \/ PlanListings(p) \/ PersistRange(p)
       \/ \E k \in Kinds :
            \/ \E partial \in BOOLEAN : Search(p, k, partial)
            \/ PhaseFails(p, k) \/ WriteCoverage(p, k)
            \/ \E x \in ItemsOf(k) : k # "commits" /\
                 (FetchComplete(p, k, x) \/ FetchPartial(p, k, x) \/ FetchError(p, k, x))
       \/ \E r \in Repos : ListComplete(p, r) \/ ListPartial(p, r) \/ ListError(p, r)
       \/ \E i \in Issues : CursorFirst(p, i)

Spec == Init /\ [][Next]_vars

Symmetry == Permutations(Procs)

-----------------------------------------------------------------------------

Has(x, S) == \A t \in S : db.events[x][t] > 0

\* A range reported complete holds everything GitHub had when it was recorded.
NoFalseComplete ==
  \A k \in Kinds, t \in Times :
    db.cov[k][t].st = "complete" =>
      \A x \in ItemsOf(k) : (t \in remote[x] /\ t <= db.cov[k][t].at) => db.events[x][t] > 0

\* Nothing is reported complete for a time that had not come yet.
NotAhead ==
  \A k \in Kinds, t \in Times :
    db.cov[k][t].st = "complete" => t <= db.cov[k][t].at

\* Every cursor stands for data that is in the cache.
CursorSafe ==
  /\ \A i \in Issues : Has(i, {t \in remote[i] : t <= db.issueCur[i]})
  /\ \A x \in Prs : db.prState[x].complete =>
       Has(x, {t \in remote[x] : t <= db.prState[x].ver})
  /\ \A r \in Repos : LET c == db.listCur[r] IN
       c # NoList => Has(r, {t \in remote[r] : c.start <= t /\ t <= c.end /\ t <= c.at})

NoDoubleCount == \A x \in Items, t \in Times : db.events[x][t] <= 1

\* A sync never lowers a count (with NoDoubleCount: a resync leaves them).
CountsKept == [][\A x \in Items, t \in Times : db'.events[x][t] >= db.events[x][t]]_vars
=============================================================================
