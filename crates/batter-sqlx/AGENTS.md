# PostgreSQL operation adapter guide

## Purpose

Optional SQLx 0.9 PostgreSQL connection disposition and owned transaction/snapshot
scopes. Domain SQL and replay policy remain downstream. Follow the root Unix-only policy.
PostgreSQL 18 is the minimum supported server.

## Key entrypoints

- `src/lib.rs`: default-retiring lease, consuming native migration execution
  (`migrate`, and `migrate_and_apply` for managed objects), bounded probe, pool
  cleanup registration. `pool_in` requires a session profile and returns a
  `PgProfiledPool` only after registering closure; caller-owned construction and
  native-hook composition live in `low_level`.
- `src/managed.rs` and `src/managed/`: the pure `ManagedObjectManifest`
  (`source.rs` lexer and header validation), the migrate-then-apply transaction
  (`apply.rs`) and the catalog resolution, ledger shape and canonical rendering
  shared with verification (`catalog.rs`). ADR-013 owns the boundary.
- `src/native_query.rs`, `src/pooled_query.rs`: sealed native query dispatch, fixed
  error mapping and parent-clamped query/cleanup budgets; retain observed results
  before pool-return cleanup without exposing the native owner.
- `src/decision_read.rs`, `src/decision_read/`: `PgDecisionRead`, the consuming
  one-statement decision read for a last decision before an irreversible effect,
  on a `PgProfiledPool` only: retirement for every outcome, no await after the
  result, an exact clock and cancellation check before every poll, and the
  explicit `PgDecisionStage`/`PgDecisionError` outcome (`error.rs`).
  `prepared.rs` is the private SQLx executor that resupplies the arguments the
  read took before acquiring, so the statement always uses the extended
  protocol and a named statement, and that turns a response without a completed
  command into `NoCommand`. It reuses the pooled fetch shapes and `PgLease`'s
  retire-on-drop disposition.
- `src/session.rs`: low-level opaque session execution; no public transaction-start authority.
- `src/atomic.rs`, `src/atomic/`: owned READ COMMITTED scopes, XID continuity,
  savepoint recovery and terminal completion evidence.
- `src/profiled_pool.rs`: shared immutable profile and all three native pool hooks.
- `src/atomic_context.rs`: unprofiled/profile-owned runners retain native completion before
  operation-budget resolution; callers do not own acknowledgement publication.
- `src/snapshot.rs`: owned REPEATABLE READ READ ONLY inspection boundary.
- `src/failure.rs`: redacted native causes and conservative classifications.
- `src/verification.rs` and `src/verification/`: owned read-only migration and
  serving-authority inspection; validated policy construction and canonical
  limits are in the README.
- `tests/postgres_live.rs`: explicitly selected external-database contracts.
- `tests/decision_read.rs`, `tests/decision_read/{acknowledgement,encode,frontend,peer,protocol,statement}.rs`:
  offline wire transcripts of decision reads from a scripted protocol peer that
  answers the profile's prepared settings and verification statements by their
  exact text and acknowledges its simple-query reset commands (`ROLLBACK`,
  `DISCARD ALL`, `SET ROLE`) by their first word, so it records but does not
  validate them; the live cases in `tests/atomic_live/decision_{read,table}.rs`
  supply the server evidence for the reset. Retirement requires EOF at a frame
  boundary. The peer validates the protocol version and login before recording
  startup, preserves occupied names until Close or the profile’s exact DISCARD ALL,
  records each argument’s format and bytes, and checks Bind arity and the
  requested output formats against its prepared description and binary rows.
  A rejected frame or failed write ends the transcript. The deadline
  races with unread replies can observe a TCP reset and check local retirement.
  The transcripts bind no type
  declared by name; `tests/atomic_live/decision_types.rs` shows SQLx looking one
  up between Parse and Bind when it is nested in a composite argument.
