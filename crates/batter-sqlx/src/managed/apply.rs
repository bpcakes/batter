use crate::CompletionStatus;
use crate::migration::{NoTxMigrationPolicy, validate_migrator};

mod abandoned;
mod drops;
pub(crate) mod late;
mod release;

#[cfg(test)]
pub(super) use drops::{drop_statement, drops_before_create};

use super::application::Stage;
use super::catalog::{
    self, CatalogError, LedgerShape, LiveObject, RenderSettings, Touched, create_ledger_sql,
};
use super::{
    Identity, ManagedObject, ManagedObjectDigest, ManagedObjectKind, ManagedObjectManifest,
    ManagedReleaseError, ManagedRevision, PublicExecute, SET_ROW,
};
use crate::{PgLease, SqlxFailure};
use drops::{Retired, drop_holder, lock_trigger_tables, require_covered, retire};
use sqlx::{AssertSqlSafe, Connection, PgConnection, SqlSafeStr};
use std::{collections::HashMap, fmt};

/// Summary of one committed manifest apply, counting executed changes (`0` DDL when
/// unchanged and undrifted; replaced constraint triggers count as created/replaced).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "an applied manifest is release evidence; log or inspect its digest"]
pub struct AppliedManagedObjects {
    digest: ManagedObjectDigest,
    revision: ManagedRevision,
    created_or_replaced: usize,
    unchanged: usize,
    retired: usize,
}

impl AppliedManagedObjects {
    /// Return the release revision committed with this manifest.
    pub const fn revision(&self) -> ManagedRevision {
        self.revision
    }

    /// Return the set digest recorded in the ledger.
    pub const fn digest(&self) -> ManagedObjectDigest {
        self.digest
    }

    /// Return how many entries were created or replaced.
    pub const fn created_or_replaced(&self) -> usize {
        self.created_or_replaced
    }

    /// Return how many entries were already installed and not re-executed.
    pub const fn unchanged(&self) -> usize {
        self.unchanged
    }

    /// Return how many retired objects still existed and were dropped.
    pub const fn retired(&self) -> usize {
        self.retired
    }
}

/// Failure during migrate-then-apply; every variant retires the leased connection and redacts
/// native causes in `Display`/`Debug` (`std::error::Error::source` retains the cause). Except
/// [`Self::CommitUnconfirmed`], managed DDL rolls back; already-committed migrations never do.
pub enum ManagedApplyError {
    /// Release ordering or legacy adoption refused this manifest.
    Release(ManagedReleaseError),
    /// Pre-lock `no_tx` rejection, session lock failure, or SQLx migrator failure before managed
    /// DDL ran; some or all pending migrations (and executed `no_tx` statements) may be committed.
    Migration(SqlxFailure),
    /// Statement failure in the managed-object transaction (ledger setup/lock, retirement,
    /// object DDL, `PUBLIC` revoke, or ledger write, including blocking dependencies).
    Statement(SqlxFailure),
    /// Existing relation at the ledger name has the wrong kind, columns, RLS, or inheritance;
    /// no managed objects or ledger changes were written.
    LedgerShape,
    /// Ledger/catalog read exceeded capacity bounds, or trigger partition trees kept changing
    /// across bounded lock rounds; no managed objects or ledger changes were committed.
    Capacity,
    /// An identity changed during apply or a statement missed its declared kind or identity.
    /// The managed transaction is rolled back.
    IdentityMismatch {
        /// The canonical identity of the entry or retirement concerned.
        identity: String,
    },
    /// Under [`PublicExecute::Revoke`], `PUBLIC` still holds `EXECUTE` after revoke (typically
    /// because the applying role does not own the routine or another grantor granted it).
    PublicExecuteRetained {
        /// The canonical identity `PUBLIC` can still execute.
        identity: String,
    },
    /// Objects the ledger records still exist, but the manifest neither declares nor retires them
    /// (matched by exact identity). Add a [`super::Retirement`] to drop one (if no other manifest
    /// manages it), or delete its ledger row with a `to_regclass`-guarded migration to keep it unmanaged.
    AbandonedObjects {
        /// The canonical ledger identities concerned, sorted and never empty.
        identities: Vec<String>,
    },
    /// `COMMIT` outcome was unconfirmed; objects may or may not be installed and replay is not
    /// authorized. Use read-only verification to inspect current database state.
    CommitUnconfirmed(SqlxFailure),
}

