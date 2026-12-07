---------------------------- MODULE RevisionGuard ----------------------------
(***************************************************************************)
(* Model of batter-flags-postgres RevisionGuard CAS under restore.         *)
(*                                                                         *)
(* Covered code (one store, one key, guarded writes only):                 *)
(*   crates/batter-flags-postgres/src/write.rs :: PooledStore::prepare     *)
(*     locks flags.flag_control FOR UPDATE (serializes writes)             *)
(*   crates/batter-flags-postgres/src/validate.rs :: preflight             *)
(*     Unchanged check before guard (lines ~278-281)                       *)
(*     UnchangedSince guard order (lines ~293-311):                        *)
(*       version > head -> RevisionAboveHead                               *)
(*       RevisionGuard::At(write) /\ ~write.present ->                     *)
(*         RevisionHistoryMismatch                                         *)
(*       row_version > guard.version -> RevisionMismatch                   *)
(*   crates/batter-flags-postgres/src/outcome.rs :: WriteId::present       *)
(*     EXISTS flag_audit WHERE version AND publication_id                  *)
(*   crates/batter-flags-postgres/src/request.rs :: RevisionGuard          *)
(*                                                                         *)
(* One write action is one transaction under the counter lock.             *)
(* Restore replaces head, audit, and the row; observed WriteIds remain.    *)
(* Fleet ahead numbering, archive/restore-of-key, declarations, and        *)
(* uncertain COMMIT are out of scope.                                      *)
(***************************************************************************)

EXTENDS Integers, FiniteSets, Sequences, TLC

CONSTANTS
  Values,          \* e.g. {"off", "on", "express"}
  Events,          \* e.g. {"e1", "e2"}
  MaxVersion       \* small bound on the store counter

ASSUME Cardinality(Values) >= 2
ASSUME Cardinality(Events) >= 2
ASSUME MaxVersion \in Nat /\ MaxVersion >= 1

Versions == 1 .. MaxVersion

VARIABLES
  head,            \* flags.flag_control.version
  audit,           \* version -> event that owns that audit row, or Null
  rowVersion,      \* flag_state.updated_version, or 0 if absent
  rowValue,        \* served value, or Null if absent
  observed,        \* WriteIds operators have seen (survive restore)
  lastOutcome,     \* most recent write classification
  lastGuard,       \* guard used by that write, for the invariant
  epoch            \* increments on restore; bounds exploration

Null == "null"

WriteId == [version: Versions, event: Events]
LastGuard ==
  [kind: {"none"}]
  \cup [kind: {"initial"}]
  \cup [kind: {"at"}, version: Versions, event: Events]

TypeOK ==
  /\ head \in 0 .. MaxVersion
  /\ audit \in [Versions -> Events \cup {Null}]
  /\ rowVersion \in 0 .. MaxVersion
  /\ rowValue \in Values \cup {Null}
  /\ observed \subseteq WriteId
  /\ lastOutcome \in {
       "none",
       "unchanged",
       "written",
       "revision_mismatch",
       "revision_above_head",
       "revision_history_mismatch",
       "guard_too_new"
     }
  /\ lastGuard \in LastGuard
  /\ epoch \in 0 .. 2

Init ==
  /\ head = 0
  /\ audit = [v \in Versions |-> Null]
  /\ rowVersion = 0
  /\ rowValue = Null
  /\ observed = {}
  /\ lastOutcome = "none"
  /\ lastGuard = [kind |-> "none"]
  /\ epoch = 0

\* Fresh event for the next audit row: any event not currently mapped, else any.
PickEvent ==
  LET used == {audit[v] : v \in Versions} \ {Null}
      free == Events \ used
  IN IF free # {} THEN CHOOSE e \in free : TRUE
     ELSE CHOOSE e \in Events : TRUE

\*---- helpers matching validate.rs preflight order ----\*

Present(w) == audit[w.version] = w.event

CommitWrite(newValue, guardRec, nextEvent) ==
  LET next == head + 1 IN
  /\ next <= MaxVersion
  /\ head' = next
  /\ audit' = [audit EXCEPT ![next] = nextEvent]
  /\ rowVersion' = next
  /\ rowValue' = newValue
  /\ observed' = observed \cup {[version |-> next, event |-> nextEvent]}
  /\ lastOutcome' = "written"
  /\ lastGuard' = guardRec
  /\ UNCHANGED epoch

\* Already-satisfied request: returns Unchanged before any RevisionGuard check.
UnchangedPath(newValue, guardRec) ==
  /\ rowValue # Null
  /\ rowValue = newValue
  /\ lastOutcome' = "unchanged"
  /\ lastGuard' = guardRec
  /\ UNCHANGED <<head, audit, rowVersion, rowValue, observed, epoch>>

