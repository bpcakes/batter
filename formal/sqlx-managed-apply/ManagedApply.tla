---------------------------- MODULE ManagedApply ----------------------------
(***************************************************************************)
(* Model of batter-sqlx migrate-then-apply on one ledger: two appliers and *)
(* one read-only verifier.                                                 *)
(*                                                                         *)
(* Covered code:                                                           *)
(*   crates/batter-sqlx/src/managed/apply.rs :: migrate_and_apply          *)
(*     session advisory lock keyed by the ledger, held across both phases  *)
(*     migrator.run_direct: one committed transaction per migration        *)
(*     connection.begin, lock_ledger (ACCESS EXCLUSIVE), release::authorize*)
(*     transaction.commit -> CommitUnconfirmed on any failure              *)
(*     ReturnToPool tail: pg_advisory_unlock, then PgLease::finish_query   *)
(*   crates/batter-sqlx/src/managed/apply/release.rs :: authorize          *)
(*     requested < installed -> Downgrade                                  *)
(*     same revision, other digest -> RevisionConflict                     *)
(*   crates/batter-sqlx/src/managed/apply/release.rs                       *)
(*     refuse_before_migrations: the same two refusals, decided under the  *)
(*     session lock before the migrator runs                               *)
(*   crates/batter-sqlx/src/managed/application.rs :: migrate_and_apply_with*)
(*     ConnectionDisposition::Close: no await after the acknowledged commit*)
(*   crates/batter-sqlx/src/session.rs :: prepare_pool_return              *)
(*     BEGIN/ROLLBACK handshake: idle transaction state, no session reset  *)
(*   crates/batter-sqlx/src/lib.rs :: PgLease Drop                         *)
(*     retirement detaches the client; the server session ends later       *)
(*   crates/batter-sqlx/src/verification/managed_objects.rs                *)
(*     lock_before_snapshot (ACCESS SHARE), ledger rows from the snapshot, *)
(*     definitions rendered from the catalog as committed at render time   *)
(*                                                                         *)
(* One apply transaction installs the manifest's objects and its ledger    *)
(* row together; both are named by the manifest digest here. Each applier  *)
(* is one deploy attempt of a build chosen freely at Init.                 *)
(*                                                                         *)
(* AuthorizeBeforeMigrate = TRUE is the early release read the code        *)
(* makes. check.py also runs the model with it FALSE, the code before      *)
(* that read, and requires the two refusal counterexamples. Two more       *)
(* constants switch on a change the code does not make today. With both    *)
(* FALSE the model is the code as written, and the hazard properties at    *)
(* the end each have a counterexample.                                     *)
(*                                                                         *)
(* Assumptions:                                                            *)
(*   Every build carries a prefix 1 .. mig of one migration sequence, so a *)
(*   database ahead of a build has no pending migration for it. A build    *)
(*   may set Migrator::set_ignore_missing, which Batter does not reject.   *)
(*   SQLx lists the applied versions once per run: a version another       *)
(*   session commits afterwards is attempted again and fails on its row.   *)
(*                                                                         *)
(* Assumptions that a constant drops. The code checks neither; check.py    *)
(* also runs the model with each one dropped and requires the              *)
(* counterexamples.                                                        *)
(*   LeasedSessionMayHoldKey = FALSE: a leased session does not already    *)
(*   hold the ledger's advisory key. PostgreSQL counts session advisory    *)
(*   locks, so one unlock would leave such a session holding it.           *)
(*   MigrationMayChangeKey = FALSE: migration SQL, which runs on the       *)
(*   session holding the key, neither takes it again nor releases it, for  *)
(*   example through pg_advisory_unlock_all().                             *)
(*                                                                         *)
(* Assumptions that are not modeled. The code enforces none of them:       *)
(* validate_migrator reads the no_tx flags, not the SQL or the table name. *)
(* Each property named here says nothing once its assumption is broken.    *)
(*   Every build's migrator resolves the same SQLx history table.          *)
(*   Migrator::dangerous_set_table_name can choose another one: such a     *)
(*   build applies version 1 again, and with the key released both builds  *)
(*   can hold a version-1 row at once. MigrationRowIsNext and the failure  *)
(*   on an existing row describe one table only, and that table as SQLx    *)
(*   creates it: with a deferred primary key two sessions could both write *)
(*   a version's row and send COMMIT.                                      *)
(*   Migrations leave the rows of that table alone, so the applied         *)
(*   versions are always 1 .. schema. After a migration deletes the row of *)
(*   an older version, SQLx applies that version again; MigrationRowIsNext *)
(*   and MigratorDone do not describe such a history.                      *)
(*   Migrations leave the managed ledger alone. One that raises the        *)
(*   installed revision makes release::authorize refuse a build the early  *)
(*   check let through, after that migration has committed. So             *)
(*   RefusalMigratesNothing and RefusalPreparesNothing hold only for       *)
(*   migrations that write neither the advisory key nor the ledger.        *)
(*   Migrations leave the managed definitions alone. The verifier's        *)
(*   ACCESS SHARE lock holds back the apply transaction, not a migration:  *)
(*   one that replaces a managed routine between the verifier's snapshot   *)
(*   and its rendering is not caught by VerifierComparesOneCommit, which   *)
(*   covers apply commits only.                                            *)
(*   A migration not marked no_tx keeps SQLx's transaction open. If its    *)
(*   SQL commits, the version's row is written outside any transaction     *)
(*   and stays when the caller is cancelled before SQLx sends its own      *)
(*   COMMIT, where the model discards it. The refusal properties and       *)
(*   Serialized do not cover such a migration.                             *)
(*   Each leased connection stays on one PostgreSQL backend. PgLease takes *)
(*   any SQLx pool, and nothing can establish that from inside one. Behind *)
(*   transaction or statement pooling the lock statement and the           *)
(*   migrations can run on different backends, and a second applier can be *)
(*   handed the backend that holds the key. Serialized, and every property *)
(*   that rests on the key, describes a direct connection or session       *)
(*   pooling only.                                                         *)
(*   The ledger stores what apply writes to it. inspect_ledger_shape       *)
(*   accepts a ledger with user triggers, and the upsert does not count    *)
(*   the rows it changed. A trigger that suppresses the manifest row's     *)
(*   update leaves the old digest beside the new definitions.              *)
(*   LedgerMatchesObjects cannot see that: ServerCommit writes both from   *)
(*   the manifest.                                                         *)
(*                                                                         *)
(* Out of scope: SQLx's own migrator advisory lock, checksum mismatches,   *)
(* no_tx migrations, the execution_time SQLx writes after each migration   *)
(* commits, legacy or invalid ledgers, drift and the pending set, the      *)
(* trigger table lock rounds, the application callback, a session that     *)
(* arrives with an open transaction, a retired session still queued for    *)
(* the advisory lock, and liveness.                                        *)
(***************************************************************************)

EXTENDS Integers, FiniteSets, TLC

CONSTANTS
  Appliers,                \* deploy attempts, e.g. {a1, a2}
  MaxMigration,            \* highest SQLx migration version any build carries
  MaxRevision,             \* highest managed revision any build declares
  Digests,                 \* manifest digests, e.g. {d1, d2}
  Tainting,                \* migration versions whose SQL changes session settings
  AuthorizeBeforeMigrate,  \* the early release read; FALSE is the code before it
  ResetOnPoolReturn,       \* a profiled pool's after_release, or a proposed DISCARD ALL
  RetainCommittedOutcome,  \* proposed: record the acknowledgement outside the future
  LeasedSessionMayHoldKey, \* drop the assumption that a leased session lacks the key
  MigrationMayChangeKey,   \* drop the assumption that migrations leave the key alone
  StartInstalled           \* start from a database that already holds a release

ASSUME Cardinality(Appliers) >= 2
ASSUME MaxMigration \in Nat /\ MaxMigration >= 1
ASSUME MaxRevision \in Nat /\ MaxRevision >= 2
ASSUME Cardinality(Digests) >= 2
ASSUME Tainting \subseteq 1 .. MaxMigration
ASSUME AuthorizeBeforeMigrate \in BOOLEAN
ASSUME ResetOnPoolReturn \in BOOLEAN
ASSUME RetainCommittedOutcome \in BOOLEAN
ASSUME LeasedSessionMayHoldKey \in BOOLEAN
ASSUME MigrationMayChangeKey \in BOOLEAN
ASSUME StartInstalled \in BOOLEAN

VARIABLES
  manifest,    \* per applier: migrations carried, revision, digest, disposition
  created,     \* the migrator setup objects that exist
  schema,      \* highest migration committed in the SQLx history table
  ledger,      \* committed manifest row of the managed ledger
  objects,     \* digest of the committed managed definitions
  history,     \* every manifest row ever committed
  commits,     \* how many apply transactions have committed: names each commit
  advisory,    \* session holding the ledger's advisory key
  held,        \* how many times each session has acquired that key
  exclusive,   \* holder of ACCESS EXCLUSIVE on the managed ledger
  pc,          \* where each applier's future is
  session,     \* where each applier's physical session is
  taint,       \* the session carries settings changed by migration SQL
  outcome,     \* what the caller learned from the migrate_and_apply future
  flight,      \* the COMMIT of the apply transaction, as the server has it
  known,       \* the newest migration this attempt's migrator takes as applied
  mrow,        \* the version whose SQLx ledger row this session's open transaction
               \* wrote, or 0
  mflight,     \* the COMMIT of that migration transaction is sent and undecided
  migrated,    \* this attempt committed a migration
  prepared,    \* this attempt's migrator committed a setup object
  acked,       \* the client read the COMMIT acknowledgement
  receipt,     \* the acknowledgement is recorded where a dropped future leaves it
  overlapped,  \* another applier committed during this one's locked window
  vpc,         \* where the verifier is
  shared,      \* the verifier holds ACCESS SHARE on the managed ledger
  snapshot,    \* the commit whose ledger rows the verifier's snapshot holds
  seen         \* the commits one verification took its rows and definitions from

Free == "free"
NoDigest == "none"
NoLedger == [rev |-> 0, digest |-> NoDigest]

LedgerRows == [rev: 1 .. MaxRevision, digest: Digests]

\* An installed release counts as the first commit; each applier adds at most one.
MaxCommits == Cardinality(Appliers) + 1

\* What run_direct creates where absent: the SQLx history table every build
\* uses, and a schema that only some builds' migrators are configured with.
SetupObjects == {"table", "schema"}
Manifests ==
  [mig: 0 .. MaxMigration, rev: 1 .. MaxRevision, digest: Digests,
   pool: BOOLEAN,      \* ReturnToPool (migrate_and_apply) or Close (..._with)
   lenient: BOOLEAN]   \* Migrator::set_ignore_missing(true)

\* Appliers and digests are interchangeable; TLC explores one of each class.
Symmetry == Permutations(Appliers) \cup Permutations(Digests)

Active ==
  {"lock", "check", "setup", "table", "migrate", "recorded", "migrating", "begin",
   "apply", "commit", "ack", "unlock", "return"}
Outcomes ==
  {"pending", "ok", "release", "migration", "statement", "commit_unconfirmed",
   "interrupted"}

TypeOK ==
  /\ manifest \in [Appliers -> Manifests]
  /\ created \subseteq SetupObjects
  /\ schema \in 0 .. MaxMigration
  /\ ledger \in LedgerRows \cup {NoLedger}
  /\ objects \in Digests \cup {NoDigest}
  /\ history \subseteq LedgerRows
  /\ commits \in 0 .. MaxCommits
  /\ advisory \in Appliers \cup {Free}
  /\ held \in [Appliers -> 0 .. 2]
  /\ exclusive \in Appliers \cup {Free}
  /\ pc \in [Appliers -> Active \cup {"idle", "done"}]
  /\ session \in [Appliers -> {"none", "owned", "zombie", "pooled", "ended"}]
  /\ taint \in [Appliers -> BOOLEAN]
  /\ outcome \in [Appliers -> Outcomes]
  /\ flight \in [Appliers -> {"none", "sent", "committed", "aborted"}]
  /\ known \in [Appliers -> 0 .. MaxMigration]
  /\ mrow \in [Appliers -> 0 .. MaxMigration]
  /\ mflight \in [Appliers -> BOOLEAN]
  /\ migrated \in [Appliers -> BOOLEAN]
  /\ prepared \in [Appliers -> BOOLEAN]
  /\ acked \in [Appliers -> BOOLEAN]
  /\ receipt \in [Appliers -> BOOLEAN]
  /\ overlapped \in [Appliers -> BOOLEAN]
  /\ vpc \in {"idle", "locked", "snapped", "rendered"}
  /\ shared \in BOOLEAN
  /\ snapshot \in 0 .. MaxCommits
  /\ seen \in [ledger: 0 .. MaxCommits, objects: 0 .. MaxCommits]

\* A new database, or one where an earlier deployment that carried no migration
\* has installed the lowest revision, which both appliers may still upgrade:
\* only the second lets the verifier start, and hold its snapshot, before
\* either applier has committed.
Init ==
  /\ manifest \in [Appliers -> Manifests]
  /\ created = IF StartInstalled THEN {"table"} ELSE {}
  /\ schema = 0
  /\ ledger \in IF StartInstalled THEN [rev: {1}, digest: Digests] ELSE {NoLedger}
  /\ objects = ledger.digest
  /\ history = IF StartInstalled THEN {ledger} ELSE {}
  /\ commits = IF StartInstalled THEN 1 ELSE 0
  /\ advisory = Free
  /\ held = [a \in Appliers |-> 0]
  /\ exclusive = Free
  /\ pc = [a \in Appliers |-> "idle"]
  /\ session = [a \in Appliers |-> "none"]
  /\ taint = [a \in Appliers |-> FALSE]
  /\ outcome = [a \in Appliers |-> "pending"]
  /\ flight = [a \in Appliers |-> "none"]
  /\ known = [a \in Appliers |-> 0]
  /\ mrow = [a \in Appliers |-> 0]
  /\ mflight = [a \in Appliers |-> FALSE]
  /\ migrated = [a \in Appliers |-> FALSE]
  /\ prepared = [a \in Appliers |-> FALSE]
  /\ acked = [a \in Appliers |-> FALSE]
  /\ receipt = [a \in Appliers |-> FALSE]
  /\ overlapped = [a \in Appliers |-> FALSE]
  /\ vpc = "idle"
  /\ shared = FALSE
  /\ snapshot = 0
  /\ seen = [ledger |-> 0, objects |-> 0]

database == <<created, schema, ledger, objects, history, commits>>
locks == <<advisory, held, exclusive>>
notes == <<taint, migrated, prepared, acked, receipt>>
pending == <<mrow, mflight>>
appliers == <<pc, session, outcome, flight, known, pending, notes, overlapped>>
verifier == <<vpc, shared, snapshot, seen>>

\*---- helpers ----\*

\* release::authorize against the manifest row `row`.
Refused(a, row) ==
  /\ row # NoLedger
  /\ \/ manifest[a].rev < row.rev
     \/ manifest[a].rev = row.rev /\ manifest[a].digest # row.digest

\* From the session lock until the COMMIT is acknowledged, for as long as the
\* server session lives: the span in which no other apply of this ledger may
\* land. A COMMIT the server has not yet decided, of a migration or of the
\* apply, keeps the window open after the future is gone. The window is the
\* session's, not the client's: once the session has ended nothing of this
\* attempt can still commit, whatever its client has yet to notice.
InWindow(a) ==
  \/ /\ session[a] = "owned"
     /\ pc[a] \in {"check", "setup", "table", "migrate", "recorded", "migrating", "begin",
                  "apply", "commit", "ack"}
  \/ mflight[a]
  \/ flight[a] = "sent"

\* `a` committed something: mark every other applier inside its window.
Overlap(a) ==
  overlapped' = [b \in Appliers |-> overlapped[b] \/ (b # a /\ InWindow(b))]

\* The future ends, returned or dropped, and its lease with it: the caller
\* learns `result`. Dropping the lease only detaches the client; the server
\* session keeps its locks until it ends. Notes that no property reads again
\* are cleared, so attempts that differ only in them are one state: a retired
\* session never reaches the pool, only a refusal is asked what it committed,
\* only an interruption is asked about its acknowledgement, and the migrator's
\* list of applied versions is gone with the future.
Return(a, result) ==
  /\ pc' = [pc EXCEPT ![a] = "done"]
  /\ outcome' = [outcome EXCEPT ![a] = result]
  /\ session' = [session EXCEPT ![a] = "zombie"]
  /\ known' = [known EXCEPT ![a] = 0]
  /\ taint' = [taint EXCEPT ![a] = FALSE]
  /\ migrated' = [migrated EXCEPT ![a] = @ /\ result = "release"]
  /\ prepared' = [prepared EXCEPT ![a] = @ /\ result = "release"]
  /\ acked' = [acked EXCEPT ![a] = @ /\ result = "interrupted"]
  /\ receipt' = [receipt EXCEPT ![a] = @ /\ result = "interrupted"]

Step(a, next) ==
  /\ pc' = [pc EXCEPT ![a] = next]
  /\ UNCHANGED <<outcome, session, known, notes>>

\*---- applier: migrate_and_apply ----\*

\* With the assumption dropped, the pool may hand out a session that already
\* holds the ledger's key from earlier raw SQL.
Lease(a) ==
  /\ pc[a] = "idle"
  /\ pc' = [pc EXCEPT ![a] = "lock"]
  /\ session' = [session EXCEPT ![a] = "owned"]
  /\ \/ UNCHANGED <<advisory, held>>
     \/ /\ LeasedSessionMayHoldKey
        /\ advisory = Free
        /\ advisory' = a
        /\ held' = [held EXCEPT ![a] = 1]
  /\ UNCHANGED <<manifest, known, pending, database, exclusive, outcome, flight, notes,
                 overlapped, verifier>>

\* SELECT pg_advisory_lock(key): granted when free, and again to its holder.
Lock(a) ==
  /\ pc[a] = "lock"
  /\ advisory \in {Free, a}
  /\ advisory' = a
  /\ held' = [held EXCEPT ![a] = @ + 1]
  /\ Step(a, IF AuthorizeBeforeMigrate THEN "check" ELSE "setup")
  /\ UNCHANGED <<manifest, pending, database, exclusive, flight, overlapped, verifier>>

\* release::refuse_before_migrations: lock ACCESS SHARE when the ledger exists
\* and read its committed manifest row before the migrator runs.
PreAuthorize(a) ==
  /\ pc[a] = "check"
  /\ ledger # NoLedger => exclusive = Free
  /\ IF Refused(a, ledger) THEN Return(a, "release") ELSE Step(a, "setup")
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* run_direct first creates the schemas this build's migrator is configured
\* with, a committed change of its own, and only where absent: CREATE ... IF
\* NOT EXISTS writes nothing otherwise.
MigratorSchemas(a) ==
  /\ pc[a] = "setup"
  /\ \E configured \in BOOLEAN:
       LET absent == configured /\ "schema" \notin created IN
       /\ created' = IF absent THEN created \cup {"schema"} ELSE created
       /\ prepared' = [prepared EXCEPT ![a] = absent]
       /\ IF absent THEN Overlap(a) ELSE UNCHANGED overlapped
  /\ pc' = [pc EXCEPT ![a] = "table"]
  /\ UNCHANGED <<manifest, known, pending, schema, ledger, objects, history, commits,
                 locks, session, outcome, flight, taint, migrated, acked, receipt,
                 verifier>>

\* It then creates the history table where absent, again a committed change,
\* and lists the applied versions once: what it validates and what it applies
\* both follow from that list, whatever other sessions commit afterwards.
MigratorTable(a) ==
  /\ pc[a] = "table"
  /\ LET absent == "table" \notin created IN
     /\ created' = created \cup {"table"}
     /\ prepared' = [prepared EXCEPT ![a] = @ \/ absent]
     /\ IF absent THEN Overlap(a) ELSE UNCHANGED overlapped
  /\ known' = [known EXCEPT ![a] = schema]
  /\ pc' = [pc EXCEPT ![a] = "migrate"]
  /\ UNCHANGED <<manifest, pending, schema, ledger, objects, history, commits, locks,
                 session, outcome, flight, taint, migrated, acked, receipt, verifier>>

\* The next migration absent from that list runs in its own transaction. After
\* its SQL the transaction writes the version's row in the history table. The
\* version is that table's primary key: the write waits while another session's
\* open transaction holds the same row, so only one of them can go on to COMMIT.
RecordMigration(a) ==
  /\ pc[a] = "migrate"
  /\ known[a] < manifest[a].mig
  /\ known[a] = schema
  /\ \A b \in Appliers: mrow[b] # schema + 1
  /\ mrow' = [mrow EXCEPT ![a] = schema + 1]
  /\ Step(a, "recorded")
  /\ UNCHANGED <<manifest, mflight, database, locks, flight, overlapped, verifier>>

\* Another session committed that version after the list was read: the write
\* fails on the existing row before any COMMIT is sent.
MigrationDuplicate(a) ==
  /\ pc[a] = "migrate"
  /\ known[a] < manifest[a].mig
  /\ known[a] < schema
  /\ Return(a, "migration")
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* The COMMIT of the migration transaction reaches the server.
SendMigration(a) ==
  /\ pc[a] = "recorded"
  /\ mflight' = [mflight EXCEPT ![a] = TRUE]
  /\ Step(a, "migrating")
  /\ UNCHANGED <<manifest, mrow, database, locks, flight, overlapped, verifier>>

\* The server commits that migration. The client may already be gone; no
\* property then reads what the attempt committed or what its session carries.
ServerMigrates(a) ==
  /\ mflight[a]
  /\ session[a] \in {"owned", "zombie"}
  /\ schema' = mrow[a]
  /\ mrow' = [mrow EXCEPT ![a] = 0]
  /\ mflight' = [mflight EXCEPT ![a] = FALSE]
  /\ migrated' = [migrated EXCEPT ![a] = @ \/ session[a] = "owned"]
  /\ taint' =
       [taint EXCEPT ![a] = @ \/ (session[a] = "owned" /\ mrow[a] \in Tainting)]
  /\ Overlap(a)
  /\ UNCHANGED <<manifest, created, ledger, objects, history, commits, locks, pc,
                 session, outcome, flight, known, prepared, acked, receipt, verifier>>

\* The client reads the migration's COMMIT acknowledgement.
MigrationAcknowledged(a) ==
  /\ pc[a] = "migrating"
  /\ ~mflight[a]
  /\ known' = [known EXCEPT ![a] = @ + 1]
  /\ pc' = [pc EXCEPT ![a] = "migrate"]
  /\ UNCHANGED <<outcome, session, notes>>
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* With the assumption dropped, the SQL of a pending migration may take the
\* ledger's key again or release every advisory lock of the session. Both are
\* session effects: they stand even if that migration then fails or is dropped.
\* The SQL runs before the row is written, so also for a version that will fail.
MigrationChangesKey(a) ==
  /\ MigrationMayChangeKey
  /\ pc[a] = "migrate"
  /\ known[a] < manifest[a].mig
  /\ \/ /\ advisory \in {Free, a} /\ held[a] < 2
        /\ advisory' = a
        /\ held' = [held EXCEPT ![a] = @ + 1]
     \/ /\ held[a] > 0
        /\ advisory' = Free
        /\ held' = [held EXCEPT ![a] = 0]
  /\ UNCHANGED <<manifest, database, exclusive, appliers, verifier>>

\* SQLx refuses a database whose listed migrations this build does not carry,
\* unless the migrator ignores missing versions.
MigratorRefuses(a) ==
  /\ pc[a] = "migrate"
  /\ known[a] > manifest[a].mig
  /\ ~manifest[a].lenient
  /\ Return(a, "migration")
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* Every migration absent from the list is applied. The list is not read again.
MigratorDone(a) ==
  /\ pc[a] = "migrate"
  /\ \/ known[a] = manifest[a].mig
     \/ known[a] > manifest[a].mig /\ manifest[a].lenient
  /\ known' = [known EXCEPT ![a] = 0]
  /\ pc' = [pc EXCEPT ![a] = "begin"]
  /\ UNCHANGED <<outcome, session, notes>>
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* connection.begin, then LOCK TABLE ledger IN ACCESS EXCLUSIVE MODE.
LockLedger(a) ==
  /\ pc[a] = "begin"
  /\ exclusive = Free
  /\ ~shared
  /\ exclusive' = a
  /\ Step(a, "apply")
  /\ UNCHANGED <<manifest, pending, database, advisory, held, flight, overlapped, verifier>>

\* release::authorize, then every statement of the apply, none visible before
\* COMMIT. Afterwards the future is inside transaction.commit().
Authorize(a) ==
  /\ pc[a] = "apply"
  /\ IF Refused(a, ledger) THEN Return(a, "release") ELSE Step(a, "commit")
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* The COMMIT bytes reach the server.
SendCommit(a) ==
  /\ pc[a] = "commit"
  /\ flight' = [flight EXCEPT ![a] = "sent"]
  /\ Step(a, "ack")
  /\ UNCHANGED <<manifest, pending, database, locks, overlapped, verifier>>

\* The server commits. The client may already be gone.
ServerCommit(a) ==
  /\ flight[a] = "sent"
  /\ session[a] \in {"owned", "zombie"}
  /\ LET row == [rev |-> manifest[a].rev, digest |-> manifest[a].digest] IN
     /\ ledger' = row
     /\ history' = history \cup {row}
  /\ objects' = manifest[a].digest
  /\ commits' = commits + 1
  /\ exclusive' = Free
  /\ flight' = [flight EXCEPT ![a] = "committed"]
  /\ Overlap(a)
  /\ UNCHANGED <<manifest, known, pending, created, schema, advisory, held, pc, session,
                 outcome, notes, verifier>>

\* The server fails the COMMIT instead.
ServerAborts(a) ==
  /\ flight[a] = "sent"
  /\ session[a] \in {"owned", "zombie"}
  /\ exclusive' = Free
  /\ flight' = [flight EXCEPT ![a] = "aborted"]
  /\ UNCHANGED <<manifest, known, pending, database, advisory, held, pc, session,
                 outcome, notes, overlapped, verifier>>

\* The client reads the acknowledgement. Close returns here, with no await left.
\* ReturnToPool goes on to its tail; proposed: the same poll records the
\* acknowledgement outside the future, as run_atomic_in does.
Acknowledge(a) ==
  /\ pc[a] = "ack"
  /\ flight[a] = "committed"
  /\ IF manifest[a].pool
       THEN /\ pc' = [pc EXCEPT ![a] = "unlock"]
            /\ acked' = [acked EXCEPT ![a] = TRUE]
            /\ receipt' = [receipt EXCEPT ![a] = RetainCommittedOutcome]
            /\ UNCHANGED <<outcome, session, known, taint, migrated, prepared>>
       ELSE Return(a, "ok")
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* SELECT pg_advisory_unlock(key) returned true: one acquisition is released.
Unlock(a) ==
  /\ pc[a] = "unlock"
  /\ held[a] > 0
  /\ held' = [held EXCEPT ![a] = @ - 1]
  /\ advisory' = IF held[a] = 1 THEN Free ELSE a
  /\ Step(a, "return")
  /\ UNCHANGED <<manifest, pending, database, exclusive, flight, overlapped, verifier>>

\* It returned false: the session no longer held the key. The committed result
\* is still returned and the session is retired.
UnlockRefused(a) ==
  /\ pc[a] = "unlock"
  /\ held[a] = 0
  /\ Return(a, "ok")
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* The BEGIN/ROLLBACK handshake succeeded: the session goes back to the pool.
\* A reset (DISCARD ALL) also restores settings and releases advisory locks.
PoolReturn(a) ==
  /\ pc[a] = "return"
  /\ pc' = [pc EXCEPT ![a] = "done"]
  /\ outcome' = [outcome EXCEPT ![a] = "ok"]
  /\ session' = [session EXCEPT ![a] = "pooled"]
  /\ migrated' = [migrated EXCEPT ![a] = FALSE]
  /\ prepared' = [prepared EXCEPT ![a] = FALSE]
  /\ acked' = [acked EXCEPT ![a] = FALSE]
  /\ receipt' = [receipt EXCEPT ![a] = FALSE]
  /\ IF ResetOnPoolReturn
       THEN /\ taint' = [taint EXCEPT ![a] = FALSE]
            /\ held' = [held EXCEPT ![a] = 0]
            /\ advisory' = IF advisory = a THEN Free ELSE advisory
       ELSE UNCHANGED <<taint, held, advisory>>
  /\ UNCHANGED <<manifest, known, pending, database, exclusive, flight, overlapped,
                 verifier>>

\* A statement or the connection fails where the future is waiting. Any error
\* from transaction.commit() is CommitUnconfirmed, sent or not. A backend that
\* ends while its client is still waiting is this step followed by SessionEnd:
\* until the client notices, it can do nothing that a property reads, and what
\* it then learns is this error, or the acknowledgement it had already received.
Break(a) ==
  /\ pc[a] \in Active
  /\ Return(a,
       CASE pc[a] \in {"lock", "setup", "table", "migrate", "recorded", "migrating"}
              -> "migration"
         [] pc[a] \in {"check", "begin", "apply"} -> "statement"
         [] pc[a] \in {"commit", "ack"} -> "commit_unconfirmed"
         [] OTHER -> "ok")
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* The caller's deadline or cancellation drops the future where it is waiting.
\* A dropped future returns nothing: the caller learns only the interruption.
Cancel(a) ==
  /\ pc[a] \in Active
  /\ Return(a, "interrupted")
  /\ UNCHANGED <<manifest, pending, database, locks, flight, overlapped, verifier>>

\* The server session ends, by noticing the detached client or on its own just
\* before the client fails: locks go, open transactions abort.
SessionEnd(a) ==
  /\ session[a] = "zombie"
  /\ session' = [session EXCEPT ![a] = "ended"]
  /\ advisory' = IF advisory = a THEN Free ELSE advisory
  /\ held' = [held EXCEPT ![a] = 0]
  /\ exclusive' = IF exclusive = a THEN Free ELSE exclusive
  /\ flight' = [flight EXCEPT ![a] = IF @ = "sent" THEN "aborted" ELSE @]
  /\ mrow' = [mrow EXCEPT ![a] = 0]
  /\ mflight' = [mflight EXCEPT ![a] = FALSE]
  /\ UNCHANGED <<manifest, database, pc, outcome, known, notes, overlapped, verifier>>

\*---- verifier: managed_objects::lock_before_snapshot and inspect ----\*

\* LOCK TABLE ledger IN ACCESS SHARE MODE. An absent ledger is a finding, not a
\* comparison, so it is not modeled.
VerifierLock ==
  /\ vpc = "idle"
  /\ ledger # NoLedger
  /\ exclusive = Free
  /\ shared' = TRUE
  /\ vpc' = "locked"
  /\ UNCHANGED <<manifest, database, locks, appliers, snapshot, seen>>

\* The first query fixes the repeatable-read snapshot: the ledger rows.
VerifierSnapshot ==
  /\ vpc = "locked"
  /\ snapshot' = commits
  /\ vpc' = "snapped"
  /\ UNCHANGED <<manifest, database, locks, appliers, shared, seen>>

\* pg_get_functiondef and pg_get_triggerdef read the catalog as committed now.
VerifierRender ==
  /\ vpc = "snapped"
  /\ seen' = [ledger |-> snapshot, objects |-> commits]
  /\ vpc' = "rendered"
  /\ UNCHANGED <<manifest, database, locks, appliers, shared, snapshot>>

\* Rollback ends the verification; its observations are forgotten.
VerifierFinish ==
  /\ vpc = "rendered"
  /\ shared' = FALSE
  /\ vpc' = "idle"
  /\ snapshot' = 0
  /\ seen' = [ledger |-> 0, objects |-> 0]
  /\ UNCHANGED <<manifest, database, locks, appliers>>

vars ==
  <<manifest, created, schema, ledger, objects, history, commits, advisory, held,
    exclusive, pc,
    session, taint, outcome, flight, known, mrow, mflight, migrated, prepared, acked, receipt,
    overlapped, vpc, shared, snapshot, seen>>

Done ==
  /\ \A a \in Appliers: pc[a] = "done" /\ session[a] \in {"pooled", "ended"}
  /\ UNCHANGED vars

Next ==
  \/ \E a \in Appliers:
       \/ Lease(a) \/ Lock(a) \/ PreAuthorize(a)
       \/ MigratorSchemas(a) \/ MigratorTable(a) \/ MigrationChangesKey(a)
       \/ RecordMigration(a) \/ MigrationDuplicate(a) \/ SendMigration(a)
       \/ ServerMigrates(a) \/ MigrationAcknowledged(a)
       \/ MigratorRefuses(a) \/ MigratorDone(a)
       \/ LockLedger(a) \/ Authorize(a) \/ SendCommit(a)
       \/ ServerCommit(a) \/ ServerAborts(a) \/ Acknowledge(a)
       \/ Unlock(a) \/ UnlockRefused(a) \/ PoolReturn(a)
       \/ Break(a) \/ Cancel(a) \/ SessionEnd(a)
  \/ VerifierLock \/ VerifierSnapshot \/ VerifierRender \/ VerifierFinish
  \/ Done

Spec == Init /\ [][Next]_vars

(***************************************************************************)
(* Properties the code as written must keep.                               *)
(***************************************************************************)

\* The ledger names exactly the definitions that are installed.
LedgerMatchesObjects == objects = ledger.digest

\* One revision never names two manifests.
RevisionNamesOneDigest ==
  \A x, y \in history: x.rev = y.rev => x.digest = y.digest

\* No apply replaces a newer release.
LedgerIsNewest == \A row \in history: row.rev <= ledger.rev

\* No other apply of this ledger lands between one apply's migrations and its
\* objects. Harm if broken: objects validated against a catalog that moved.
\* This rests on the assumption that migrations leave the key alone. It counts
\* setup objects, migrations and applies. It does not count the execution_time
\* SQLx writes to a migration's history row after that migration has committed.
Serialized == \A a \in Appliers: ~overlapped[a]

\* Every returned error but CommitUnconfirmed means the COMMIT of the apply
\* transaction was never sent: the managed objects and their ledger row are
\* as they were. The converse fails: CommitUnconfirmed is also returned when
\* sending it failed. This says nothing about migrations. Each has a COMMIT of
\* its own, and an attempt that returns any of these errors may have committed
\* some, or have one still sent and undecided: none of them permits a replay.
KnownFailureNeverSentApplyCommit ==
  \A a \in Appliers:
    outcome[a] \in {"release", "migration", "statement"} => flight[a] = "none"

OkMeansCommitted == \A a \in Appliers: outcome[a] = "ok" => flight[a] = "committed"

\* An open migration transaction holds the row of the next version, and holds
\* it alone. This is ownership of a pending row, not of a version: a session
\* that ends with its COMMIT sent and undecided gives the row up, and another
\* may then write it and send a COMMIT for the same version. It rests on the
\* primary key of one history table, which every build is assumed to use and
\* no migration to rewrite.
MigrationRowIsNext ==
  \A a \in Appliers:
    mrow[a] > 0 =>
      /\ mrow[a] = schema + 1
      /\ \A b \in Appliers \ {a}: mrow[b] # mrow[a]

\* The advisory key belongs to exactly the session that has acquired it.
HolderHasAcquired == \A a \in Appliers: (advisory = a) = (held[a] > 0)

\* A session back in the pool holds neither lock of the apply. This rests on
\* both assumptions about the key.
PooledSessionHoldsNoLock ==
  \A a \in Appliers: session[a] = "pooled" => advisory # a /\ exclusive # a

\* A recorded acknowledgement is never wrong.
ReceiptMeansCommitted == \A a \in Appliers: receipt[a] => flight[a] = "committed"

\* A verification compares ledger rows and definitions from the same apply
\* commit, even when two commits install the same digest. Harm if broken: a
\* false drift finding, or drift reported as clean. Migrations are assumed to
\* leave the definitions alone: the verifier's lock does not hold them back.
VerifierComparesOneCommit == vpc = "rendered" => seen.objects = seen.ledger

\* A refused release committed nothing. Without the early read the refusal
\* comes after the migrator ran, which can leave new schema under the previous
\* release's objects. Migrations and setup objects are separate properties, so
\* that each needs its own counterexample. Both rest on migrations that write
\* neither the advisory key nor the ledger.
RefusalMigratesNothing ==
  \A a \in Appliers: outcome[a] = "release" => ~migrated[a]

RefusalPreparesNothing ==
  \A a \in Appliers: outcome[a] = "release" => ~prepared[a]

\* The same for a snapshot of the release installed at the start, commit 1,
\* taken before either applier has committed. Implied by the property above;
\* check.py asks for a counterexample to this one so that its control without
\* the verifier's lock cannot pass on a snapshot taken after the first apply.
VerifierComparesInstalledCommit ==
  StartInstalled /\ vpc = "rendered" /\ seen.ledger = 1 => seen.objects = 1

(***************************************************************************)
(* Hazards. Each has a counterexample in the code as written and holds     *)
(* once its constant is TRUE.                                              *)
(***************************************************************************)

\* No session returns to the pool carrying settings a migration changed.
NoTaintInPool == \A a \in Appliers: session[a] = "pooled" => ~taint[a]

\* When a future is dropped after it read the acknowledgement, the caller can
\* still recover that acknowledgement. Today nothing outlives the future.
InterruptedAckIsRetained ==
  \A a \in Appliers: outcome[a] = "interrupted" /\ acked[a] => receipt[a]

=============================================================================