impl fmt::Display for ManagedApplyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Release(error) => error.fmt(formatter),
            Self::Migration(_) => formatter.write_str("migration before managed objects failed"),
            Self::Statement(_) => formatter.write_str("managed object statement failed"),
            Self::LedgerShape => {
                formatter.write_str("managed object ledger relation has an unsupported shape")
            }
            Self::Capacity => formatter.write_str("managed object catalog capacity exceeded"),
            Self::IdentityMismatch { identity } => write!(
                formatter,
                "managed object identity did not match the apply plan: {identity}"
            ),
            Self::PublicExecuteRetained { identity } => write!(
                formatter,
                "PUBLIC still holds EXECUTE on a managed routine: {identity}"
            ),
            Self::AbandonedObjects { identities } => match identities.as_slice() {
                [] => formatter
                    .write_str("managed objects still exist but are neither declared nor retired"),
                [only] => write!(
                    formatter,
                    "managed objects still exist but are neither declared nor retired: {only}"
                ),
                [first, rest @ ..] => write!(
                    formatter,
                    "managed objects still exist but are neither declared nor retired: {first} and {} more",
                    rest.len()
                ),
            },
            Self::CommitUnconfirmed(_) => {
                formatter.write_str("managed object commit was not acknowledged")
            }
        }
    }
}

impl fmt::Debug for ManagedApplyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Release(_) => "ManagedApplyError::Release",
            Self::Migration(_) => "ManagedApplyError::Migration",
            Self::Statement(_) => "ManagedApplyError::Statement",
            Self::LedgerShape => "ManagedApplyError::LedgerShape",
            Self::Capacity => "ManagedApplyError::Capacity",
            Self::IdentityMismatch { .. } => "ManagedApplyError::IdentityMismatch",
            Self::PublicExecuteRetained { .. } => "ManagedApplyError::PublicExecuteRetained",
            Self::AbandonedObjects { .. } => "ManagedApplyError::AbandonedObjects",
            Self::CommitUnconfirmed(_) => "ManagedApplyError::CommitUnconfirmed",
        })
    }
}

impl std::error::Error for ManagedApplyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Release(error) => Some(error),
            Self::Migration(error) | Self::Statement(error) | Self::CommitUnconfirmed(error) => {
                Some(error)
            }
            Self::LedgerShape
            | Self::Capacity
            | Self::IdentityMismatch { .. }
            | Self::PublicExecuteRetained { .. }
            | Self::AbandonedObjects { .. } => None,
        }
    }
}

impl ManagedApplyError {
    /// Return the retained native failure, when the variant has one.
    pub fn native(&self) -> Option<&SqlxFailure> {
        match self {
            Self::Migration(error) | Self::Statement(error) | Self::CommitUnconfirmed(error) => {
                Some(error)
            }
            Self::Release(_)
            | Self::LedgerShape
            | Self::Capacity
            | Self::IdentityMismatch { .. }
            | Self::PublicExecuteRetained { .. }
            | Self::AbandonedObjects { .. } => None,
        }
    }
}

fn statement(error: sqlx::Error) -> ManagedApplyError {
    ManagedApplyError::Statement(error.into())
}

impl From<CatalogError> for ManagedApplyError {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::Native(error) => statement(error),
            CatalogError::Capacity => Self::Capacity,
        }
    }
}