\*---- guarded write: Precondition::UnchangedSince(RevisionGuard::Initial) ----\*

WriteInitial(newValue) ==
  /\ newValue \in Values
  /\ LET guardRec == [kind |-> "initial"] IN
     \/ UnchangedPath(newValue, guardRec)
     \/ /\ ~(rowValue # Null /\ rowValue = newValue)
        /\ IF rowVersion > 0 THEN
             /\ lastOutcome' = "revision_mismatch"
             /\ lastGuard' = guardRec
             /\ UNCHANGED <<head, audit, rowVersion, rowValue, observed, epoch>>
           ELSE
             CommitWrite(newValue, guardRec, PickEvent)

\*---- guarded write: Precondition::UnchangedSince(RevisionGuard::At(write)) ----\*
\* Guard must be one operators could hold (observed from a listing or outcome).

WriteAt(newValue, w) ==
  /\ newValue \in Values
  /\ w \in observed
  /\ LET guardRec == [kind |-> "at", version |-> w.version, event |-> w.event]
         v == w.version
     IN
     \/ UnchangedPath(newValue, guardRec)
     \/ /\ ~(rowValue # Null /\ rowValue = newValue)
        /\ IF v > head THEN
             /\ lastOutcome' = "revision_above_head"
             /\ lastGuard' = guardRec
             /\ UNCHANGED <<head, audit, rowVersion, rowValue, observed, epoch>>
           ELSE IF ~Present(w) THEN
             \* WriteId::present / Refusal::RevisionHistoryMismatch
             /\ lastOutcome' = "revision_history_mismatch"
             /\ lastGuard' = guardRec
             /\ UNCHANGED <<head, audit, rowVersion, rowValue, observed, epoch>>
           ELSE IF rowVersion > v THEN
             /\ lastOutcome' = "revision_mismatch"
             /\ lastGuard' = guardRec
             /\ UNCHANGED <<head, audit, rowVersion, rowValue, observed, epoch>>
           ELSE
             CommitWrite(newValue, guardRec, PickEvent)

\*---- point-in-time restore / failover to another history ----\*
\* Replaces the live store with an independently written history that may
\* reuse the same counters under different publication_id values. Observed
\* WriteIds from the abandoned history remain usable as operator-held guards.

\* Point-in-time restore of a one-write history that reuses counter 1 under a
\* different publication_id (crates/batter-flags-postgres/tests/revision_guard.rs).
RestoreAlternateHistory ==
  /\ epoch < 2
  /\ head = 1
  /\ rowVersion = 1
  /\ audit[1] \in Events
  /\ \E other \in Events \ {audit[1]}, newVal \in Values \cup {Null}:
       /\ head' = 1
       /\ audit' = [v \in Versions |-> IF v = 1 THEN other ELSE Null]
       /\ IF newVal = Null
            THEN /\ rowVersion' = 0
                 /\ rowValue' = Null
            ELSE /\ rowVersion' = 1
                 /\ rowValue' = newVal
       /\ epoch' = epoch + 1
       /\ lastOutcome' = "none"
       /\ lastGuard' = [kind |-> "none"]
       /\ UNCHANGED observed

Done ==
  /\ epoch = 2 \/ head = MaxVersion
  /\ UNCHANGED <<head, audit, rowVersion, rowValue, observed, lastOutcome, lastGuard, epoch>>

WriteInitialAction == \E val \in Values: WriteInitial(val)
WriteAtAction == \E val \in Values, w \in observed: WriteAt(val, w)

Next ==
  \/ WriteInitialAction
  \/ WriteAtAction
  \/ RestoreAlternateHistory
  \/ Done

vars == <<head, audit, rowVersion, rowValue, observed, lastOutcome, lastGuard, epoch>>

Spec == Init /\ [][Next]_vars

(***************************************************************************)
(* Property: a changing write authorized by RevisionGuard::At(v,e) only    *)
(* commits when (v,e) is an audit row in the live history.                 *)
(* Harm if broken: after restore, a stale listing authorizes overwriting   *)
(* a key that has already diverged under a reused counter.                 *)
(***************************************************************************)

ChangingWriteKeepsHistory ==
  lastOutcome = "written" /\ lastGuard.kind = "at"
    => Present([version |-> lastGuard.version, event |-> lastGuard.event])

\* After a restore has reused a counter, a changing write with a foreign
\* WriteId must not commit (it may only be unchanged or refused).
NoForeignHistoryChange ==
  ~(lastOutcome = "written"
    /\ lastGuard.kind = "at"
    /\ ~Present([version |-> lastGuard.version, event |-> lastGuard.event]))

=============================================================================
)
