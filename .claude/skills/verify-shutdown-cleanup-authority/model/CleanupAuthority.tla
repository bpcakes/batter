-------------------------- MODULE CleanupAuthority --------------------------
(***************************************************************************)
(* Shutdown cleanup authority after job-callback interruptions.            *)
(*                                                                         *)
(* One Batter supervisor owns several managed native runtimes.  A callback *)
(* of a runtime can be interrupted (timeout, panic, best-effort abort) at  *)
(* any time.  The model checks, for every interleaving of the steps below, *)
(* that registered finalizers run only when no interruption can have left  *)
(* work that still uses the dependencies being closed.                     *)
(*                                                                         *)
(* Every action names the code it stands for.  An action is one critical   *)
(* section (one mutex acquisition) in that code, or several whose merging  *)
(* loses no behavior; each merge says why.  Steps of different tasks may   *)
(* therefore interleave exactly where the code allows it.                  *)
(*                                                                         *)
(* Paths: core/   = crates/batter-core/src/lifecycle                       *)
(*        native/ = runledger/runledger-runtime/src                        *)
(*        adapter = crates/batter-runledger/src/lib.rs                     *)
(***************************************************************************)
EXTENDS Integers, FiniteSets, TLC

CONSTANTS
  Components,   \* managed native runtimes registered on one supervisor
  MaxTime,      \* instants are 0..MaxTime
  Mutation,     \* "none", or the name of one deliberately broken variant
  QuietPeers    \* runtimes reduced to quiet peers (see QuietStep); {} restricts none

ASSUME QuietPeers \subseteq Components

Never == MaxTime + 1   \* a stop clock that has not started; later than every instant
NoInstant == -1        \* "no prior interruption"; earlier than every instant

Min(a, b) == IF a <= b THEN a ELSE b
Max(a, b) == IF a >= b THEN a ELSE b
SetMax(S) == CHOOSE x \in S : \A y \in S : y <= x

VARIABLES
  now,           \* tokio::time::Instant::now()
  policy,        \* adapter CallbackCleanupPolicy per component.  Fixed at registration
                 \* and first read when the report is classified, so it is chosen
                 \* there ("Unset" before).

  \* core/state.rs AdmissionState, guarded by the admission mutex
  clock,         \* StopClock: Never = NotStopping, otherwise Stopping.started
  latestPrior,   \* StopClock::Stopping.latest_prior_interruption
  failed,        \* closes process-scope and ordinary periodic admission
  supportClosed,

  \* native/shutdown.rs ShutdownState and native/settlement.rs registry, per component
  nStarted,      \* ShutdownRequest.started_at
  nEnclosing,    \* ShutdownRequest.enclosing (Never = EnclosingClock::Absent)
  nCause,        \* first cause: "None", "Requested" or "Failure"
  prior,         \* instants in the pre-stop rings (callbacks and best-effort aborts)
  stopFail,      \* CallbackHistory.during_stop is not empty
  nPc,           \* "running", "snapshot" (inventory and cutoff captured), "reported"
  nDisp,         \* adapter NativeReport::disposition() of the finished report
  nQuality,      \* how the native stop itself went: "clean", "joined_failure", "unsettled"

  \* core/managed/drive.rs drive(), per component
  dPc, dStarted, dRet, dAck, unexpected, disp,

  \* core/managed.rs wrapper task (the direct task the supervisor joins)
  wPc, wOut, supportTask,

  \* core/lifecycle.rs coordinator
  cPc, checking, toSnap, forcedCancellation, abortRequested, rec, frozenAt, cleanup, outcome,

  \* ground truth the code cannot see; used only by the rules
  trueStop,      \* earliest instant at which any stop began anywhere in the process
  allIntr,       \* every instant at which a callback of the component was interrupted
  postRequest,   \* callbacks interrupted while their native request already existed
  supportEarly,  \* support admission was closed during drain, not by forced cancellation
  reportsHonest  \* no runtime report so far ignored an interruption it had to count

vars == <<now, policy, clock, latestPrior, failed, supportClosed,
          nStarted, nEnclosing, nCause, prior, stopFail, nPc, nDisp, nQuality,
          dPc, dStarted, dRet, dAck, unexpected, disp, wPc, wOut, supportTask,
          cPc, checking, toSnap, forcedCancellation, abortRequested, rec, frozenAt, cleanup, outcome,
          trueStop, allIntr, postRequest, supportEarly, reportsHonest>>

coreVars == <<clock, latestPrior, failed, supportClosed>>
nativeVars == <<policy, nStarted, nEnclosing, nCause, prior, stopFail, nPc,
                nDisp, nQuality>>
driveVars == <<dPc, dStarted, dRet, dAck, unexpected, disp>>
wrapperVars == <<wPc, wOut, supportTask>>
coordVars == <<cPc, checking, toSnap, forcedCancellation, abortRequested, rec, frozenAt, cleanup, outcome>>
interruptionFacts == <<allIntr, postRequest>>
ghostVars == <<trueStop, interruptionFacts, supportEarly, reportsHonest>>

