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
- `src/session.rs`: low-level opaque session execution; no public transaction-start authority.
- `src/atomic.rs`, `src/atomic/`: owned READ COMMITTED scopes, XID continuity,
  savepoint recovery and terminal completion evidence, including the low-level
  `PgCommitError` split at `COMMIT` submission.
- `src/atomic/continuity.rs`: change evidence for a lost scope; the
  `Unconfirmed` typestate between body SQL and confirmed continuity, whose only
  exits probe the same session before a native failure is classified.
- `src/atomic_runner/outcome.rs`: `PgAtomicError`, `PgAtomicUncertainty` and the
  opaque `PgCommitNotSubmitted`, classified once at completion by cause variant
  and the change evidence recorded beside it.
- `src/atomic_rerun.rs`: `run_atomic_profiled_rerun_in`, the one authorized rerun,
  its `PgRerunAuthorization` assertion and exhaustive `PgRerunOutcome`.
- `src/profiled_pool.rs`: shared immutable profile and all three native pool hooks.
- `src/atomic_context.rs`: unprofiled/profile-owned runners retain native completion before
  operation-budget resolution; callers do not own acknowledgement publication.
- `src/snapshot.rs`: owned REPEATABLE READ READ ONLY inspection boundary.
- `src/failure.rs`: redacted native causes and conservative classifications.
- `src/verification.rs` and `src/verification/`: owned read-only migration and
  serving-authority inspection; validated policy construction and canonical
  limits are in the README.
- `tests/postgres_live.rs`: explicitly selected external-database contracts.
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
Observed boundary, isolation or access change remains uncertain wherever it is
found, and profiled validation checks continuity before profile drift: the
statement returns continuity in a row with no profile fact and evaluates and sends
profile facts only while continuity matches (the gate), and Rust decodes every
profile fact inside the profile verdict. A statement that fails as a whole is a
native failure and is probed (contract answer q3). The exact outcome rules live in
the outcome types' rustdoc; other documents summarize and link there. After body
SQL, every native failure is probed on the same session before it is classified:
keep body SQL and every runner statement up to the identifying continuity
reading (validation, savepoint release, savepoint recovery and the reading after
it) inside `Unconfirmed`, and never let an unidentified transaction block count
as no change. Only a continuity reading identifies: a successful rollback to a
runner savepoint does not, because a replacement block can reuse its name. But
an original reading does not show that the runner's savepoint survived either:
every exit passes the probe its explicit savepoint state, and while the runner
holds its savepoint an original reading counts only after a rollback to that
savepoint succeeds. Run every runner reading through `raw_sql` from text that
names only `pg_catalog` types, functions and operators, with values inlined as
escape-string (`E''`) literals and any value that may be spelled `NULL` read
from a scalar column, never a text-format array; return shared facts once, in
a row of their own, never repeated on each detail row; call no function the bound
statement it replaces did not call; never a cached prepared statement, an
unqualified cast or operator, or a bind parameter, all of which body SQL on the
same session can redirect. A failed `RELEASE` of the runner's savepoint after
that reading is uncertain unless the connection failed. The guarantee boundary
is runner-owned session state: a body that uses a runner savepoint's generated
name or forges other runner-owned state is outside the guarantees, and the
runner detects a removed savepoint only when one of its own statements touches
it; do not add machinery against such a body, and keep every case reachable
without the names detected. Transport loss the probe cannot reach, other native
failures with confirmed continuity and
abandonment are `CommitNotSubmitted`, never known
rollback: construct it only through the private completion classifier, never
from text or SQLSTATE, and never from an uncertain outcome or an interruption.
`CommitUnconfirmed` exists only after `COMMIT` was handed to the connection.
The rerun runs at most once, only after `CommitNotSubmitted` whose body result is
`Ok` or `PgScopeError::Terminal`, with a live context and the caller's explicit
assertion. Only `PgScopeError::Application` is a final rejection: a propagated
`Recovery` can carry an operation's own rejection and is rerun, so docs must say
so; never add a rerun to a policy or fail-fast runner without a way to tell a
rejection from a propagated loss. In the probe, only an `sqlx::Error::Io` whose
kind shows the transport is gone (end of stream, reset, aborted, broken pipe,
not connected, timed out) proves that nothing can answer; never let another
failure variant or I/O kind end as no change.
Commit validates immediately before COMMIT; no await follows its acknowledgement.
Never equate retirement, commit cancellation or an unconfirmed commit with rollback.
Public lease closures never receive a native connection or transaction and the
opaque wrappers never implement native `DerefMut`/`AsMut`; disposition must apply
to the same physical connection that was acquired.
Canonical entry points (`PgLease::acquire`, `PgQueryHandle` helpers, every
`run_atomic*`) heap-allocate their whole operation exactly once on first poll;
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