pub(crate) async fn migrate_and_apply<E: From<ManagedApplyError>>(
    lease: PgLease,
    migrator: &sqlx::migrate::Migrator,
    manifest: &ManagedObjectManifest,
    application: impl AsyncFnOnce(&mut PgConnection, &ManagedObjectManifest) -> Result<(), E>,
    return_to_pool: ConnectionDisposition,
    no_tx: NoTxMigrationPolicy,
) -> Result<AppliedManagedObjects, E> {
    transaction(
        lease,
        migrator,
        manifest,
        return_to_pool,
        no_tx,
        async |connection| {
            let (applied, settings) = apply(connection, manifest).await?;
            settings.restore(connection).await.map_err(statement)?;
            application(connection, manifest).await?;
            Ok(applied)
        },
    )
    .await
}

async fn transaction<E: From<ManagedApplyError>>(
    mut lease: PgLease,
    migrator: &sqlx::migrate::Migrator,
    manifest: &ManagedObjectManifest,
    return_to_pool: ConnectionDisposition,
    no_tx: NoTxMigrationPolicy,
    run: impl AsyncFnOnce(&mut PgConnection) -> Result<AppliedManagedObjects, E>,
) -> Result<AppliedManagedObjects, E> {
    validate_migrator(migrator, no_tx).map_err(ManagedApplyError::Migration)?;
    let return_to_pool = return_to_pool == ConnectionDisposition::ReturnToPool;
    // One session lock spans both phases, so a concurrent apply of the same
    // ledger cannot land between this connection's migrations and objects.
    // Every error below returns while it is held; dropping the lease retires
    // the session, which releases the lock with it.
    let key = manifest.lock_key();
    let connection = lease.connection_mut();
    sqlx::query("SELECT pg_catalog.pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut *connection)
        .await
        .map_err(|error| ManagedApplyError::Migration(error.into()))?;
    migrator
        .run_direct(None, &mut *connection, false)
        .await
        .map_err(|error| ManagedApplyError::Migration(sqlx::Error::from(error).into()))?;
    let mut transaction = connection.begin().await.map_err(statement)?;
    let applied = run(&mut transaction).await?;
    transaction
        .commit()
        .await
        .map_err(|error| ManagedApplyError::CommitUnconfirmed(error.into()))?;
    if !return_to_pool {
        // Arbitrary application SQL may leave session state behind. Acknowledge
        // commit without another await; dropping the lease retires that state.
        return Ok(applied);
    }
    // The objects are committed: a failed unlock retires the session rather
    // than turning a committed apply into an error.
    let unlocked = sqlx::query_scalar::<_, bool>("SELECT pg_catalog.pg_advisory_unlock($1)")
        .bind(key)
        .fetch_one(lease.connection_mut())
        .await;
    lease
        .finish_query(if matches!(unlocked, Ok(true)) {
            CompletionStatus::Succeeded
        } else {
            CompletionStatus::Failed
        })
        .await;
    Ok(applied)
}

async fn execute(connection: &mut PgConnection, sql: impl SqlSafeStr) -> Result<(), sqlx::Error> {
    sqlx::query(sql)
        .persistent(false)
        .execute(connection)
        .await
        .map(|_| ())
}

async fn apply(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
) -> Result<(AppliedManagedObjects, RenderSettings), ManagedApplyError> {
    let (settings, rows, origin) = prepare(connection, manifest).await?;
    let authorized = release::authorize(manifest, &rows, origin)?;
    let recorded = rows
        .iter()
        .map(|row| (row.identity.as_str(), row))
        .collect::<HashMap<_, _>>();
    let (pending, retired) =
        execute_changes(connection, &settings, &authorized, &rows, &recorded, None).await?;
    let applied = finish(connection, authorized, &recorded, pending, retired).await?;
    Ok((applied, settings))
}

async fn prepare(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
) -> Result<
    (
        RenderSettings,
        Vec<catalog::LedgerRow>,
        release::LedgerOrigin,
    ),
    ManagedApplyError,
> {
    // Every statement must see what committed before it ran, whatever the
    // session default: a trigger's kind is read again after its table is
    // locked, and under REPEATABLE READ that read would return the
    // transaction's first snapshot while `DROP TRIGGER` finds a newer trigger.
    execute(connection, "SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .await
        .map_err(statement)?;
    execute(connection, "SET LOCAL check_function_bodies = on")
        .await
        .map_err(statement)?;
    let settings = RenderSettings::apply(connection).await.map_err(statement)?;
    let (rows, origin) = lock_ledger(connection, manifest).await?;
    Ok((settings, rows, origin))
}

async fn finish(
    connection: &mut PgConnection,
    authorized: release::AuthorizedRelease<'_>,
    recorded: &HashMap<&str, &catalog::LedgerRow>,
    pending: Vec<&ManagedObject>,
    retired: Retired,
) -> Result<AppliedManagedObjects, ManagedApplyError> {
    let manifest = authorized.manifest();
    let (installed, live) =
        installed_objects_with_live(connection, manifest, Stage::Installed).await?;
    abandoned::refuse_reappeared_retirements(manifest, recorded, &live)?;
    if manifest.public_execute() == PublicExecute::Revoke {
        revoke_public_execute(connection, &installed).await?;
    }
    record(connection, authorized, &pending, &installed).await?;
    Ok(AppliedManagedObjects {
        digest: manifest.digest(),
        revision: manifest.revision(),
        created_or_replaced: pending.len(),
        unchanged: manifest.objects().len() - pending.len(),
        retired: retired.triggers + retired.routines,
    })
}

async fn execute_changes<'m>(
    connection: &mut PgConnection,
    settings: &RenderSettings,
    authorized: &release::AuthorizedRelease<'m>,
    rows: &[catalog::LedgerRow],
    recorded: &HashMap<&str, &catalog::LedgerRow>,
    reserved: Option<late::Upgrade<'_>>,
) -> Result<(Vec<&'m ManagedObject>, Retired), ManagedApplyError> {
    let manifest = authorized.manifest();
    if manifest.retirements().is_empty() {
        abandoned::refuse(connection, manifest, rows).await?;
    }
    let late_holders = reserved.as_ref().map(|plan| plan.live);
    // The late path plans from the read it checked against its snapshot.
    let (live, hashes) = match &reserved {
        Some(upgrade) => (upgrade.live.clone(), upgrade.hashes.clone()),
        None => {
            let live = catalog::resolve_live(connection, manifest).await?;
            let hashes = catalog::render_hashes(connection, live_kinds(&live)).await?;
            (live, hashes)
        }
    };
    let mut pending = pending_entries(manifest, recorded, &live, &hashes);
    let mut early = std::collections::HashSet::new();
    let locks = if let Some(upgrade) = reserved {
        early = upgrade.created;
        pending.retain(|entry| !early.contains(entry.identity()));
        require_covered(connection, &upgrade.locks, &pending, &live).await?;
        upgrade.locks
    } else {
        lock_trigger_tables(
            connection,
            manifest,
            &live,
            &pending,
            drops::Phase::Immediate,
        )
        .await?
    };
    let retiring = match late_holders {
        Some(checked) => Some(late::retired_trees(connection, manifest, checked).await?),
        None => None,
    };
    let retired = retire(connection, manifest, &live).await?;
    if !manifest.retirements().is_empty() {
        // Check after retirements drop matching objects/clones and before
        // create() can install new parent triggers whose partition clones
        // would collide with a migration-dropped partition ledger entry.
        abandoned::refuse(connection, manifest, rows).await?;
    }
    // Dropping a partitioned table's trigger also drops its clones on the
    // partitions, and a clone can hold a declared identity, so the pending
    // set is decided again from a catalog read after any trigger retirement.
    // An object another session replaced since the first read has a new oid
    // and so counts as changed; `require_covered` refuses work that needs a
    // lock the set does not hold.
    let (live, pending) = if retired.triggers > 0 {
        let live = match &retiring {
            // The late plan stays bound to its checked read: only the retired
            // triggers and their clones leave it.
            Some(dropped) => {
                let triggers = trigger_identities(manifest);
                live.into_iter()
                    .filter(|(id, entry)| {
                        !(dropped.contains(&entry.oid) && triggers.contains(id.as_str()))
                    })
                    .collect()
            }
            None => catalog::resolve_live(connection, manifest).await?,
        };
        let mut pending = pending_entries(manifest, recorded, &live, &hashes);
        pending.retain(|entry| !early.contains(entry.identity()));
        require_covered(connection, &locks, &pending, &live).await?;
        (live, pending)
    } else {
        (live, pending)
    };

    install(connection, settings, &pending, &live, late_holders).await?;
    Ok((pending, retired))
}

async fn install(
    connection: &mut PgConnection,
    settings: &RenderSettings,
    pending: &[&ManagedObject],
    live: &HashMap<String, LiveObject>,
    late_holders: Option<&HashMap<String, LiveObject>>,
) -> Result<(), ManagedApplyError> {
    // A renamed constraint can still occupy the new trigger’s constraint name.
    // Decide drops under the table locks and finish them before creating:
    // routine validation and `CREATE OR REPLACE TRIGGER` take weaker table
    // locks, and an `ACCESS EXCLUSIVE` drop after them would upgrade a held
    // lock, which a concurrent reader turning writer can deadlock with.
    for object in pending {
        let holder = live.get(object.identity()).and_then(|live| live.kind);
        drop_holder(connection, object, holder).await?;
    }
    for trigger_phase in [false, true] {
        for object in pending
            .iter()
            .filter(|object| object.kind().is_trigger() == trigger_phase)
        {
            if let Some(entry) = late_holders.and_then(|live| {
                live.get(object.identity())
                    .filter(|_| object.kind().is_routine())
            }) {
                late::replace(connection, settings, object, entry.oid).await?;
            } else {
                create(connection, settings, object).await?;
            }
        }
    }
    Ok(())
}

pub(super) async fn installed_objects<'m>(
    connection: &mut PgConnection,
    manifest: &'m ManagedObjectManifest,
) -> Result<Vec<(&'m ManagedObject, i64, [u8; 32])>, ManagedApplyError> {
    installed_objects_with_live(connection, manifest, Stage::Installed)
        .await
        .map(|(installed, _)| installed)
}