-----------------------------------------------------------------------------
(* core/managed/report.rs ManagedDisposition *)

CleanDisp == [kind |-> "Clean", latest |-> NoInstant]
UnsettledDisp == [kind |-> "Unsettled", latest |-> NoInstant]

\* ManagedDisposition::reconcile_stop_clock, applied by ManagedObserver::snapshot
\* and ManagedObserver::wait against Shared::stop_started().
Reconcile(d, started) ==
  IF Mutation = "no_core_reconcile" THEN d
  ELSE IF d.latest # NoInstant
          /\ (IF Mutation = "reconcile_strict_gt" THEN d.latest > started ELSE d.latest >= started)
       THEN UnsettledDisp
       ELSE d

\* ManagedDisposition::allows_dependency_cleanup
AllowsCleanup(d) == d.kind \in {"Clean", "Permitted", "FailedPermitted"}

\* ManagedDisposition::stopped_cooperatively
StoppedCooperatively(d) == d.kind \in {"Clean", "Permitted", "Skipped"}

\* ManagedOutcome::clean_stop_disposition after initialization and settlement.
CleanManagedStop(unexpectedExit, disposition) ==
  (~unexpectedExit \/ Mutation = "unexpected_exit_as_success") /\ StoppedCooperatively(disposition)

\* native/settlement/report.rs permits_cleanup_under and failure(), then
\* adapter NativeReport::disposition.  "Permitted" and "Skipped" are the two
\* ...AfterEarlierInterruptions variants; "FailedPermitted" is FailedWithCleanupPermitted.
NativeDisposition(chosenPolicy, priorSet, stopTime, quality, cause) ==
  LET hasPrior == priorSet # {}
      latest == IF hasPrior THEN SetMax(priorSet) ELSE NoInstant
      policyAllows == \/ ~hasPrior
                      \/ chosenPolicy = "AssumeOwned"
                      \/ Mutation = "conservative_permits_prior"
      permits == quality # "unsettled" /\ ~stopTime /\ policyAllows
      \* no failure other than EarlierCallbackInterruptions
      onlyEarlier == (quality = "clean" \/ Mutation = "joined_failure_as_clean")
                     /\ cause = "Requested" /\ ~stopTime
  IN IF permits
     THEN IF onlyEarlier
          THEN (IF hasPrior THEN [kind |-> "Permitted", latest |-> latest] ELSE CleanDisp)
          ELSE [kind |-> "FailedPermitted", latest |-> latest]
     ELSE IF onlyEarlier /\ hasPrior
          THEN [kind |-> "Skipped", latest |-> latest]
          ELSE UnsettledDisp

-----------------------------------------------------------------------------
Init ==
  /\ now = 0
  /\ policy = [m \in Components |-> "Unset"]
  /\ clock = Never /\ latestPrior = NoInstant
  /\ failed = FALSE /\ supportClosed = FALSE
  /\ nStarted = [m \in Components |-> Never]
  /\ nEnclosing = [m \in Components |-> Never]
  /\ nCause = [m \in Components |-> "None"]
  /\ prior = [m \in Components |-> {}]
  /\ stopFail = [m \in Components |-> FALSE]
  /\ nPc = [m \in Components |-> "running"]
  /\ nDisp = [m \in Components |-> UnsettledDisp]
  /\ nQuality = [m \in Components |-> "pending"]
  /\ dPc = [m \in Components |-> "await"]
  /\ dStarted = [m \in Components |-> Never]
  /\ dRet = [m \in Components |-> Never]
  /\ dAck = [m \in Components |-> Never]
  /\ unexpected = [m \in Components |-> FALSE]
  /\ disp = [m \in Components |-> UnsettledDisp]
  /\ wPc = [m \in Components |-> "waiting"]
  /\ wOut = [m \in Components |-> "none"]
  /\ supportTask = "unsampled"
  /\ cPc = "running" /\ checking = FALSE /\ toSnap = {}
  /\ forcedCancellation = FALSE /\ abortRequested = FALSE
  /\ rec = [m \in Components |-> [fin |-> FALSE, disp |-> UnsettledDisp, unexpected |-> FALSE]]
  /\ frozenAt = Never
  /\ cleanup = "pending" /\ outcome = "pending"
  /\ trueStop = Never
  /\ allIntr = [m \in Components |-> {}]
  /\ postRequest = {}
  /\ supportEarly = FALSE /\ reportsHonest = TRUE

-----------------------------------------------------------------------------
(* core/state.rs *)

\* AdmissionState::request_drain with StopClock::tighten, under the admission
\* mutex.  Callers: Shared::request, Shared::request_since, Shared::force_cancel.
CoreRequestSince(t) ==
  LET started == Min(t, now)
      tightened == Min(clock, started)
      overlap == clock # Never /\ latestPrior # NoInstant /\ latestPrior >= tightened
  IN /\ clock' = tightened
     /\ failed' = (failed \/ (overlap /\ Mutation # "no_fail_on_tighten"))
     /\ trueStop' = Min(trueStop, started)

