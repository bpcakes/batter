use super::*;
use crate::{
    PgScopedSql,
    managed::{
        ManagedApplyWithError,
        application::{Snapshot, State, observe, protected_work, public_policy_holds, snapshot},
    },
};
use std::{collections::HashSet, time::Duration};
use wiring::{certify, inventory, verify_wiring};

mod wiring;

/// Run grants after routine setup but before trigger DDL in the same managed transaction, and
/// defer selected existing routine replacements too. The callback must only grant: rows written
/// beside it can miss both its backfill and the new triggers, and its row locks can deadlock.
///
/// # Errors
/// Strong callback locks on trigger tables, managed DDL or objects changing mid-apply abort it, as
/// do early routines failing against old deferred bodies; a callback `COMMIT` leaves it
/// unconfirmed. Bound the call by one deadline and set a session `lock_timeout` (a dropped call
/// can leave a lock queued): only bounded upgrade rounds retry refusals, after `retry_interval`;
/// other timed-out waits fail. Only use replayable no-tx migrations, and reconcile interrupted or
/// unconfirmed commits.
pub async fn migrate_and_apply_with_late_triggers_allowing_no_tx_replay<E>(
    lease: PgLease,
    migrator: &sqlx::migrate::Migrator,
    manifest: &ManagedObjectManifest,
    retry_interval: Duration,
    defer_replacement: impl Fn(&ManagedObject) -> bool,
    grants: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<(), E>,
) -> Result<AppliedManagedObjects, ManagedApplyWithError<E>> {
    Box::pin(transaction(
        lease,
        migrator,
        manifest,
        ConnectionDisposition::Close,
        NoTxMigrationPolicy::AllowDriverReplay,
        async |connection| {
            apply_late(
                connection,
                manifest,
                retry_interval,
                defer_replacement,
                grants,
            )
            .await
        },
    ))
    .await
}

