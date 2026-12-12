---------------------------- MODULE LeaseHandoff ----------------------------
(***************************************************************************)
(* The expired-lease handoff between claim, worker and reaper in          *)
(* runledger-postgres. One job_queue row per job; time is an integer      *)
(* clock that advances only in Tick, so a lease can expire between any two *)
(* worker statements.                                                     *)
(*                                                                         *)
(* Granularity, true to PostgreSQL READ COMMITTED as the code uses it:     *)
(*  - Claim is one step: claim_ids.sql locks candidates FOR UPDATE SKIP    *)
(*    LOCKED, and the lease UPDATE plus job_attempts insert run in the     *)
(*    same transaction while those locks are held.                        *)
(*  - A reaper pass is one step: every row it writes was locked by its     *)
(*    batch lookup (FOR UPDATE OF jq SKIP LOCKED) and stays locked until   *)
(*    commit. The step abstracts time spent waiting inside the batch.     *)
(*    PostgreSQL tests check the retry clock after a contended lock wait. *)
(*  - Progress and success lock and validate a live lease, then recheck   *)
(*    expiry in the UPDATE while holding that row lock.                   *)
(*  - Heartbeat begins a transaction, then locks and writes. Expiry uses  *)
(*    transaction time for renewal and wall time for the fence.           *)
(*  - Handler failure and worker release take two steps (lock and check,    *)
(*    then UPDATE) because the clock can pass the lease expiry between     *)
(*    them while the lock is held.                                         *)
(* A statement that must wait for a row lock is disabled until the holder  *)
(* finishes and then evaluates its WHERE against the row as it is then,    *)
(* which is how READ COMMITTED re-checks an UPDATE after a lock wait.      *)
(*                                                                         *)
(* The decoder is not modeled. Whether the reaper's decode accepts a row   *)
(* is the opaque input Malformed, plus PostgreSQL 'infinity' in            *)
(* next_run_at, which rows/lease.rs rejects. The row-shape harness         *)
(* (tests/lease_row_shapes.rs) checks the real decoder.                    *)
(***************************************************************************)
EXTENDS Integers, FiniteSets

CONSTANTS
    Scenario,               \* initial rows and workers (see Scenarios)
    \* Each configuration selects the implementation predicates and bounds.
    DeferColumn,            \* column updated when the reaper reports a deferral
    ReaperOrder,            \* ordering key for a bounded reaper batch
    ReaperSelectsNonFinite, \* whether the schedule-based selector admits non-finite schedules
    ReleaseLookupFenced,    \* worker release qualifies only an exact identity with a decodable future expiry
    ReleaseWriteFenced,     \* worker release UPDATE rechecks expiry against its wall clock
    FailureRetryFenced,     \* failure_transition.rs handler retry UPDATE rechecks expiry
    FailureDeadLetterFence, \* "none", "predicate" (zero rows accepted), or "checked" (abort on zero rows)
    ProgressWriteFenced, SuccessWriteFenced,  \* progress.rs and success.rs UPDATE fences
    HeartbeatFence,         \* heartbeat.rs uses "wall"; mutants use "transaction" or "none"
    ReaperOnTime,           \* scheduling assumption: TRUE starts every pass the moment it is due
                            \* (a pass takes no time); FALSE lets a pass start late
    ClaimChecksBudget,      \* claim_ids.sql requires attempt < max_attempts
    IdentityNamesClaim,     \* job_queue.claim_generation: a JobLeaseIdentity names its claim instance, so a
                            \* reclaim that repeats (job, run, attempt, worker) does not match an older task
    \* Bounds
    MaxAttempts, LeaseDuration, RetryDelay, ReaperInterval, BatchSize,
    MaxTime, MaxPasses, MaxClaims

NoOwner == "none"
NoTime == -1
Inf == 1000          \* PostgreSQL 'infinity': later than every model time
Origins == {"none", "DIRECT", "PRESTART"}   \* job_attempts.claim_origin of the current attempt

Min(a, b) == IF a < b THEN a ELSE b
Max(a, b) == IF a > b THEN a ELSE b

Row(status, attempt, owner, expires, nextRun, origin, started, claim) ==
    [status |-> status, attempt |-> attempt, owner |-> owner, expires |-> expires,
     nextRun |-> nextRun, deferredUntil |-> NoTime, origin |-> origin, started |-> started, claim |-> claim]

(* ---------------------------- Scenarios -------------------------------- *)
(* "fencing": one due PENDING job, two live workers, the reaper may defer *)
(*   a valid row after workflow-run lock preparation fails (batch.rs). *)
(* "reaper_progress": an older expired lease the decoder rejects and a    *)
(*   younger healthy expired lease, both left by a worker that is gone.   *)
(* "malformed_batch": two expired leases that always fail decoding.      *)
(* "silent_skip": an expired lease a non-library writer left with         *)
(*   next_run_at = 'infinity', beside a healthy expired lease.            *)
(* "attempt_budget": a PENDING row a non-library writer left with         *)
(*   attempt = max_attempts.                                              *)
Jobs ==
    CASE Scenario \in {"fencing", "copied_identity"} -> {"job"}
      [] Scenario = "reaper_progress" -> {"older_malformed", "younger_healthy"}
      [] Scenario = "malformed_batch" -> {"older_malformed", "younger_malformed"}
      [] Scenario = "mixed_retry" -> {"older_malformed", "younger_infinite"}
      [] Scenario = "silent_skip" -> {"infinite_retry", "younger_healthy"}
      [] Scenario = "unreadable_expiry" -> {"missing_expiry", "infinite_expiry", "younger_healthy"}
      [] Scenario = "attempt_budget" -> {"exhausted"}

Malformed == CASE Scenario = "reaper_progress" -> {"older_malformed"}
               [] Scenario = "malformed_batch" -> Jobs
               [] Scenario = "mixed_retry" -> {"older_malformed"}
               [] OTHER -> {}

ActiveWorkers ==
    CASE Scenario \in {"fencing", "copied_identity"} -> {"w1", "w2"}
      [] Scenario = "attempt_budget" -> {"w1"}
      [] OTHER -> {}

AllowContention == Scenario = "fencing"

InitialNow == IF Scenario \in {"reaper_progress", "malformed_batch", "mixed_retry", "silent_skip", "unreadable_expiry"} THEN 2 ELSE 0

InitialRow(j) ==
    CASE j = "job" -> Row("PENDING", 0, NoOwner, NoTime, 0, "none", FALSE, 0)
      [] j = "older_malformed" -> Row("LEASED", 1, "w0", 0, 0, "DIRECT", TRUE, 1)
      [] j = "missing_expiry" -> Row("LEASED", 1, "w0", NoTime, 0, "DIRECT", TRUE, 1)
      [] j = "infinite_expiry" -> Row("LEASED", 1, "w0", Inf, 0, "DIRECT", TRUE, 3)
      [] j = "infinite_retry" -> Row("LEASED", 1, "w0", 0, Inf, "DIRECT", TRUE, 1)
      [] j \in {"younger_healthy", "younger_malformed"} -> Row("LEASED", 1, "w0", 1, 0, "DIRECT", TRUE, 2)
      [] j = "younger_infinite" -> Row("LEASED", 1, "w0", 1, Inf, "DIRECT", TRUE, 2)
      [] j = "exhausted" -> Row("PENDING", MaxAttempts, NoOwner, NoTime, 0, "DIRECT", TRUE, 0)

InitialClaims == IF Scenario = "unreadable_expiry" THEN 3 ELSE IF Scenario \in {"reaper_progress", "malformed_batch", "mixed_retry", "silent_skip"} THEN 2 ELSE 0

(* Each worker task holds one handle: the JobLeaseIdentity it was given,  *)
(* plus the ghost claim instance that created it.                         *)
Handle(c, j, a, w, phase) == [claim |-> c, job |-> j, attempt |-> a, worker |-> w, phase |-> phase]

VARIABLES
    row,            \* job_queue row per job
    now,            \* clock_timestamp()
    handles,        \* in-flight worker tasks
    nextClaim,      \* ghost: claim instances created so far
    dead,           \* ghost: claim instances whose lease has expired or been replaced (sticky)
    staleWrite,     \* ghost: a worker statement changed a row under a dead claim instance
    reaperNextAt,   \* when the reaper loop starts its next pass (runtime reaper/cadence.rs)
    passes,         \* reaper passes so far
    waitPasses,     \* passes since this row's lease expired in which it was not reaped
    retryDue,       \* earliest pass owed after the most recent deferral report (initially 0)
    silentPasses    \* due passes without a report since the most recent deferral or expiry

vars == <<row, now, handles, nextClaim, dead, staleWrite,
          reaperNextAt, passes, waitPasses, retryDue, silentPasses>>

Live(r, t) == r.status = "LEASED" /\ r.expires \notin {NoTime, Inf} /\ r.expires > t
\* Requirement for the progress counters, independent of every selector switch:
\* the reaper owes inspection at expiry and for every unreadable lease expiry.
InspectionRequired(r, t) ==
    r.status = "LEASED" /\ (r.expires \in {NoTime, Inf} \/ r.expires <= t)

LiveClaims(rows, t) == {rows[j].claim : j \in {k \in Jobs : rows[k].status = "LEASED" /\ ~InspectionRequired(rows[k], t)}}

\* rows/lease.rs decode_leased and the opaque
\* Malformed input.
DecodesOk(j, r) == j \notin Malformed /\ r.nextRun # Inf /\ r.expires \notin {NoTime, Inf}

\* The live-lease identity every worker statement matches: run_number, attempt,
\* worker_id, claim_generation and status (heartbeat.rs, common.rs,
\* failure.rs). The progress and success UPDATEs repeat these fields, but only
\* their expiry check can change the result: each runs under the row lock that its
\* lookup took after matching the identity. advance.rs is not modeled.
Matches(h, r) ==
    /\ r.status = "LEASED" /\ r.attempt = h.attempt /\ r.owner = h.worker
    /\ IdentityNamesClaim => r.claim = h.claim

\* A successful release classification or failure lookup holds the row until UPDATE.
Unlocked(j) == ~\E h \in handles : h.job = j /\ h.phase[1] \in {"releasing", "failing", "progress", "success"}

\* Ghost bookkeeping after a step that is not a reaper pass.
Book(newRow, newNow, newClaims) ==
    /\ dead' = dead \cup ((1..newClaims) \ LiveClaims(newRow, newNow))
    /\ waitPasses' = [j \in Jobs |-> IF InspectionRequired(newRow[j], newNow) THEN waitPasses[j] ELSE 0]
    /\ retryDue' = [j \in Jobs |-> IF InspectionRequired(newRow[j], newNow) THEN retryDue[j] ELSE 0]
    /\ silentPasses' = [j \in Jobs |-> IF InspectionRequired(newRow[j], newNow) THEN silentPasses[j] ELSE 0]

InitWith(initialHandles) ==
    /\ row = [j \in Jobs |-> InitialRow(j)]
    /\ now = InitialNow
    /\ handles = initialHandles
    /\ nextClaim = InitialClaims
    /\ dead = (1..InitialClaims) \ LiveClaims([j \in Jobs |-> InitialRow(j)], InitialNow)
    /\ staleWrite = FALSE
    /\ reaperNextAt = InitialNow
    /\ passes = 0
    /\ waitPasses = [j \in Jobs |-> 0]
    /\ retryDue = [j \in Jobs |-> 0]
    /\ silentPasses = [j \in Jobs |-> 0]

Init == InitWith({})

(* ------------------------------ Clock ---------------------------------- *)
Tick ==
    /\ now < MaxTime
    /\ ReaperOnTime => ~(passes < MaxPasses /\ now >= reaperNextAt)
    /\ now' = now + 1
    /\ Book(row, now + 1, nextClaim)
    /\ UNCHANGED <<row, handles, nextClaim, staleWrite, reaperNextAt, passes>>

(* ------------------------------ Claim ---------------------------------- *)
\* claim_ids.sql candidate lock, claim.rs lease UPDATE,
\* claim.rs job_attempts insert with claim_origin. origin "DIRECT" is a
\* direct claim; "PRESTART" is claim_prestart_jobs (WORKER_PRESTART).
Claim(w, j, origin) ==
    /\ nextClaim < MaxClaims
    /\ Unlocked(j)                                   \* SKIP LOCKED
    /\ row[j].status = "PENDING"
    /\ row[j].nextRun <= now /\ row[j].nextRun # Inf     \* claim_ids.sql
    /\ ClaimChecksBudget => row[j].attempt < MaxAttempts
    /\ LET c == nextClaim + 1
           r == [row[j] EXCEPT !.status = "LEASED", !.attempt = @ + 1, !.owner = w,
                               !.nextRun = Min(@, now), !.expires = now + LeaseDuration,
                               !.origin = origin, !.started = FALSE, !.claim = c]
           newRow == [row EXCEPT ![j] = r]
       IN /\ row' = newRow
          /\ nextClaim' = c
          /\ handles' = handles \cup {Handle(c, j, r.attempt, w, <<"holding">>)}
          /\ Book(newRow, now, c)
    /\ UNCHANGED <<now, staleWrite, reaperNextAt, passes>>

(* ----------------------------- Worker ---------------------------------- *)
\* heartbeat.rs: BEGIN fixes now(), before timeout setup or a lock wait.
\* A continuing caller may present its identity again after the SQL call returns.
ReturnToCaller(h) == handles' = (handles \ {h}) \cup {[h EXCEPT !.phase = <<"holding">>]}

\* The managed worker exits after release or settlement. The public-API
\* scenario retains its Copy identity across the same transaction boundaries.
EndTaskCall(h) == IF Scenario = "copied_identity" THEN ReturnToCaller(h) ELSE handles' = handles \ {h}

HeartbeatBegin(h) ==
    /\ h.phase[1] = "holding"
    /\ handles' = (handles \ {h}) \cup {[h EXCEPT !.phase = <<"heartbeat", now>>]}
    /\ UNCHANGED <<row, now, nextClaim, dead, staleWrite, reaperNextAt,
                   passes, waitPasses, retryDue, silentPasses>>

Heartbeat(h) ==
    /\ h.phase[1] = "heartbeat"
    /\ Unlocked(h.job)
    /\ LET start == h.phase[2]
           r == row[h.job]
           fence == CASE HeartbeatFence = "wall" -> Live(r, now)
                      [] HeartbeatFence = "ordered" -> r.expires > now
                      [] HeartbeatFence = "transaction" -> Live(r, start)
                      [] HeartbeatFence = "none" -> TRUE
           write == Matches(h, r) /\ fence
           newRow == IF write THEN [row EXCEPT ![h.job].expires = start + LeaseDuration] ELSE row
       IN /\ row' = newRow
          /\ staleWrite' = (staleWrite \/ (write /\ h.claim \in dead))
          /\ Book(newRow, now, nextClaim)
    /\ ReturnToCaller(h)
    /\ UNCHANGED <<now, nextClaim, reaperNextAt, passes>>

\* The worker locks and validates a live lease before progress, success or failure.
\* The failure retry uses completion_base_at sampled at its lookup.
WorkerLookup(h, phase) ==
    /\ h.phase[1] = "holding" /\ Unlocked(h.job)
    /\ Matches(h, row[h.job]) /\ Live(row[h.job], now)
    /\ LET locked == IF phase = "failing" THEN <<phase, now>> ELSE <<phase>>
       IN handles' = (handles \ {h}) \cup {[h EXCEPT !.phase = locked]}
    /\ UNCHANGED <<row, now, nextClaim, dead, staleWrite, reaperNextAt, passes, waitPasses, retryDue, silentPasses>>

\* progress.rs: even a repeated successful mark writes an audit event.
MarkRunning(h) ==
    /\ h.phase[1] = "progress"
    /\ LET write == ~ProgressWriteFenced \/ Live(row[h.job], now)
           newRow == IF write THEN [row EXCEPT ![h.job].started = TRUE] ELSE row
       IN /\ row' = newRow
          /\ staleWrite' = (staleWrite \/ (write /\ h.claim \in dead))
          /\ Book(newRow, now, nextClaim)
    /\ ReturnToCaller(h)
    /\ UNCHANGED <<now, nextClaim, reaperNextAt, passes>>

\* success.rs: the UPDATE rechecks expiry under the lock.
Finish(h) ==
    /\ h.phase[1] = "success"
    /\ LET write == ~SuccessWriteFenced \/ Live(row[h.job], now)
           newRow == IF write THEN [row EXCEPT ![h.job].status = "SUCCEEDED", ![h.job].owner = NoOwner,
                                               ![h.job].expires = NoTime, ![h.job].deferredUntil = NoTime, ![h.job].claim = 0] ELSE row
       IN /\ row' = newRow
          /\ staleWrite' = (staleWrite \/ (write /\ h.claim \in dead))
          /\ Book(newRow, now, nextClaim)
    /\ EndTaskCall(h)
    /\ UNCHANGED <<now, nextClaim, reaperNextAt, passes>>

\* failure_transition.rs: a nonretryable or exhausted
\* failure dead-letters; a retryable failure with budget schedules a retry.
FailureSettle(h, status, fence) ==
    /\ h.phase[1] = "failing"
    /\ status = "PENDING" => row[h.job].attempt < MaxAttempts
    /\ LET r == row[h.job]
           update == Matches(h, r) /\ (fence = "none" \/ Live(r, now))
           \* Both handler writes require a changed queue row before recording
           \* side effects. The predicate-only mutant accepts a zero-row UPDATE.
           commitEffects == update \/ fence = "predicate"
           settled == [r EXCEPT !.status = status, !.owner = NoOwner, !.expires = NoTime,
                                !.deferredUntil = NoTime, !.claim = 0, !.nextRun = IF status = "PENDING"
                                                         THEN h.phase[2] + RetryDelay ELSE @]
           newRow == IF update THEN [row EXCEPT ![h.job] = settled] ELSE row
       IN /\ row' = newRow
          /\ staleWrite' = (staleWrite \/ (commitEffects /\ h.claim \in dead))
          /\ Book(newRow, now, nextClaim)
    /\ EndTaskCall(h)
    /\ UNCHANGED <<now, nextClaim, reaperNextAt, passes>>

\* release.rs locks the exact live claim before decoding AttemptExecution.
\* A miss can be classified from a nonlocking read of the visible row.
ReleaseAttemptIsUnstarted(j, r) ==
    /\ DecodesOk(j, r)
    /\ r.origin = "PRESTART" /\ ~r.started

\* Called from runtime worker.rs (stop overtook a claim) and
\* worker/execution.rs (running-progress persist failed).
ReleaseBegin(h, delay) ==
    /\ h.phase[1] = "holding"
    /\ handles' = (handles \ {h}) \cup {[h EXCEPT !.phase = <<"release_wait", now + delay>>]}
    /\ UNCHANGED <<row, now, nextClaim, dead, staleWrite, reaperNextAt, passes, waitPasses, retryDue, silentPasses>>

ReleaseLookupMatches(h, r) ==
    /\ Matches(h, r)
    /\ ReleaseLookupFenced => Live(r, now)

\* READ COMMITTED qualifies a tuple before waiting for its lock. An
\* unchanged tuple needs no recheck when a lock-only blocker releases it.
ReleaseQualify(h) ==
    LET r == row[h.job] IN
    /\ h.phase[1] = "release_wait"
    /\ IF ReleaseLookupMatches(h, r)
       THEN handles' = (handles \ {h}) \cup {[h EXCEPT !.phase = <<"qualified", h.phase[2], r>>]}
       ELSE EndTaskCall(h)
    /\ UNCHANGED <<row, now, nextClaim, dead, staleWrite, reaperNextAt, passes, waitPasses, retryDue, silentPasses>>

ReleaseLock(h) ==
    LET j == h.job IN
    /\ h.phase[1] = "qualified" /\ Unlocked(j)
    /\ IF (row[j] = h.phase[3] \/ ReleaseLookupMatches(h, row[j])) /\ ReleaseAttemptIsUnstarted(j, row[j])
       THEN handles' = (handles \ {h}) \cup {[h EXCEPT !.phase = <<"releasing", h.phase[2]>>]}
       ELSE EndTaskCall(h)     \* NotApplicable / OwnerMismatch: rollback
    /\ Book(row, now, nextClaim)
    /\ UNCHANGED <<row, now, nextClaim, staleWrite, reaperNextAt, passes>>

\* release.rs release_unstarted_job_queue_row_tx WHERE clause, then
\* release.rs (attempt row deleted, requeued event), then commit.
ReleaseUpdateMatches(h, r) ==
    /\ r.attempt = h.attempt /\ r.status = "LEASED" /\ r.owner = h.worker
    /\ IdentityNamesClaim => r.claim = h.claim
    /\ r.origin = "PRESTART" /\ ~r.started
    /\ ReleaseWriteFenced => Live(r, now)

ReleasedToPending(r, nextRun) ==
    [r EXCEPT !.status = "PENDING", !.attempt = @ - 1, !.owner = NoOwner,
              !.expires = NoTime, !.nextRun = nextRun, !.origin = "none",
              !.started = FALSE, !.deferredUntil = NoTime, !.claim = 0]

ReleaseUpdate(h) ==
    LET j == h.job
        newRow == IF ReleaseUpdateMatches(h, row[j])
                  THEN [row EXCEPT ![j] = ReleasedToPending(row[j], h.phase[2])]
                  ELSE row
    IN /\ h.phase[1] = "releasing"
       /\ row' = newRow
       /\ staleWrite' = (staleWrite \/ (ReleaseUpdateMatches(h, row[j]) /\ h.claim \in dead))
       /\ EndTaskCall(h)
       /\ Book(newRow, now, nextClaim)
       /\ UNCHANGED <<now, nextClaim, reaperNextAt, passes>>

\* A task can end at any time without another statement (crash, lost lease).
DropHandle(h) ==
    /\ h.phase[1] = "holding"
    /\ handles' = handles \ {h}
    /\ UNCHANGED <<row, now, nextClaim, dead, staleWrite, reaperNextAt,
                   passes, waitPasses, retryDue, silentPasses>>

(* ------------------------------ Reaper --------------------------------- *)
\* The selection predicate and ordering share Due. The other branches exercise
\* historical choices that used the job schedule or raw expiry.
ExplicitDeferral == DeferColumn = "reap_deferred_until"
ExpiryKey(r) == IF r.expires = Inf THEN NoTime ELSE r.expires
Due(r) == Max(ExpiryKey(r), r.deferredUntil)

ReaperCandidates ==
    {j \in Jobs : /\ Unlocked(j)
                  /\ IF ExplicitDeferral
                     THEN row[j].status = "LEASED" /\ Due(row[j]) <= now
                     ELSE row[j].status = "LEASED" /\ row[j].expires # NoTime /\ row[j].expires < now
                          /\ (row[j].nextRun <= now \/ (ReaperSelectsNonFinite /\ row[j].nextRun = Inf))}

SortKey(r) == CASE ReaperOrder = "lease_expires_at" -> r.expires
                [] ExplicitDeferral -> Due(r)
                [] OTHER -> Max(r.expires, r.nextRun)

Batches ==
    {S \in SUBSET ReaperCandidates :
        /\ Cardinality(S) = Min(BatchSize, Cardinality(ReaperCandidates))
        /\ \A a \in S, b \in ReaperCandidates \ S : SortKey(row[a]) <= SortKey(row[b])}

\* reaper.rs defer_failed_row.
Deferred(r) ==
    CASE ExplicitDeferral -> [r EXCEPT !.deferredUntil = now + RetryDelay]
      [] DeferColumn = "next_run_at" -> [r EXCEPT !.nextRun = now + RetryDelay]
      [] DeferColumn = "infinite_next_run" -> [r EXCEPT !.nextRun = Inf]
      [] DeferColumn = "lease_expires_at" -> [r EXCEPT !.expires = now + RetryDelay]

\* reaper.rs reap_expired_lease_row_tx: an unstarted WORKER_PRESTART
\* attempt goes back to PENDING through the shared release UPDATE with delay 0
\* (that path is never fenced); otherwise dead-letter when exhausted
\* (failure_transition.rs) or schedule a retry (failure_transition.rs).
Reaped(r) ==
    IF r.origin = "PRESTART" /\ ~r.started
    THEN ReleasedToPending(r, now)
    ELSE IF r.attempt >= MaxAttempts
         THEN [r EXCEPT !.status = "DEAD_LETTERED", !.owner = NoOwner, !.expires = NoTime, !.deferredUntil = NoTime, !.claim = 0]
         ELSE [r EXCEPT !.status = "PENDING", !.owner = NoOwner, !.expires = NoTime,
                        !.nextRun = now + RetryDelay, !.deferredUntil = NoTime, !.claim = 0]

\* One committed batch (reaper.rs with reaper/batch.rs). A
\* contended row is one whose workflow-run lock preparation failed.
ReaperPass ==
    /\ passes < MaxPasses
    /\ now >= reaperNextAt
    /\ \E S \in Batches : \E contended \in SUBSET S :
        LET deferred == {j \in S : ~DecodesOk(j, row[j])} \cup contended
            reaped == S \ deferred
            newRow == [j \in Jobs |-> IF j \in deferred THEN Deferred(row[j])
                                      ELSE IF j \in reaped THEN Reaped(row[j])
                                      ELSE row[j]]
        IN /\ AllowContention \/ contended = {}
           /\ contended \cap {j \in S : ~DecodesOk(j, row[j])} = {}
           /\ row' = newRow
           \* runtime reaper/cadence.rs: immediately only after a whole
           \* batch that reaped at least one lease and has unsaturated observers.
           /\ reaperNextAt' \in IF Cardinality(reaped) > 0 /\ Cardinality(S) >= BatchSize
                              THEN {now, now + ReaperInterval} ELSE {now + ReaperInterval}
           /\ passes' = passes + 1
           /\ dead' = dead \cup ((1..nextClaim) \ LiveClaims(newRow, now))
           \* A deferral can repair an infinite next_run_at. Its first healthy
           \* pass is the following pass, not one that saw a malformed input.
           /\ retryDue' = [j \in Jobs |-> IF j \in deferred THEN now + RetryDelay
                                         ELSE IF InspectionRequired(newRow[j], now) THEN retryDue[j] ELSE 0]
           /\ waitPasses' = [j \in Jobs |-> IF DecodesOk(j, row[j]) /\ InspectionRequired(newRow[j], now)
                                                /\ now >= retryDue[j]
                                             THEN waitPasses[j] + 1 ELSE 0]
           /\ silentPasses' = [j \in Jobs |->
                                 IF ~InspectionRequired(newRow[j], now) \/ j \in deferred THEN 0
                                 ELSE IF now >= retryDue[j] THEN silentPasses[j] + 1
                                 ELSE silentPasses[j]]
    /\ UNCHANGED <<now, handles, nextClaim, staleWrite>>