Tick ==
  /\ cPc # "stopped" /\ now < MaxTime
  /\ now' = now + 1
  /\ UNCHANGED <<coreVars, nativeVars, driveVars, wrapperVars, coordVars, ghostVars>>

-----------------------------------------------------------------------------
(* native: runledger-runtime *)

\* native/settlement.rs TaskRegistry::record_callback and the best-effort abort
\* branch of collect: ShutdownSignal::historical_timestamp samples the instant and
\* the stopping phase at one point under the shutdown mutex.
CallbackInterrupted(m) ==
  /\ cPc # "stopped" /\ nPc[m] = "running"
  /\ allIntr' = [allIntr EXCEPT ![m] = @ \cup {now}]
  /\ postRequest' = IF nStarted[m] # Never THEN postRequest \cup {m} ELSE postRequest
  /\ IF nStarted[m] # Never /\ Mutation # "native_stop_as_prior"
     THEN stopFail' = [stopFail EXCEPT ![m] = TRUE] /\ UNCHANGED prior
     ELSE prior' = [prior EXCEPT ![m] = @ \cup {now}] /\ UNCHANGED stopFail
  /\ UNCHANGED <<now, coreVars, policy, nStarted, nEnclosing, nCause, nPc,
                 nDisp, nQuality, driveVars, wrapperVars, coordVars, trueStop,
                 supportEarly, reportsHonest>>

\* native/shutdown.rs ShutdownSignal::request_with (a loop or descendant failure)
\* or SupervisorShutdown::request_shutdown: the runtime begins stopping on its
\* own, before the supervisor asked it to.
NativeStopsOnItsOwn(m, cause) ==
  /\ cPc # "stopped" /\ nStarted[m] = Never
  /\ nStarted' = [nStarted EXCEPT ![m] = now]
  /\ nCause' = [nCause EXCEPT ![m] = cause]
  /\ trueStop' = Min(trueStop, now)
  /\ UNCHANGED <<now, coreVars, policy, nEnclosing, prior, stopFail, nPc,
                 nDisp, nQuality, driveVars, wrapperVars, coordVars, interruptionFacts,
                 supportEarly, reportsHonest>>

Historical(instants, cutoff) ==
  IF Mutation = "native_ignores_enclosing" THEN instants
  ELSE IF Mutation = "native_reconcile_le"
       THEN {t \in instants : t <= cutoff}
       ELSE {t \in instants : t < cutoff}

\* TaskRegistry::settlement_snapshot harvests joins, then under the registry
\* lock CallbackHistory::snapshot samples the enclosing clock. From this point
\* prior and stopFail belong to the frozen inventory. Outstanding work is
\* represented by unsettled quality. Later entries cannot enter this report.
NativeSnapshots(m) ==
  /\ cPc # "stopped" /\ nPc[m] = "running" /\ nStarted[m] # Never
  /\ LET kept == Historical(prior[m], nEnclosing[m])
     IN /\ prior' = [prior EXCEPT ![m] = kept]
        /\ stopFail' = [stopFail EXCEPT ![m] = @ \/ kept # prior[m]]
  /\ nPc' = [nPc EXCEPT ![m] = "snapshot"]
  /\ UNCHANGED <<now, coreVars, policy, nStarted, nEnclosing, nCause,
                 nDisp, nQuality, driveVars, wrapperVars, coordVars, ghostVars>>

\* classify_with_policy consumes the report. DescendantObservations::finalize
\* samples the enclosing clock again and promotes overlapping frozen entries.
\* reportsHonest checks the result against the actual clock at this decision.
NativeClassifies(m, quality, chosenPolicy) ==
  /\ cPc # "stopped" /\ nPc[m] = "snapshot"
  /\ nCause[m] = "Failure" => quality # "clean"
  /\ LET kept == IF Mutation = "native_snapshot_only" THEN prior[m]
                 ELSE Historical(prior[m], nEnclosing[m])
         stopTime == stopFail[m] \/ kept # prior[m]
         reported == NativeDisposition(chosenPolicy, kept, stopTime, quality, nCause[m])
     IN /\ nDisp' = [nDisp EXCEPT ![m] = reported]
        /\ reportsHonest' =
             (reportsHonest /\ (reported.kind # "Unsettled" =>
                              (m \notin postRequest /\ \A t \in allIntr[m] : t < nEnclosing[m])))
  /\ policy' = [policy EXCEPT ![m] = chosenPolicy]
  /\ nQuality' = [nQuality EXCEPT ![m] = quality]
  /\ nPc' = [nPc EXCEPT ![m] = "reported"]
  /\ prior' = [prior EXCEPT ![m] = {}]
  /\ stopFail' = [stopFail EXCEPT ![m] = FALSE]
  /\ nEnclosing' = [nEnclosing EXCEPT ![m] = Never]
  /\ nCause' = [nCause EXCEPT ![m] = "None"]
  /\ UNCHANGED <<now, coreVars, nStarted, driveVars, wrapperVars, coordVars,
                 trueStop, interruptionFacts, supportEarly>>