async fn apply_late<E>(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    retry_interval: Duration,
    defer_replacement: impl Fn(&ManagedObject) -> bool,
    grants: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<(), E>,
) -> Result<AppliedManagedObjects, ManagedApplyWithError<E>> {
    let (settings, rows, origin) = prepare(connection, manifest).await?;
    let authorized = release::authorize(manifest, &rows, origin)?;
    let recorded = rows
        .iter()
        .map(|row| (row.identity.as_str(), row))
        .collect::<HashMap<_, _>>();
    let retiring = manifest
        .retirements()
        .iter()
        .map(|r| (r.identity(), r.kind().as_str()))
        .collect();
    abandoned::refuse_except(connection, manifest, &rows, &retiring).await?;
    let (live, hashes, pending, reserved) = reserve(connection, manifest, &recorded).await?;
    // One snapshot binds the plan. Until the trigger DDL, every identity must
    // keep it, except what this apply itself created or retired early.
    let mut expected = snapshot(manifest, &live, &hashes);
    // Check every trigger on affected trees. Unchanged declarations still
    // have identity and definition checks, without policing unrelated DDL.
    let targets = drops::trigger_requests(manifest, &live, &pending);
    let before = inventory(connection, manifest, &targets).await?;
    let (retired, gone) = retire_independent(connection, manifest, &live).await?;
    let created = setup(connection, &settings, &live, &pending, defer_replacement).await?;
    expect_setup(connection, manifest, &mut expected, gone, &created).await?;
    settings.restore(connection).await.map_err(statement)?;
    let protected = protected_work(
        connection,
        manifest,
        grants,
        Stage::PendingTriggers,
        Some(&expected),
    )
    .await?;
    settings.reapply(connection).await.map_err(statement)?;
    execute(connection, "SET LOCAL check_function_bodies = on")
        .await
        .map_err(statement)?;

    let locks = upgrade(
        connection,
        manifest,
        &live,
        &pending,
        reserved,
        retry_interval,
    )
    .await?;
    let (planned, hashes, observed) = observe(connection, manifest).await?;
    if observed != expected
        || inventory(connection, manifest, &targets).await? != before
        || State::read(connection, manifest, Stage::PendingTriggers).await? != protected
    {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    let early = created.iter().map(|o| o.identity()).collect::<HashSet<_>>();
    let (mut changed, mut dropped) = execute_changes(
        connection,
        &settings,
        &authorized,
        &rows,
        &recorded,
        Some(Upgrade {
            locks,
            live: &planned,
            hashes,
            created: early,
        }),
    )
    .await?;
    changed.extend(created);
    dropped.routines += retired.routines;
    let wired = verify_wiring(connection, manifest, &targets, &before, &planned, &changed).await?;
    let result = finish(connection, authorized, &recorded, changed, dropped).await?;
    certify(connection, manifest, &targets, &wired).await?;
    Ok(result)
}

// Only this apply's own early creations and retirements may differ from the
// snapshot; PUBLIC is revoked once routine setup has been checked.
async fn expect_setup<E>(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    expected: &mut Snapshot,
    gone: Vec<String>,
    created: &[&ManagedObject],
) -> Result<(), ManagedApplyWithError<E>> {
    let (_, _, observed) = observe(connection, manifest).await?;
    for id in gone {
        expected.insert(id, None);
    }
    for object in created {
        let id = object.identity();
        expected.insert(id.to_owned(), observed.get(id).cloned().flatten());
    }
    if observed != *expected {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    if manifest.public_execute() == PublicExecute::Revoke {
        let (routines, _) =
            installed_objects_with_live(connection, manifest, Stage::PendingTriggers).await?;
        revoke_public_execute(connection, &routines).await?;
    }
    Ok(())
}

async fn retire_independent(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    live: &HashMap<String, LiveObject>,
) -> Result<(Retired, Vec<String>), ManagedApplyError> {
    let oids = manifest
        .retirements()
        .iter()
        .filter(|item| item.kind().is_trigger())
        .filter_map(|item| {
            live.get(item.identity())
                .filter(|entry| entry.kind == Some(item.kind()))
        })
        .map(|entry| entry.oid)
        .collect::<Vec<_>>();
    // A WHEN expression may call a SQL predicate whose parsed body in
    // turn depends on a retired helper. UNION terminates dependency cycles.
    let needed = sqlx::query_scalar::<_, i64>(
        "WITH RECURSIVE needed(classid, objid) AS (
             SELECT 'pg_catalog.pg_trigger'::regclass::oid, unnest($1::bigint[]::oid[])
             UNION
             SELECT d.refclassid, d.refobjid FROM pg_catalog.pg_depend d
             JOIN needed n ON d.classid=n.classid AND d.objid=n.objid
         )
         SELECT objid::bigint FROM needed WHERE classid='pg_catalog.pg_proc'::regclass",
    )
    .bind(oids)
    .fetch_all(&mut *connection)
    .await
    .map_err(statement)?
    .into_iter()
    .collect::<HashSet<_>>();
    let independent = live
        .iter()
        .filter(|(_, entry)| {
            entry.kind.is_some_and(ManagedObjectKind::is_routine) && !needed.contains(&entry.oid)
        })
        .map(|(key, value)| (key.clone(), *value))
        .collect::<HashMap<_, _>>();
    let gone = manifest
        .retirements()
        .iter()
        .filter(|item| {
            independent
                .get(item.identity())
                .is_some_and(|entry| entry.kind == Some(item.kind()))
        })
        .map(|item| item.identity().to_owned())
        .collect();
    Ok((retire(connection, manifest, &independent).await?, gone))
}

// Retired triggers and every clone below them, which their DROP removes.
pub(super) async fn retired_trees(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    checked: &HashMap<String, LiveObject>,
) -> Result<HashSet<i64>, ManagedApplyError> {
    let roots = manifest
        .retirements()
        .iter()
        .filter(|item| item.kind().is_trigger())
        .filter_map(|item| {
            checked
                .get(item.identity())
                .filter(|entry| entry.kind == Some(item.kind()))
        })
        .map(|entry| entry.oid)
        .collect::<Vec<_>>();
    let tree = sqlx::query_scalar::<_, i64>(
        "WITH RECURSIVE tree(oid) AS (
             SELECT t.oid FROM pg_catalog.pg_trigger t WHERE t.oid = ANY($1::bigint[]::oid[])
             UNION
             SELECT t.oid FROM pg_catalog.pg_trigger t JOIN tree ON t.tgparentid = tree.oid
         )
         SELECT oid::bigint FROM tree",
    )
    .bind(roots)
    .fetch_all(connection)
    .await
    .map_err(statement)?;
    Ok(tree.into_iter().collect())
}

pub(super) struct Upgrade<'a> {
    pub(super) locks: drops::LockSet,
    pub(super) live: &'a HashMap<String, LiveObject>,
    pub(super) hashes: HashMap<i64, [u8; 32]>,
    pub(super) created: HashSet<&'a str>,
}