HeartbeatBeginStep == \E h \in handles : HeartbeatBegin(h)
HeartbeatStep == \E h \in handles : Heartbeat(h)
ProgressLookupStep == \E h \in handles : WorkerLookup(h, "progress")
SuccessLookupStep == \E h \in handles : WorkerLookup(h, "success")
MarkRunningStep == \E h \in handles : MarkRunning(h)
FailureLookupStep == \E h \in handles : WorkerLookup(h, "failing")
FailureRetryStep == \E h \in handles : FailureSettle(h, "PENDING", IF FailureRetryFenced THEN "checked" ELSE "none")
FailureDeadLetterStep == \E h \in handles : FailureSettle(h, "DEAD_LETTERED", FailureDeadLetterFence)
FinishStep == \E h \in handles : Finish(h)
\* BEGIN fixes the retry base before lock timeout setup and lock acquisition. Shutdown releases immediately;
\* the running-progress failure caller requests a one-second delay (one model tick).
ReleaseBeginStep == \E h \in handles, delay \in {0, 1} : ReleaseBegin(h, delay)
ReleaseQualifyStep == \E h \in handles : ReleaseQualify(h)
ReleaseLockStep == \E h \in handles : ReleaseLock(h)
ReleaseUpdateStep == \E h \in handles : ReleaseUpdate(h)
DropHandleStep == \E h \in handles : DropHandle(h)
ClaimStep == \E w \in ActiveWorkers, j \in Jobs, origin \in {"DIRECT", "PRESTART"} : Claim(w, j, origin)