-----------------------------------------------------------------------------
(* core/managed/drive.rs drive() *)

\* The biased select after initialization: drain first, then the native
\* `stopping` or `settlement` future.  `unexpected_stop = !signal.is_draining()`.
DriveLeavesWait(m) ==
  /\ cPc # "stopped" /\ dPc[m] = "await"
  /\ clock # Never \/ nStarted[m] # Never
  /\ unexpected' = [unexpected EXCEPT ![m] = (clock = Never)]
  /\ dPc' = [dPc EXCEPT ![m] = "request"]
  /\ UNCHANGED <<now, coreVars, nativeVars, dStarted, dRet, dAck, disp,
                 wrapperVars, coordVars, ghostVars>>

\* `coordinator.shared.request()` then `coordinator.shared.stop_started()`.
\* Merged: every other writer of the clock only lowers it, which commutes with
\* this request, so reading right after the request loses no behavior.
DriveRequestsDrain(m) ==
  /\ cPc # "stopped" /\ dPc[m] = "request"
  /\ CoreRequestSince(now)
  /\ dStarted' = [dStarted EXCEPT ![m] = clock']
  /\ dPc' = [dPc EXCEPT ![m] = "stop"]
  /\ UNCHANGED <<now, latestPrior, supportClosed, nativeVars, dRet, dAck, unexpected,
                 disp, wrapperVars, coordVars, interruptionFacts, supportEarly, reportsHonest>>

\* propagate_stop calls the adapter's stop closure:
\* EnclosingSupervisorShutdown::request_shutdown_since -> ShutdownSignal::request_enclosing_since
\* -> ShutdownState::record_request, under the shutdown mutex.
DriveCallsNativeStop(m) ==
  /\ cPc # "stopped" /\ dPc[m] = "stop"
  /\ LET earliest == Min(nStarted[m], dStarted[m])
     IN /\ nStarted' = [nStarted EXCEPT ![m] = earliest]
        /\ dRet' = [dRet EXCEPT ![m] = earliest]
  /\ IF nPc[m] = "reported"
     THEN UNCHANGED <<nEnclosing, nCause>>
     ELSE /\ nEnclosing' = [nEnclosing EXCEPT ![m] = Min(@, dStarted[m])]
          /\ nCause' = [nCause EXCEPT ![m] = IF @ = "None" THEN "Requested" ELSE @]
  /\ dPc' = [dPc EXCEPT ![m] = "ack"]
  /\ UNCHANGED <<now, coreVars, policy, prior, stopFail, nPc, nDisp, nQuality,
                 dStarted, dAck, unexpected, disp, wrapperVars, coordVars, ghostVars>>

\* propagate_stop: `coordinator.shared.request_since(native_started)`
DrivePublishesNativeClock(m) ==
  /\ cPc # "stopped" /\ dPc[m] = "ack"
  /\ CoreRequestSince(dRet[m])
  /\ dAck' = [dAck EXCEPT ![m] = Min(dRet[m], dStarted[m])]
  /\ dStarted' = [dStarted EXCEPT ![m] = Never]
  /\ dRet' = [dRet EXCEPT ![m] = Never]
  /\ dPc' = [dPc EXCEPT ![m] = "settle"]
  /\ UNCHANGED <<now, latestPrior, supportClosed, nativeVars, unexpected, disp,
                 wrapperVars, coordVars, interruptionFacts, supportEarly, reportsHonest>>

\* settle_with_clock, second branch: Shared::stop_before saw an earlier clock
\* while native settlement was still pending
DriveSeesEarlierClock(m) ==
  /\ cPc # "stopped" /\ dPc[m] = "settle" /\ nPc[m] # "reported"
  /\ clock < dAck[m]
  /\ dStarted' = [dStarted EXCEPT ![m] = clock]
  /\ dPc' = [dPc EXCEPT ![m] = "stop"]
  /\ UNCHANGED <<now, coreVars, nativeVars, dRet, dAck, unexpected, disp,
                 wrapperVars, coordVars, ghostVars>>

