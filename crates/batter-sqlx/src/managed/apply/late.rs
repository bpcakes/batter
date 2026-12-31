use super::*;
use crate::{
    PgScopedSql,
    managed::{
        ManagedApplyWithError,
        application::{State, protected_work},
    },
};
use std::{collections::HashSet, time::Duration};

/// Run grants after routine setup but before trigger DDL in the same managed transaction.
/// Defer selected existing routine replacements too. Bound the entire call by one deadline.
/// Only use with replayable no-tx migrations. Reconcile interrupted or unconfirmed commits.
///
/// # Errors
/// Use trusted grants without strong table locks, transaction control or managed DDL.
/// Early routines must compile against the old deferred bodies. Conflicts can abort apply.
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
    let (live, pending, reserved) = reserve(connection, manifest, &recorded).await?;
    // Check every trigger on affected trees. Unchanged declarations still
    // have identity and definition checks, without policing unrelated DDL.
    let targets = drops::trigger_requests(manifest, &live, &pending);
    let before = inventory(connection, manifest, &targets).await?;
    let retired = retire_independent(connection, manifest, &live).await?;
    let created = setup(
        connection,
        &settings,
        manifest,
        &live,
        &pending,
        defer_replacement,
    )
    .await?;
    let planned = catalog::resolve_live(connection, manifest)
        .await
        .map_err(ManagedApplyError::from)?;
    // Routine setup can wait behind concurrent DDL. It must not turn
    // an absent retirement into a blocking DROP outside the reserved set.
    if manifest.retirements().iter().any(|entry| {
        entry.kind().is_trigger() && live.get(entry.identity()) != planned.get(entry.identity())
    }) {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    settings.restore(connection).await.map_err(statement)?;
    let protected = protected_work(connection, manifest, grants, Stage::PendingTriggers).await?;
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
    if inventory(connection, manifest, &targets).await? != before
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

async fn retire_independent(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    live: &HashMap<String, LiveObject>,
) -> Result<Retired, ManagedApplyError> {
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
        .collect();
    retire(connection, manifest, &independent).await
}

type Trigger = (i64, i64, Vec<u8>, bool);

async fn verify_wiring<E>(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    targets: &drops::Requests<'_>,
    before: &Inventory,
    planned: &HashMap<String, LiveObject>,
    changed: &[&ManagedObject],
) -> Result<Inventory, ManagedApplyWithError<E>> {
    let wired = inventory(connection, manifest, targets).await?;
    execute(connection, "SET CONSTRAINTS ALL IMMEDIATE")
        .await
        .map_err(statement)?;
    if wired.relations != before.relations
        || wired != inventory(connection, manifest, targets).await?
    {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    let installed = catalog::resolve_live(connection, manifest)
        .await
        .map_err(ManagedApplyError::from)?;
    let mut removed = manifest
        .retirements()
        .iter()
        .filter(|item| item.kind().is_trigger())
        .filter_map(|item| {
            planned
                .get(item.identity())
                .filter(|live| live.kind == Some(item.kind()))
        })
        .map(|live| live.oid)
        .collect::<HashSet<_>>();
    let mut added = HashSet::new();
    for object in changed.iter().filter(|item| item.kind().is_trigger()) {
        if let Some(old) = planned.get(object.identity()) {
            removed.insert(old.oid);
        }
        if let Some(new) = installed.get(object.identity()) {
            if wired
                .triggers
                .iter()
                .any(|entry| entry.0 == new.oid && entry.1 != 0)
            {
                return Err(ManagedApplyWithError::ManagedStateChanged);
            }
            added.insert(new.oid);
        }
    }
    // A partition may have lost the behavior of an unchanged managed root
    // before this transaction. Snapshot equality cannot certify its clones.
    let managed = manifest
        .objects()
        .iter()
        .filter(|object| object.kind().is_trigger())
        .filter_map(|object| installed.get(object.identity()).map(|entry| entry.oid))
        .collect();
    let unmanaged = outside_changes(&wired.triggers, managed);
    let untouched = outside_changes(&before.triggers, removed);
    if untouched != outside_changes(&wired.triggers, added)
        || wired.triggers.iter().any(|entry| {
            !entry.3 && (!untouched.contains_key(&entry.0) || !unmanaged.contains_key(&entry.0))
        })
    {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    Ok(wired)
}

fn outside_changes(entries: &[Trigger], mut changed: HashSet<i64>) -> HashMap<i64, &Trigger> {
    // A partition clone can itself be the parent of another clone.
    loop {
        let n = changed.len();
        for (oid, parent, ..) in entries {
            if changed.contains(parent) {
                changed.insert(*oid);
            }
        }
        if n == changed.len() {
            break;
        }
    }
    entries
        .iter()
        .filter(|entry| !changed.contains(&entry.0))
        .map(|entry| (entry.0, entry))
        .collect()
}

async fn triggers(
    connection: &mut PgConnection,
    tables: &[String],
) -> Result<Vec<Trigger>, ManagedApplyError> {
    if tables.is_empty() {
        return Ok(Vec::new());
    }
    // Include partition copies and triggers outside the manifest. The rendered
    // statement alone omits enabled state and does not pin the function OID.
    let entries = sqlx::query_as(
        "SELECT t.oid::bigint, t.tgparentid::bigint, pg_catalog.sha256(pg_catalog.convert_to(
            pg_catalog.jsonb_build_array(t.tgrelid, t.tgparentid, t.tgfoid, t.tgargs,
                t.tgenabled, pg_catalog.pg_get_triggerdef(t.oid))::text,'UTF8')),
            t.tgenabled = 'O' AND (t.tgparentid=0 OR EXISTS (
                SELECT FROM pg_catalog.pg_trigger p WHERE p.oid=t.tgparentid
                AND (p.tgfoid,p.tgargs,p.tgenabled,p.tgtype)=(t.tgfoid,t.tgargs,t.tgenabled,t.tgtype)))
         FROM pg_catalog.pg_trigger t
         WHERE t.tgrelid IN (SELECT name::regclass FROM unnest($1::text[]) name)
         ORDER BY t.oid LIMIT $2",
    )
    .bind(tables)
    .bind((crate::managed::MAX_MANAGED_OBJECTS + 1) as i64)
    .fetch_all(connection)
    .await
    .map_err(statement)?;
    if entries.len() > crate::managed::MAX_MANAGED_OBJECTS {
        return Err(ManagedApplyError::Capacity);
    }
    Ok(entries)
}

pub(super) struct Upgrade<'a> {
    pub(super) locks: drops::LockSet,
    pub(super) live: &'a HashMap<String, LiveObject>,
    pub(super) created: HashSet<&'a str>,
}