\* The clock bound is the model's end: no real state. Stuttering here keeps
\* deadlock checks (and /statechart's NoDeadlock rule) from reporting it.
BoundReached == now = MaxTime /\ UNCHANGED vars

Next ==
    \/ BoundReached
    \/ Tick
    \/ ReaperPass
    \/ ClaimStep
    \/ HeartbeatBeginStep
    \/ HeartbeatStep
    \/ ProgressLookupStep
    \/ SuccessLookupStep
    \/ MarkRunningStep
    \/ FinishStep
    \/ ReleaseBeginStep
    \/ ReleaseQualifyStep \/ ReleaseLockStep
    \/ ReleaseUpdateStep
    \/ FailureLookupStep
    \/ FailureRetryStep
    \/ FailureDeadLetterStep
    \/ DropHandleStep

Spec == Init /\ [][Next]_vars

\* A worker retains the identity issued before its stored expiry became unreadable.
\* Admit its operations only after the reaper has reported that row.
DeferredWorkerInit ==
    LET j == "infinite_expiry"
        r == InitialRow(j)
    IN InitWith({Handle(r.claim, j, r.attempt, r.owner, <<"awaiting_deferral">>)})
ObserveDeferralStep ==
    \E h \in handles :
        /\ h.phase[1] = "awaiting_deferral" /\ retryDue[h.job] > 0
        /\ ReturnToCaller(h)
        /\ UNCHANGED <<row, now, nextClaim, dead, staleWrite, reaperNextAt,
                       passes, waitPasses, retryDue, silentPasses>>
DeferredWorkerSpec == DeferredWorkerInit /\ [][Next \/ ObserveDeferralStep]_vars

\* Isolate the worker's two release statements. The clock can advance while
\* the release holds the row, and no unrelated lifecycle write can mask it.
ReleaseExpirySpec == Init /\ [][BoundReached \/ Tick \/ ClaimStep \/ ReleaseBeginStep
                                   \/ ReleaseQualifyStep \/ ReleaseLockStep \/ ReleaseUpdateStep]_vars

\* Isolate the two expiry windows. In the lock-only case the blocker
\* leaves the tuple unchanged, and the clock cannot tick after acquisition.
ReleaseWindowNext(phase) == UNCHANGED vars \/ ClaimStep \/ ReleaseBeginStep
    \/ ReleaseQualifyStep \/ ReleaseLockStep \/ ReleaseUpdateStep
    \/ (Tick /\ \E h \in handles : h.phase[1] = phase)
ReleaseLockOnlySpec == Init /\ [][ReleaseWindowNext("qualified")]_vars
ReleaseAfterLockSpec == Init /\ [][ReleaseWindowNext("releasing")]_vars

\* Exercise each way of returning a prestart lease independently. In the
\* worker scenario the clock is fixed and no reaper can run.
ReaperReclaimSpec == Init /\ [][BoundReached \/ Tick \/ ReaperPass \/ ClaimStep
                                   \/ HeartbeatBeginStep \/ HeartbeatStep]_vars
ImmediateReleaseStep == \E h \in handles : ReleaseBegin(h, 0)
WorkerReclaimSpec == Init /\ [][BoundReached \/ ClaimStep \/ ImmediateReleaseStep
                                    \/ ReleaseQualifyStep \/ ReleaseLockStep \/ ReleaseUpdateStep
                                    \/ HeartbeatBeginStep \/ HeartbeatStep]_vars

\* Isolate the audit write from a stale repeat. Allow the live task to start;
\* the stale task may mark running only after the new attempt has started.
RepeatProgressLookupStep == \E h \in handles :
    /\ h.claim \notin dead \/ row[h.job].started
    /\ WorkerLookup(h, "progress")
RepeatRunningStep == \E h \in handles : MarkRunning(h)
RepeatRunningNext == BoundReached \/ Tick \/ ReaperPass \/ ClaimStep \/ RepeatProgressLookupStep \/ RepeatRunningStep
RepeatRunningSpec == Init /\ [][RepeatRunningNext]_vars

(* ---------------------------- Properties ------------------------------- *)
Bound == Cardinality(Jobs)

TypeOK ==
    /\ \A j \in Jobs :
        /\ row[j].status \in {"PENDING", "LEASED", "SUCCEEDED", "DEAD_LETTERED"}
        /\ row[j].origin \in Origins
        /\ row[j].started \in BOOLEAN
    /\ \A j \in Jobs : row[j].status # "LEASED" => row[j].deferredUntil = NoTime
    /\ now \in 0..MaxTime
    /\ staleWrite \in BOOLEAN

\* Once a worker's lease has expired, or its claim was replaced, no statement
\* that worker sends under that claim changes the row.
ExpiredWorkerFenced == ~staleWrite

\* Qualification authorizes waiting. Only the UPDATE authorizes mutation.
ReleaseQualifiesLiveClaims == [][
    \A h \in (handles' \ handles) : h.phase[1] = "qualified" =>
        Matches(h, row[h.job]) /\ Live(row[h.job], now)
]_vars

\* A claim never leases an attempt beyond max_attempts.
AttemptBudget == \A j \in Jobs : row[j].status = "LEASED" => row[j].attempt <= MaxAttempts

\* With a batch of one, a lease that decodes is reaped within Bound passes of
\* expiring, even beside a row the decoder rejects on every pass. Bound is the
\* number of rows: when a deferred row moves behind every row already due,
\* each other row can take the batch at most once before this one.
EventualReap ==
    \A j \in Jobs : (j \notin Malformed /\ row[j].nextRun # Inf) => waitPasses[j] < Bound

\* An expired lease that is due (including its reported retry deadline) is
\* never omitted by filtering or batch selection for more than Bound passes without being reaped or reported with a deferred-row error.
NoSilentSkip == \A j \in Jobs : silentPasses[j] <= Bound
=============================================================================