\* record_settlement, Shared::record_managed_exit (with
\* StopClock::record_prior_interruption), `publication.send_replace(outcome)`
\* and the monitor task's publication of the finished exit and admission decision.  The clock is always started
\* here: this drive already called `shared.request()`.
\* Merged: the native report cannot change once it exists; a clock tightening
\* that falls between these steps sets `failed` exactly as one that falls before
\* them; and no reader sees the outcome before `finished`.
DriveFinishes(m) ==
  /\ cPc # "stopped" /\ dPc[m] = "settle" /\ nPc[m] = "reported"
  /\ disp' = [disp EXCEPT ![m] = nDisp[m]]
  /\ LET remember == nDisp[m].latest # NoInstant /\ Mutation # "no_record_prior"
         uncooperative == ~CleanManagedStop(unexpected[m], nDisp[m])
     IN /\ latestPrior' = IF remember THEN Max(latestPrior, nDisp[m].latest) ELSE latestPrior
        /\ failed' = (failed \/ (remember /\ latestPrior' >= clock)
                             \/ (uncooperative /\ Mutation # "wait_for_wrapper_join"))
  /\ dAck' = [dAck EXCEPT ![m] = Never]
  /\ dPc' = [dPc EXCEPT ![m] = "finished"]
  /\ UNCHANGED <<now, clock, supportClosed, nativeVars, dStarted, dRet, unexpected,
                 wrapperVars, coordVars, trueStop, interruptionFacts, supportEarly, reportsHonest>>

-----------------------------------------------------------------------------
(* core/managed.rs wrapper task, core/managed/report.rs ManagedObserver *)

\* ManagedObserver::snapshot.  The outcome is immutable once finished, so the
\* read is one step at the moment the stop clock is read.
SnapshotAllowsCleanup(m) ==
  dPc[m] = "finished" /\ AllowsCleanup(Reconcile(disp[m], clock))

\* The wrapper computes its outcome when the task returns. A finished task
\* can still have an uncollected JoinSet result, including at the reap boundary.
WrapperReturns(m) ==
  /\ cPc \in {"running", "draining", "cancel", "reap"}
  /\ wPc[m] = "waiting" /\ dPc[m] = "finished"
  /\ LET disposition == Reconcile(disp[m], clock)
         stopped == CleanManagedStop(unexpected[m], disposition)
                    /\ ~(Mutation = "wrapper_rejects_prior" /\ disposition.kind \in {"Permitted", "Skipped"})
     IN wOut' = [wOut EXCEPT ![m] = IF stopped THEN "stopped" ELSE "failed"]
  /\ wPc' = [wPc EXCEPT ![m] = "finished"]
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, supportTask, coordVars, ghostVars>>

\* When an abort wins the race against normal completion, Tokio finishes the
\* task with a cancelled join. The coordinator still has to collect that join.
WrapperCancelled(m) ==
  /\ cPc = "reap" /\ wPc[m] = "waiting"
  /\ wPc' = [wPc EXCEPT ![m] = "finished"]
  /\ wOut' = [wOut EXCEPT ![m] = "aborted"]
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, supportTask, coordVars, ghostVars>>

WrapperJoinObserved(m) ==
  /\ cPc \in {"running", "draining", "cancel", "reap"} /\ ~checking
  /\ wPc[m] = "finished"
  /\ wPc' = [wPc EXCEPT ![m] = "joined"]
  /\ failed' = (failed \/ wOut[m] # "stopped")
  /\ UNCHANGED <<now, clock, latestPrior, supportClosed, nativeVars, driveVars,
                 wOut, supportTask, coordVars, ghostVars>>

-----------------------------------------------------------------------------
(* core/lifecycle.rs coordinator, core/lifecycle/tasks.rs *)

\* ShutdownHandle::request from the application or a signal handler
ShutdownRequested ==
  /\ cPc = "running" /\ clock = Never
  /\ CoreRequestSince(now)
  /\ UNCHANGED <<now, latestPrior, supportClosed, nativeVars, driveVars, wrapperVars,
                 coordVars, interruptionFacts, supportEarly, reportsHonest>>

\* wait_for_shutdown sees the drain token, then `self.coordinator.shared.request()`
CoordinatorStartsDrain ==
  /\ cPc = "running" /\ clock # Never
  /\ CoreRequestSince(now)
  /\ cPc' = "draining"
  /\ UNCHANGED <<now, latestPrior, supportClosed, nativeVars, driveVars, wrapperVars,
                 checking, toSnap, forcedCancellation, abortRequested, rec, frozenAt, cleanup,
                 outcome, interruptionFacts, supportEarly, reportsHonest>>

\* drain_phase hook: `tasks.ordinary_work_settled(coordinator)` holds (every
\* managed wrapper has been joined), so the hook starts reading every managed
\* observer in turn.
SupportCheckBegins ==
  /\ cPc = "draining" /\ ~checking /\ ~supportClosed
  /\ \/ Mutation = "support_without_settled_work"
     \/ \A m \in Components : wPc[m] = "joined" \/ (wPc[m] = "finished" /\ Mutation = "support_uses_finished")
  /\ checking' = TRUE
  /\ toSnap' = Components
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wrapperVars, cPc,
                 forcedCancellation, abortRequested, rec, frozenAt, cleanup, outcome, ghostVars>>

\* one `observer.snapshot().allows_dependency_cleanup()` of the `.all(..)`;
\* after the last one, Shared::close_support
SupportCheckReads(m) ==
  /\ cPc = "draining" /\ checking /\ m \in toSnap
  /\ IF SnapshotAllowsCleanup(m)
     THEN /\ toSnap' = toSnap \ {m}
          /\ IF toSnap' = {}
             THEN checking' = FALSE /\ supportClosed' = TRUE /\ supportEarly' = TRUE
             ELSE UNCHANGED <<checking, supportClosed, supportEarly>>
     ELSE /\ toSnap' = {} /\ checking' = FALSE
          /\ UNCHANGED <<supportClosed, supportEarly>>
  /\ UNCHANGED <<now, clock, latestPrior, failed, nativeVars, driveVars, wrapperVars,
                 cPc, forcedCancellation, abortRequested, rec, frozenAt, cleanup, outcome,
                 trueStop, interruptionFacts, reportsHonest>>

\* A cooperative support task waits for close_support (or forced cancellation).
\* Registration, completion and collection have no effect on earlier modeled
\* decisions: ordinary_work_settled excludes support. Choose their observation
\* at the first read that depends on them, TaskSet::unfinished at drain expiry.
DrainPhaseEnds(observedSupport) ==
  /\ cPc = "draining" /\ ~checking
  /\ observedSupport \in (IF supportClosed THEN {"absent", "running", "finished", "joined"}
                         ELSE {"absent", "running"})
  /\ supportTask' = observedSupport
  /\ forcedCancellation' = ((\E m \in Components : wPc[m] = "waiting")
                            \/ (observedSupport = "running"
                                /\ (Mutation # "closed_support_is_finished" \/ ~supportClosed)))
  /\ supportClosed' = TRUE
  /\ cPc' = "cancel"
  /\ UNCHANGED <<now, clock, latestPrior, failed, nativeVars, driveVars, wPc, wOut,
                 checking, toSnap, abortRequested, rec, frozenAt, cleanup, outcome, ghostVars>>

SupportReturns ==
  /\ cPc \in {"cancel", "reap"} /\ supportTask = "running"
  /\ supportTask' = "finished"
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wPc, wOut, coordVars, ghostVars>>

SupportCancelled ==
  /\ cPc = "reap" /\ supportTask = "running"
  /\ supportTask' = "cancelled"
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wPc, wOut, coordVars, ghostVars>>

SupportJoinObserved ==
  /\ cPc \in {"cancel", "reap"} /\ supportTask \in {"finished", "cancelled"}
  /\ supportTask' = IF supportTask = "finished" THEN "joined" ELSE "joined_aborted"
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wPc, wOut, coordVars, ghostVars>>

\* abort_unfinished checks is_finished, not membership in the JoinSet.
\* A request can still lose to a normal exit during reap.
UnfinishedWrappersAborted ==
  /\ cPc = "cancel"
  /\ abortRequested' = ((\E m \in Components : wPc[m] = "waiting") \/ supportTask = "running")
  /\ cPc' = "reap"
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wrapperVars, checking, toSnap,
                 forcedCancellation, rec, frozenAt, cleanup, outcome, ghostVars>>

DirectTasksFrozen ==
  /\ cPc = "reap"
  /\ toSnap' = Components
  /\ cPc' = "freeze"
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wrapperVars, checking,
                 forcedCancellation, abortRequested, rec, frozenAt, cleanup, outcome, ghostVars>>

AllDirectJoinsObserved ==
  /\ \A m \in Components : wPc[m] = "joined"
  /\ supportTask \in {"absent", "joined", "joined_aborted"}

\* freeze_records captures one raw completion from its watch channel.
FreezeCaptures(m) ==
  /\ cPc = "freeze" /\ m \in toSnap
  /\ rec' = [rec EXCEPT ![m] =
               IF dPc[m] = "finished"
               THEN [fin |-> TRUE,
                     disp |-> IF Mutation = "per_record_cutoff" THEN Reconcile(disp[m], clock)
                              ELSE disp[m],
                     unexpected |-> unexpected[m]]
               ELSE [fin |-> FALSE, disp |-> UnsettledDisp, unexpected |-> FALSE]]
  /\ toSnap' = toSnap \ {m}
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wrapperVars, cPc, checking,
                 forcedCancellation, abortRequested, frozenAt, cleanup, outcome, ghostVars>>

\* freeze_records samples Shared::stop_started after the last capture. The
\* records are private until reconciliation finishes, so all use this one read.
FreezeReconciles ==
  /\ cPc = "freeze" /\ toSnap = {}
  /\ frozenAt' = clock
  /\ rec' = [m \in Components |-> [rec[m] EXCEPT !.disp =
             IF Mutation = "per_record_cutoff" THEN @ ELSE Reconcile(@, clock)]]
  /\ cPc' = "frozen"
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wrapperVars, checking,
                 toSnap, forcedCancellation, abortRequested, cleanup, outcome, ghostVars>>