impl Upgrade<'_> {
    pub(super) fn validate(
        &self,
        manifest: &ManagedObjectManifest,
        live: &HashMap<String, LiveObject>,
    ) -> Result<(), ManagedApplyError> {
        let identities = manifest
            .objects()
            .iter()
            .map(ManagedObject::identity)
            .chain(
                manifest
                    .retirements()
                    .iter()
                    .map(super::super::Retirement::identity),
            );
        for id in identities {
            if live.get(id) != self.live.get(id) {
                return Err(ManagedApplyError::IdentityMismatch {
                    identity: id.to_owned(),
                });
            }
        }
        Ok(())
    }
}

async fn setup<'m>(
    connection: &mut PgConnection,
    settings: &RenderSettings,
    manifest: &ManagedObjectManifest,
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
    if manifest.public_execute() == PublicExecute::Revoke {
        let (routines, _) =
            installed_objects_with_live(connection, manifest, Stage::PendingTriggers).await?;
        revoke_public_execute(connection, &routines).await?;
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
    Ok((live, pending, planned))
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

#[derive(PartialEq, Eq)]
struct Inventory {
    relations: Vec<(String, i64)>,
    triggers: Vec<Trigger>,
}

async fn inventory(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    targets: &drops::Requests<'_>,
) -> Result<Inventory, ManagedApplyError> {
    let mut tables = catalog::lockable_tables_in_lock_order(connection, targets)
        .await
        .map_err(statement)?
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    tables.push(manifest.ledger().quoted().to_owned());
    let relations = sqlx::query_as(
        "SELECT name, name::regclass::oid::bigint FROM unnest($1::text[]) name ORDER BY 1",
    )
    .bind(&tables)
    .fetch_all(&mut *connection)
    .await
    .map_err(statement)?;
    Ok(Inventory {
        relations,
        triggers: triggers(connection, &tables).await?,
    })
}

async fn certify<E>(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    targets: &drops::Requests<'_>,
    wired: &Inventory,
) -> Result<(), ManagedApplyWithError<E>> {
    use crate::verification::managed_objects::{compare_catalog, compare_rows};
    let rows = catalog::load_ledger_rows(connection, manifest.ledger())
        .await
        .map_err(ManagedApplyError::from)?;
    let live = catalog::resolve_live(connection, manifest)
        .await
        .map_err(ManagedApplyError::from)?;
    let hashes = catalog::render_hashes(connection, live_kinds(&live))
        .await
        .map_err(ManagedApplyError::from)?;
    let mut findings = Vec::new();
    compare_rows(manifest, &rows, &mut findings);
    compare_catalog(manifest, &rows, &live, &hashes, &mut findings);
    if !findings.is_empty() || inventory(connection, manifest, targets).await? != *wired {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    Ok(())
}

async fn upgrade<E>(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    live: &HashMap<String, LiveObject>,
    pending: &[&ManagedObject],
    reserved: drops::LockSet,
    retry_interval: Duration,
) -> Result<drops::LockSet, ManagedApplyWithError<E>> {
    // A lock taken by the callback would survive the retry savepoint.
    let strong: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM pg_catalog.pg_locks WHERE pid=pg_backend_pid()
         AND granted AND mode IN ('ShareLock','ShareRowExclusiveLock','ExclusiveLock','AccessExclusiveLock')
         AND relation IN (SELECT name::regclass FROM unnest($1::text[]) name))",
    )
    .bind(reserved.0.keys().collect::<Vec<_>>())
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