async fn installed_objects_with_live<'m>(
    connection: &mut PgConnection,
    manifest: &'m ManagedObjectManifest,
    stage: Stage,
) -> Result<
    (
        Vec<(&'m ManagedObject, i64, [u8; 32])>,
        HashMap<String, LiveObject>,
    ),
    ManagedApplyError,
> {
    let live = catalog::resolve_live(connection, manifest).await?;
    let hashes = catalog::render_hashes(connection, live_kinds(&live)).await?;
    let installed = manifest
        .objects()
        .iter()
        .filter(|object| stage == Stage::Installed || object.kind().is_routine())
        .map(|object| {
            live.get(object.identity())
                .filter(|live| live.kind == Some(object.kind()))
                .and_then(|live| hashes.get(&live.oid).map(|hash| (object, live.oid, *hash)))
                .ok_or_else(|| ManagedApplyError::IdentityMismatch {
                    identity: object.identity().to_owned(),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((installed, live))
}

fn pending_entries<'m>(
    manifest: &'m ManagedObjectManifest,
    recorded: &HashMap<&str, &catalog::LedgerRow>,
    live: &HashMap<String, LiveObject>,
    hashes: &HashMap<i64, [u8; 32]>,
) -> Vec<&'m ManagedObject> {
    manifest
        .objects()
        .iter()
        .filter(|object| {
            let installed = recorded.get(object.identity()).is_some_and(|row| {
                row.kind == object.kind().as_str()
                    && row.source_checksum == object.checksum()
                    && live.get(object.identity()).is_some_and(|live| {
                        live.kind == Some(object.kind())
                            && hashes
                                .get(&live.oid)
                                .is_some_and(|hash| row.rendered_checksum == hash)
                    })
            });
            !installed
        })
        .collect()
}

fn trigger_identities(manifest: &ManagedObjectManifest) -> std::collections::HashSet<&str> {
    manifest
        .objects()
        .iter()
        .map(|object| (object.identity(), object.structural_identity()))
        .chain(
            manifest
                .retirements()
                .iter()
                .map(|item| (item.identity(), item.structural_identity())),
        )
        .filter(|(_, structure)| matches!(structure, Identity::Trigger { .. }))
        .map(|(id, _)| id)
        .collect()
}

pub(super) fn live_kinds(
    live: &HashMap<String, LiveObject>,
) -> impl Iterator<Item = (i64, ManagedObjectKind)> + '_ {
    live.values()
        .filter_map(|object| object.kind.map(|kind| (object.oid, kind)))
}

async fn lock_ledger(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
) -> Result<(Vec<catalog::LedgerRow>, release::LedgerOrigin), ManagedApplyError> {
    let ledger = manifest.ledger();
    let existing = catalog::named_relation(connection, ledger)
        .await
        .map_err(statement)?;
    let origin = if existing.is_none() {
        release::LedgerOrigin::Created
    } else {
        release::LedgerOrigin::Existing
    };
    match existing {
        None => execute(connection, AssertSqlSafe(create_ledger_sql(ledger)))
            .await
            .map_err(statement)?,
        Some((_, kind)) if kind != "r" => return Err(ManagedApplyError::LedgerShape),
        Some(_) => {}
    }
    // ACCESS EXCLUSIVE conflicts with the verifier's pre-snapshot ACCESS SHARE,
    // so no verification snapshot can interleave with this transaction.
    execute(
        connection,
        AssertSqlSafe(format!(
            "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
            ledger.quoted()
        )),
    )
    .await
    .map_err(statement)?;
    let Some((oid, _)) = catalog::named_relation(connection, ledger)
        .await
        .map_err(statement)?
    else {
        return Err(ManagedApplyError::LedgerShape);
    };
    match catalog::inspect_ledger_shape(connection, oid)
        .await
        .map_err(statement)?
    {
        LedgerShape::Exact => {}
        LedgerShape::Legacy => release::upgrade_legacy(connection, manifest).await?,
        _ => return Err(ManagedApplyError::LedgerShape),
    }
    Ok((catalog::load_ledger_rows(connection, ledger).await?, origin))
}

async fn create(
    connection: &mut PgConnection,
    settings: &RenderSettings,
    object: &ManagedObject,
) -> Result<(), ManagedApplyError> {
    settings.restore(connection).await.map_err(statement)?;
    execute(connection, AssertSqlSafe(object.source()))
        .await
        .map_err(statement)?;
    settings.reapply(connection).await.map_err(statement)?;
    let written = match object.structural_identity() {
        Identity::Routine(signature) => {
            catalog::resolve_routines(
                connection,
                &[(signature.schema(), signature.name())],
                Touched::Report,
            )
            .await?
        }
        Identity::Trigger { table, name } => {
            catalog::resolve_triggers(
                connection,
                &[(table.schema(), table.name(), name.as_str())],
                Touched::Report,
            )
            .await?
        }
    };
    let exact = written
        .get(object.identity())
        .is_some_and(|live| live.touched && live.kind == Some(object.kind()));
    if exact {
        Ok(())
    } else {
        Err(ManagedApplyError::IdentityMismatch {
            identity: object.identity().to_owned(),
        })
    }
}

// Re-check after REVOKE: revoking a privilege granted by another role
// succeeds in PostgreSQL with only a warning.
async fn revoke_public_execute(
    connection: &mut PgConnection,
    installed: &[(&ManagedObject, i64, [u8; 32])],
) -> Result<(), ManagedApplyError> {
    let routines = installed
        .iter()
        .filter(|(object, _, _)| object.kind().is_routine())
        .map(|(_, oid, _)| *oid)
        .collect::<Vec<_>>();
    let holders = catalog::public_execute_holders(connection, &routines)
        .await
        .map_err(statement)?;
    for (object, _, _) in installed.iter().filter(|(_, oid, _)| holders.contains(oid)) {
        let Identity::Routine(signature) = object.structural_identity() else {
            continue;
        };
        let sql = format!(
            "REVOKE EXECUTE ON {} {} FROM PUBLIC",
            object.kind().sql_keyword(),
            signature.quoted()
        );
        execute(connection, AssertSqlSafe(sql))
            .await
            .map_err(statement)?;
    }
    let retained = catalog::public_execute_holders(connection, &routines)
        .await
        .map_err(statement)?;
    match installed.iter().find(|(_, oid, _)| retained.contains(oid)) {
        Some((object, _, _)) => Err(ManagedApplyError::PublicExecuteRetained {
            identity: object.identity().to_owned(),
        }),
        None => Ok(()),
    }
}

async fn record(
    connection: &mut PgConnection,
    authorized: release::AuthorizedRelease<'_>,
    pending: &[&ManagedObject],
    installed: &[(&ManagedObject, i64, [u8; 32])],
) -> Result<(), ManagedApplyError> {
    let manifest = authorized.manifest();
    let ledger = manifest.ledger().quoted();
    let declared = manifest
        .objects()
        .iter()
        .map(|object| object.identity())
        .chain([SET_ROW])
        .collect::<Vec<_>>();
    sqlx::query(AssertSqlSafe(format!(
        "DELETE FROM ONLY {ledger} WHERE identity <> ALL($1::text[])"
    )))
    .persistent(false)
    .bind(declared)
    .execute(&mut *connection)
    .await
    .map_err(statement)?;

    let rendered = installed
        .iter()
        .map(|(object, _, hash)| (object.identity(), hash))
        .collect::<HashMap<_, _>>();
    let mut identities = Vec::with_capacity(pending.len() + 1);
    let mut kinds = Vec::with_capacity(pending.len() + 1);
    let mut sources = Vec::with_capacity(pending.len() + 1);
    let mut hashes = Vec::with_capacity(pending.len() + 1);
    for object in pending {
        identities.push(object.identity());
        kinds.push(object.kind().as_str());
        sources.push(object.checksum().to_vec());
        hashes.push(rendered[object.identity()].to_vec());
    }
    identities.push(SET_ROW);
    kinds.push(SET_ROW);
    sources.push(manifest.digest().as_bytes().to_vec());
    hashes.push(
        catalog::rendered_set_digest(
            installed
                .iter()
                .map(|(object, _, hash)| (object.identity(), hash.as_slice())),
        )
        .to_vec(),
    );
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO {ledger} AS ledger
             (identity, kind, source_checksum, rendered_checksum, applied_at, release_revision)
         SELECT row.identity, row.kind, row.source_checksum, row.rendered_checksum,
                pg_catalog.now(), CASE WHEN row.identity = 'manifest' THEN $5::bigint ELSE 0 END
         FROM unnest($1::text[], $2::text[], $3::bytea[], $4::bytea[])
              AS row(identity, kind, source_checksum, rendered_checksum)
         ON CONFLICT (identity) DO UPDATE SET
             kind = EXCLUDED.kind,
             source_checksum = EXCLUDED.source_checksum,
             rendered_checksum = EXCLUDED.rendered_checksum,
             applied_at = EXCLUDED.applied_at,
             release_revision = EXCLUDED.release_revision"
    )))
    .persistent(false)
    .bind(identities)
    .bind(kinds)
    .bind(sources)
    .bind(hashes)
    .bind(manifest.revision().get())
    .execute(connection)
    .await
    .map(|_| ())
    .map_err(statement)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConnectionDisposition {
    ReturnToPool,
    Close,
}