\* core/lifecycle/report.rs ShutdownReport::classification.  The cause is always
\* Requested here: wait_for_shutdown prefers the drain token, and a wrapper
\* cannot exit before its drive requested drain.
Classify(cleanupResult) ==
  IF abortRequested \/ ~AllDirectJoinsObserved \/ \E m \in Components : wOut[m] # "stopped"
  THEN "Failed"
  ELSE IF \E m \in Components :
            ~(rec[m].fin /\ CleanManagedStop(rec[m].unexpected, rec[m].disp))
  THEN "Failed"
  ELSE LET earlier == {m \in Components : rec[m].disp.kind \in {"Permitted", "Skipped"}}
           anySkipped == \E m \in Components : rec[m].disp.kind = "Skipped"
       IN IF earlier = {}
          THEN (IF cleanupResult = "succeeded" THEN "Clean" ELSE "Failed")
          ELSE IF forcedCancellation THEN "Failed"
          ELSE IF anySkipped
          THEN (IF cleanupResult = "skipped" THEN "Skipped" ELSE "Failed")
          ELSE (IF cleanupResult = "succeeded" THEN "CleanedUp" ELSE "Failed")

\* the `unsafe_exit` decision, then CleanupStack::close or CleanupStack::skip,
\* then the report is built and Shared::stop_driver publishes Stopped
FinalizersDecided(finalizersSucceed) ==
  /\ cPc = "frozen"
  /\ LET unsafeExit ==
           \/ abortRequested /\ Mutation # "cleanup_ignores_abort"
           \/ ~AllDirectJoinsObserved /\ Mutation # "cleanup_ignores_unjoined"
           \/ supportTask = "joined_aborted"
           \/ \E m \in Components : wPc[m] = "joined" /\ wOut[m] = "aborted"
           \/ \E m \in Components : ~(rec[m].fin /\ AllowsCleanup(rec[m].disp))
         result == IF unsafeExit THEN "skipped"
                   ELSE IF finalizersSucceed THEN "succeeded" ELSE "failed"
     IN /\ unsafeExit => finalizersSucceed
        /\ cleanup' = result
        /\ outcome' = Classify(result)
  /\ cPc' = "stopped"
  /\ UNCHANGED <<now, coreVars, nativeVars, driveVars, wrapperVars, checking, toSnap,
                 forcedCancellation, abortRequested, rec, frozenAt, ghostVars>>