- `tests/atomic_live/decision_schema.rs`: the schema each live decision case
  creates its objects in. Its name is `batter_decision_<UUID v4>`, generated in
  the test process. No persistent object goes in `public`, and no name derives
  from a PID. A temporary table belongs to the session that created it, and
  PostgreSQL drops it when that session ends. The fixture is test
  infrastructure: its teardown and abandonment behaviour has no live tests of
  its own and is unverified. The decision cases exercise its success path on
  every run. Offline tests in `tests/offline.rs` check that combining the steps
  keeps every error and that a pending observation fails on the first poll at
  the exact deadline. Live decision observations in `decision_backend.rs`
  match PID and start time for statement, lock and disappearance checks. The
  remaining points describe the schema fixture's teardown boundary.
  - Every live decision case runs through one runner,
    `decision_case(profile, body)`. The profile is the case's: the case schema
    as search path, or `public`. The runner builds the pool, creates the schema
    and gives the body the schema, the fixture and the pool. Whatever the body
    did, it closes the pool, tears the schema down and finishes the fixture.
    Creating and removing a schema are private to that module, so no case
    orders or skips those steps.
  - Teardown is one `DROP SCHEMA <name> CASCADE`, with `IF EXISTS` only when the
    outcome of CREATE SCHEMA is unknown.
  - Statements run on one control connection within the shared local bound.
    The connection counts as abandoned from the moment a statement is sent until
    the server answers it with success, or with an ERROR-severity refusal. So a
    give-up, a call dropped before its answer, a FATAL response and a client-side
    error each leave it abandoned, and a statement for an abandoned connection
    is refused unsent. Teardown signals no backend. It closes the control
    connection, then waits, within a bound, until the backend is gone, before
    dropping anything. The backend is identified by the PID and start time
    recorded at connect, so a reused PID does not count. If the backend does not
    end within the bound, that is a teardown error.
  - Teardown drops the schema on a fresh connection. The control and teardown
    connections set the server timeouts a login may default to zero. These
    timeout and never-reused rules cover only the connections the case schema
    opens itself. The support fixture's blocker and observer are shared base
    support and use the same observation deadline.
  - One explicit state, matched exhaustively by teardown. Either the schema was
    not created (CREATE SCHEMA never sent, or refused with ERROR severity), or
    the connection is open with phase unknown, usable or abandoned. A panicking
    body becomes an error, so teardown follows every body outcome.
  - Boundary: the live suite runs in a disposable database that only the suite
    uses. A case never drops an object outside its own schema, except the
    dependents described next, and it attempts teardown on every path. It does
    not defend against a session that looks a case's schema up in the catalogs
    and alters it or makes its own objects depend on it; CASCADE drops such
    dependents wherever they are. When the fixture gives up on a statement,
    what the server reported afterwards is not collected. If teardown fails,
    its error is in the result, and the schema may remain.
  - Never drop by name outside the case's schema, and never reuse a connection
    the fixture gave up on.
- `tests/managed_objects_live.rs`, `tests/managed_objects_fixture.rs`: managed
  object apply/verify contracts on a self-provisioned schema and logins.

## Edit here for X

Keep connection and transaction lifecycle mechanics here and migration selection,
replay, domain SQL and provisioning policy in applications. Generic read-only
verification owns its lease, snapshot and disposition. Non-empty protected plans can
check exact SQLx 0.9 ledger shape/history, scoped definer `search_path`,
coarse reachable current-database ownership, and a managed-object ledger and
its live definitions; migration selection, routine protocols, object source,
ownership transfer and grant-manifest contents remain downstream. Batter applies
a consumer-declared managed object set only through `migrate_and_apply`, after
the consumer's migrator on the same lease; never add an apply-only path. The pure
exact-role compiler and inert grant renderer live here; they must not acquire a
connection, execute SQL or become a provisioner. The runnable
consumer is `examples/postgres-lifecycle`.

## Invariants