async fn setup<'m>(
    connection: &mut PgConnection,
    settings: &RenderSettings,
    live: &HashMap<String, LiveObject>,
    pending: &[&'m ManagedObject],
    defer_replacement: impl Fn(&ManagedObject) -> bool,
) -> Result<Vec<&'m ManagedObject>, ManagedApplyError> {
    // A new routine must exist for ownership and GRANT. Replacing an existing
    // body later preserves the ACL installed by the callback.
    let mut created = Vec::new();
    for object in pending.iter().copied().filter(|o| o.kind().is_routine()) {
        if live
            .get(object.identity())
            .is_some_and(|entry| entry.kind == Some(object.kind()))
            && defer_replacement(object)
        {
            continue;
        }
        create(connection, settings, object).await?;
        created.push(object);
    }
    Ok(created)
}

async fn reserve<'m, E>(
    connection: &mut PgConnection,
    manifest: &'m ManagedObjectManifest,
    recorded: &HashMap<&str, &catalog::LedgerRow>,
) -> Result<
    (
        HashMap<String, LiveObject>,
        HashMap<i64, [u8; 32]>,
        Vec<&'m ManagedObject>,
        drops::LockSet,
    ),
    ManagedApplyWithError<E>,
> {
    let live = catalog::resolve_live(connection, manifest)
        .await
        .map_err(ManagedApplyError::from)?;
    let hashes = catalog::render_hashes(connection, live_kinds(&live))
        .await
        .map_err(ManagedApplyError::from)?;
    let pending = pending_entries(manifest, recorded, &live, &hashes);
    let reserved =
        lock_trigger_tables(connection, manifest, &live, &pending, drops::Phase::Reserve).await?;
    // A reservation may have waited behind DDL. Plan against what it left,
    // never against a routine or trigger that disappeared during the wait.
    let live = catalog::resolve_live(connection, manifest)
        .await
        .map_err(ManagedApplyError::from)?;
    let hashes = catalog::render_hashes(connection, live_kinds(&live))
        .await
        .map_err(ManagedApplyError::from)?;
    let pending = pending_entries(manifest, recorded, &live, &hashes);
    let planned =
        lock_trigger_tables(connection, manifest, &live, &pending, drops::Phase::Plan).await?;
    if planned
        .0
        .keys()
        .any(|table| !reserved.0.contains_key(table))
    {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    Ok((live, hashes, pending, planned))
}

// REVOKE can update xmin in this same transaction. The exact catalog tuple
// must also change across a deferred CREATE OR REPLACE statement.
pub(super) async fn replace(
    connection: &mut PgConnection,
    settings: &RenderSettings,
    object: &ManagedObject,
    oid: i64,
) -> Result<(), ManagedApplyError> {
    let prior = routine_tuple(connection, oid).await?;
    create(connection, settings, object).await?;
    if prior == routine_tuple(connection, oid).await? {
        return Err(ManagedApplyError::IdentityMismatch {
            identity: object.identity().to_owned(),
        });
    }
    Ok(())
}

async fn routine_tuple(
    connection: &mut PgConnection,
    oid: i64,
) -> Result<String, ManagedApplyError> {
    sqlx::query_scalar("SELECT ctid::text FROM pg_catalog.pg_proc WHERE oid=$1::bigint::oid")
        .bind(oid)
        .fetch_one(connection)
        .await
        .map_err(statement)
}

async fn upgrade<E>(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    live: &HashMap<String, LiveObject>,
    pending: &[&ManagedObject],
    reserved: drops::LockSet,
    retry_interval: Duration,
) -> Result<drops::LockSet, ManagedApplyWithError<E>> {
    // A lock taken by the callback would survive the retry savepoint. The
    // ledger's ACCESS EXCLUSIVE is apply's own, taken before the callback.
    let strong: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM pg_catalog.pg_locks WHERE pid=pg_backend_pid()
         AND granted AND mode IN ('ShareLock','ShareRowExclusiveLock','ExclusiveLock','AccessExclusiveLock')
         AND relation IN (SELECT name::regclass FROM unnest($1::text[]) name)
         AND relation <> $2::regclass)",
    )
    .bind(reserved.0.keys().collect::<Vec<_>>())
    .bind(manifest.ledger().quoted())
    .fetch_one(&mut *connection)
    .await
    .map_err(statement)?;
    if strong {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    let locks = lock_trigger_tables(
        connection,
        manifest,
        live,
        pending,
        drops::Phase::Upgrade(retry_interval),
    )
    .await?;
    if locks != reserved {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    Ok(locks)
}