\* The report is published.  Later native settlement is outside this model.
Done == cPc = "stopped" /\ UNCHANGED vars

\* Steps taken by one runtime's own tasks: its native runtime, its managed
\* driver and its wrapper.
RuntimeStep(m) ==
  \/ CallbackInterrupted(m)
  \/ \E cause \in {"Requested", "Failure"} : NativeStopsOnItsOwn(m, cause)
  \/ NativeSnapshots(m)
  \/ \E q \in {"clean", "joined_failure", "unsettled"},
       p \in {"Conservative", "AssumeOwned"} : NativeClassifies(m, q, p)
  \/ DriveLeavesWait(m)
  \/ DriveRequestsDrain(m)
  \/ DriveCallsNativeStop(m)
  \/ DrivePublishesNativeClock(m)
  \/ DriveSeesEarlierClock(m)
  \/ DriveFinishes(m)
  \/ WrapperReturns(m)
  \/ WrapperCancelled(m)

\* A quiet peer is a runtime with choices removed and none added, so every
\* behavior with quiet peers is also a behavior without them.  No callback of a
\* quiet peer is interrupted, it stops cleanly, and it reports only once its
\* driver waits for settlement.  It can still begin stopping on its own, tell
\* the supervisor late, finish late or never, and have its wrapper aborted:
\* the ways one runtime changes what the supervisor may conclude about another.
QuietStep(m) ==
  \/ NativeStopsOnItsOwn(m, "Requested")
  \/ dPc[m] = "settle" /\ NativeSnapshots(m)
  \/ NativeClassifies(m, "clean", "Conservative")
  \/ DriveLeavesWait(m)
  \/ DriveRequestsDrain(m)
  \/ DriveCallsNativeStop(m)
  \/ DrivePublishesNativeClock(m)
  \/ DriveSeesEarlierClock(m)
  \/ DriveFinishes(m)
  \/ WrapperReturns(m)
  \/ WrapperCancelled(m)

\* A quiet peer takes two runs of steps without anything else in between: from
\* waking to publishing its stop time, and from reporting to publishing its
\* settlement.  Each step is still one of the actions above.
MidSequence(m) ==
  \/ dPc[m] \in {"request", "stop", "ack"}
  \/ nPc[m] = "snapshot"
  \/ nPc[m] = "reported" /\ dPc[m] = "settle"