Dropping an unsuccessful lease detaches and drops the client connection.
Ordinary pool return requires a private proof created only after application
success and a successful same-connection
`ROLLBACK` round trip. This synchronizes raw open or failed transactions that the
native executor can create but does not reset arbitrary session state. Failure or
cancellation before that proof retires the connection. Local capacity release and
Pool::close do not acknowledge server-session termination, rollback or remote
cancellation; detached sessions can exceed max_connections.
Every SQLx feature must remain independent of Runledger. Never add a callback
that exposes a replaceable native resource to implement an adapter bridge.
The canonical run_atomic runner withholds outputs until acknowledged disposition.
Its Live/InFlight/Poisoned state retains the first terminal cause independently
of callback error handling. Abandonment is explicit, not a synthetic DB failure.
Only PgAtomicUncertainty may represent uncertain disposition; PgScopeFailure
excludes ordinary application rejections. Do not broaden downstream wrappers.
There is no public PgSession::begin or PgTransaction; manual ownership is only
low_level::PgAtomicTransaction. Crate-level examples must lead with run_atomic.
Atomic/snapshot acquisition clears inherited session state and every completion
retires the connection. Profiled scopes establish declared role/path/settings
after reset and before BEGIN, and revalidate after arbitrary SQL; profiles are
policy, not permanent authority evidence. The pool-return contract describes only low-level
PgLease session work. Snapshot errors require the original guard before clean
rollback classification; read-only inspectors have a distinct capability.
Recoverable atomic scopes consume their owner and release their parent savepoint (including
all nested application savepoints) before returning usable state. Inner operation
errors may return the owner only after rollback and continuity revalidation.
Fail-fast runners keep one birth guard and omit per-operation savepoints on
successful calls. A rejection acknowledges whole rollback before returning;
caught rejections cannot regain SQL or commit authority. Explicit recoverable_sql
retains operation recovery. Application savepoints may persist between fast calls.
Boundary/transport loss and abandonment remain uncertain, never known rollback.
Commit validates immediately before COMMIT; no await follows its acknowledgement.
Never equate retirement, commit cancellation or an unconfirmed commit with rollback.
Public lease closures never receive a native connection or transaction and the
opaque wrappers never implement native `DerefMut`/`AsMut`; disposition must apply
to the same physical connection that was acquired.
Profile setup and verification require backend session affinity for the lifetime
of each SQLx connection. Direct connections and session pooling provide it.
A decision read takes exactly one sealed native query value, never a closure or
session, and only a `PgProfiledPool`, whose hooks roll back a returned session's
raw transaction before reuse; never add a plain-`PgPool` constructor. It adds no
BEGIN, savepoint or validation statement, and detaches its connection in the
poll that observes the result, for every outcome. Never add pool return, a
cleanup await or a second statement to it; its private stage moves from
Acquisition to Statement only immediately before the statement's first poll.
Keep command completion separate from READ COMMITTED row visibility. Scope the
statement-start MVCC snapshot to ordinary nonlocking SELECTs. Locking reads
and writes can recheck a concurrently updated target against older rows.
It takes the value's arguments before acquiring and refuses a value without
them; the statement reaches SQLx only through its private executor, whose
`Execute` value never reports absent arguments, always names its statement and
never forwards a value's prepared metadata. That fixes SQLx's column metadata
only. Query macros read by build-time ordinal and skip the runtime SQL type
check for known types. Decoding can still fail. Require matching projection
order and compatible types for these mappers. For variable order, use unique SQL
aliases and `try_get_unique` to check the name and described type even for NULL. The executor
returns a result only
after a completed command and successful end of response. Gate every mapper
and decoder behind that same boundary. Multi-row fetches buffer raw rows,
single-row fetches retain only the first, and execute discards all rows.
Construct the private executor only if the acquired connection cached a
statement during profile verification. This guards SQLx 0.9.1's named
preparation requirement even after changes to the pool's connect options. Never pass the
value straight to a connection or let SQLx choose the simple protocol, an
unnamed statement or foreign metadata for it. A bind error found before
acquisition is `Arguments`, the never-sent outcome; `Statement` stays a
diagnostic. Independently gate acquisition and statement polls on the exact
clock and cancellation, including their handoff in one poll of the read. The executor needs SQLx's `offline` feature: this crate fixes it with
feature-only `sqlx-core` and `sqlx-postgres` dependencies, naming no item of
either, and SQLx's `macros` feature for every driver selected through `sqlx`;
never enable it on any other internal SQLx crate directly. SQLx runs three sets
of simple-query lookups on the decision connection: by name for the arguments'
own types before Parse; by OID for described types between Parse and Bind; and
by name for types nested in composite or array arguments, which SQLx checks
between Parse and Bind on every execution (`apply_patches`) and looks up only
on a cache miss (`resolve_types` returns early when every type is cached).
Never claim a wire query on every execution. The two sets between Parse and
Bind are why the decision statement is always named. SQLx 0.9 interpolates array
element type names unescaped into the lookups by name, and a name can be a
runtime value; keep that documented as the caller's trust obligation, keep the
lookups outside the one-command bound as SQLx's own statements (the
coordinator's recorded scope decision), and never describe them as safe.
Canonical entry points (`PgLease::acquire`, `PgQueryHandle` helpers,
`PgDecisionRead` fetch methods, every `run_atomic*`) heap-allocate their whole
operation exactly once on first poll;
public variants share private unboxed workflows instead of boxing each other.
Transaction birth is one `dyn Send` erasure, and futures generic over consumer
types acquire through `crate::acquire`. Construct adapter futures inside their
operation boundary (`retain*` take constructors); never pass one by value
through nested layers. `tests/future_size.rs` and the facade composed-handler
consumer guard these sizes and the consumer's default recursion limit.
Never log native error contents automatically. Core and generic support remain
independent of SQLx. Never provision PostgreSQL in this package. Verifier discovery preserves selected
object identities separately from effective ACL sources. Evaluation shares one
cooperative work/report budget; exhaustion cannot produce a partial pass.
Classify selected namespace semantics before ledger or authority inspection;
temporary namespaces are unsupported, not ordinary ACL objects. Required and
excess checks share captured catalog state: native privilege functions can see
newer grants through catalog caches. Use them as stable-fixture test references.
PUBLIC relation/column default precedence belongs to the shared policy index.
Relation and sequence targets share PostgreSQL's `pg_class` namespace: reject
cross-kind identities in pure authority compilation and when a migration ledger
is composed with authority, regardless of plan construction order. A valid
declaration that meets the opposite catalog kind is database drift: retain its
ordinary missing-object or missing-privilege finding and apply discovery defaults to the observed kind through
the separate catalog-evaluation policy; do not merge both kinds into one policy.
Construct that private evaluation policy incrementally inside the shared
checkpointed traversal. Do not route catalog-generated defaults back through the
external draft compiler or add a synchronous whole-policy sort/index phase.
Ledger inheritance is unsupported; standalone ledger reads use ONLY so planner
inheritance refresh cannot mix relation membership with older snapshot rows.
High-level SQLx ledgers additionally require the exact six-column and primary-key
shape. Schema-setting checks remain independent of serving-role authority.
Managed-object apply and verification share one catalog module: identities are
resolved by catalog joins (never `regprocedure` input), definitions render under
the fixed settings in `catalog.rs`, and apply requires every executed statement
to have written its declared identity (`xmin` equals the current transaction).
Apply re-executes only new, changed or drifted entries and drops only retired
objects that exist as the retired kind, never with `CASCADE`. A pending
constraint trigger, which PostgreSQL cannot replace, and a pending plain trigger
whose name a constraint trigger holds, drop the live holder and run their
source inside the apply transaction, after routines. `DROP TRIGGER` ignores
the kind, so every trigger drop takes `LOCK TABLE ONLY ... ACCESS EXCLUSIVE`
(tables and partitioned tables), re-reads that trigger and acts on the fresh
kind, then checks that the table's name still resolves to the relation it
read (views and foreign tables are read unlocked); apply pins READ COMMITTED
so the re-read sees committed replacements, takes every lock its trigger
statements need first (`LOCK TABLE ONLY ... NOWAIT` in a savepoint for each
table and each partition of a partitioned table's tree, walked through
`pg_inherits` because `pg_partition_tree` takes locks, waiting for one refused
relation at a time while holding none of the others, then re-reading the trees
and retaking a changed set; foreign partitions cannot be locked and stay out;
work the post-retirement catalog read adds beyond that set is refused before
any further lock),
and runs every drop before any routine source or trigger create, so it never
upgrades a held table lock or waits while holding part of the set, except that
a plain row trigger statement locks a foreign partition while holding the
rest; each lock needs `MAINTAIN`, `UPDATE`, `DELETE` or `TRUNCATE` on its
relation, partitions included, and Batter never grants it;
classify kinds through
`ManagedObjectKind::is_trigger`/`is_routine`/`sql_keyword`, never by comparing
with one variant; ledger kind names never change; library
statements run under the canonical settings and sources under the session's;
a revoke is re-read because PostgreSQL only warns when it removes nothing;
trigger hashes include `tgenabled`; it locks the ledger `ACCESS EXCLUSIVE`
and verification locks it `ACCESS SHARE` before its snapshot, because rendering
reads catalog caches rather than the snapshot. The ledger is never the SQLx
ledger and apply never writes migration history. Managed DDL requires a private
release authorization from the locked ledger: lower revisions and equal revisions
with a different digest are refused. Existing unversioned ledgers upgrade only
with a matching baseline digest, adding the sixth `release_revision` column that
older writers reject. Keep revision publication and application SQL in the same
transaction; arbitrary migrations still precede that transaction.
New supported semantics require primary PostgreSQL18 evidence and native tests.

## Common commands

Run `cargo test -p batter-sqlx --features test-support --locked` for offline contracts and
`bash scripts/test_sqlx_live.sh` with `DATABASE_URL`, a known-good password
endpoint in `BATTER_SQLX_AUTH_ACCEPT_URL` and a superuser connection to a
dedicated disposable cluster in `BATTER_SQLX_ADMIN_URL` for the ignored live cases. The explicit
invocation must fail when prerequisites are missing. Also run the root
complete pinned-toolchain verification, including HTTP smoke profiles, locally;
the pinned toolchain is also the minimum.

## Optional fixture support

Read [the canonical fixture contract](README.md#optional-fixture-support) before
changing `src/test_support.rs`, `src/test_support/` or fixture tests. Keep that
contract in the README rather than duplicating it here. Declared capacity, the
lease-bound pool logins and the resolve/construct/check order live in
`src/test_support/plan.rs`; never let a declaration select another server or
database, and keep every pool registered before the first check. Session observation and
retry ownership live in `src/test_support/sessions.rs`; retained outcomes and
redacted summaries live in `src/test_support/report.rs`. Reference composition
and live failure controls belong to `examples/reference-service`, not the generic
`batter-test-support` crate.