\* With QuietPeers = {} this is every step of every runtime and the supervisor.
Next ==
  IF \E m \in QuietPeers : MidSequence(m)
  THEN \E m \in QuietPeers : MidSequence(m) /\ QuietStep(m)
  ELSE
    \/ Tick
    \/ ShutdownRequested
    \/ CoordinatorStartsDrain
    \/ SupportCheckBegins
    \/ \E support \in {"absent", "running", "finished", "joined"} : DrainPhaseEnds(support)
    \/ SupportReturns
    \/ SupportCancelled
    \/ SupportJoinObserved
    \/ DirectTasksFrozen
    \/ UnfinishedWrappersAborted
    \/ FreezeReconciles
    \/ \E ok \in BOOLEAN : FinalizersDecided(ok)
    \/ \E m \in Components \ QuietPeers : RuntimeStep(m)
    \/ \E m \in QuietPeers : QuietStep(m)
    \/ \E m \in Components :
         \/ WrapperJoinObserved(m)
         \/ SupportCheckReads(m)
         \/ FreezeCaptures(m)
    \/ Done

Spec == Init /\ [][Next]_vars

\* Components are interchangeable: nothing in the model orders them.
ComponentSymmetry == Permutations(Components)

-----------------------------------------------------------------------------
(* Ground truth *)

\* A callback of m was interrupted at or after the instant some stop began.
OverlapsStop(m) == \E t \in allIntr[m] : t >= trueStop

\* It is safe to release the dependencies m uses: m's runtime joined all its
\* tracked work, no callback was interrupted once a stop had begun anywhere,
\* and earlier interruptions are covered by the root's callback-ownership
\* promise (never under the conservative policy).
ProvenStopped(m) ==
  /\ nPc[m] = "reported" /\ nQuality[m] # "unsettled"
  /\ ~OverlapsStop(m)
  /\ policy[m] = "Conservative" => allIntr[m] = {}

FinalizersRan == cleanup \in {"succeeded", "failed"}

-----------------------------------------------------------------------------
(* The rules *)

\* Finalizers close a dependency only when every managed runtime is proven stopped.
FinalizersRunOnlyWhenProvenStopped ==
  FinalizersRan => \A m \in Components : ProvenStopped(m)

\* A late native settlement cannot discharge the coordinator's independent
\* obligation to observe every direct wrapper without requesting its abort.
FinalizersRequireObservedWrappers ==
  FinalizersRan => (~abortRequested /\ AllDirectJoinsObserved)

SupportNeedsCancellation ==
  (cPc = "cancel" /\ supportTask = "running") => forcedCancellation

\* Support-through-drain work is stopped during drain only when every managed
\* runtime is proven stopped.
SupportStopsEarlyOnlyWhenProvenStopped ==
  supportEarly => \A m \in Components : wPc[m] = "joined" /\ ProvenStopped(m)

\* Derive the application outcome from observed direct joins, the native exit
\* and interruption events, and the finalizer result, independently of rec/nDisp.
ExpectedOutcome ==
  IF abortRequested \/ ~AllDirectJoinsObserved \/ supportTask = "joined_aborted"
     \/ \E m \in Components : unexpected[m]
            \/ nPc[m] # "reported" \/ nQuality[m] # "clean" \/ OverlapsStop(m)
  THEN "Failed"
  ELSE IF \A m \in Components : allIntr[m] = {}
  THEN IF cleanup = "succeeded" THEN "Clean" ELSE "Failed"
  ELSE IF forcedCancellation THEN "Failed"
  ELSE IF \E m \in Components : policy[m] = "Conservative" /\ allIntr[m] # {}
  THEN IF cleanup = "skipped" THEN "Skipped" ELSE "Failed"
  ELSE IF cleanup = "succeeded" THEN "CleanedUp" ELSE "Failed"

OutcomeMatchesWhatHappened ==
  outcome = "pending" \/ outcome = ExpectedOutcome

\* A runtime's own report permits cleanup, or blames only earlier interruptions,
\* only when none of its callbacks was interrupted after it began stopping or at
\* or after the enclosing stop clock the report was reconciled against.
RuntimeReportHonorsEnclosingClock == reportsHonest

\* Once a settled runtime's interruption is known to overlap the stop, no new
\* process-scope or ordinary periodic work is admitted.
\* Admission::check for an active ProcessScope with an open queue and capacity.
\* Forced cancellation closes all admission independently of the failure gate.
ActiveDescendantAdmitted ==
  cPc \in {"running", "draining"} /\ (~failed \/ Mutation = "admission_ignores_failure")

OverlapClosesAdmission ==
  (\E m \in Components :
     dPc[m] = "finished" /\ (m \in postRequest \/ \E t \in allIntr[m] : t >= clock))
    => (failed /\ ~ActiveDescendantAdmitted)

FrozenRecordsHonorClock ==
  \A m \in Components : rec[m].disp.latest < frozenAt

TypeOK ==
  /\ now \in 0..MaxTime
  /\ clock \in 0..Never /\ trueStop \in 0..Never
  /\ latestPrior \in NoInstant..MaxTime
  /\ cPc \in {"running", "draining", "cancel", "reap", "freeze", "frozen", "stopped"}
  /\ cleanup \in {"pending", "succeeded", "failed", "skipped"}
  /\ outcome \in {"pending", "Clean", "CleanedUp", "Skipped", "Failed"}
  /\ trueStop <= clock

=============================================================================
