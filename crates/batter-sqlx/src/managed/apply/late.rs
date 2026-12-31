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
    let live = catalog::resolve_live(connection, manifest)
        .await
        .map_err(ManagedApplyError::from)?;
    let hashes = catalog::render_hashes(connection, live_kinds(&live))
        .await
        .map_err(ManagedApplyError::from)?;
    let pending = pending_entries(manifest, &recorded, &live, &hashes);
    let reserved =
        lock_trigger_tables(connection, manifest, &live, &pending, drops::Phase::Reserve).await?;
    let tables = reserved.0.keys().cloned().collect::<Vec<_>>();
    let before = triggers(connection, &tables).await?;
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
    let planned = unchanged_triggers(connection, manifest, &live, &hashes).await?;
    settings.restore(connection).await.map_err(statement)?;
    let protected = protected_work(connection, manifest, grants, Stage::PendingTriggers).await?;
    settings.reapply(connection).await.map_err(statement)?;
    execute(connection, "SET LOCAL check_function_bodies = on")
        .await
        .map_err(statement)?;

    let locks = lock_trigger_tables(
        connection,
        manifest,
        &live,
        &pending,
        drops::Phase::Upgrade(retry_interval),
    )
    .await?;
    // A new or stronger target requires a new plan. Never wait for another
    // upgrade while holding a partial set or certify callback-written drift.
    if locks != reserved
        || triggers(connection, &tables).await? != before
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
    verify_wiring(connection, manifest, &tables, &before, &planned, &changed).await?;
    Ok(finish(connection, authorized, &recorded, changed, dropped).await?)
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
    let needed = sqlx::query_scalar::<_,i64>(
        "SELECT DISTINCT tgfoid::bigint FROM pg_catalog.pg_trigger WHERE oid = ANY($1::bigint[]::oid[])")
        .bind(oids).fetch_all(&mut *connection).await.map_err(statement)?
        .into_iter().collect::<HashSet<_>>();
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
    tables: &[String],
    before: &[Trigger],
    planned: &HashMap<String, LiveObject>,
    changed: &[&ManagedObject],
) -> Result<(), ManagedApplyWithError<E>> {
    let wired = triggers(connection, tables).await?;
    execute(connection, "SET CONSTRAINTS ALL IMMEDIATE")
        .await
        .map_err(statement)?;
    if wired != triggers(connection, tables).await? {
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
            added.insert(new.oid);
        }
    }
    let untouched = outside_changes(before, removed);
    if untouched != outside_changes(&wired, added)
        || wired
            .iter()
            .any(|entry| !entry.3 && !untouched.contains_key(&entry.0))
    {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    Ok(())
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
                AND (p.tgfoid,p.tgargs,p.tgenabled)=(t.tgfoid,t.tgargs,t.tgenabled)))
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

async fn unchanged_triggers<E>(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    live: &HashMap<String, LiveObject>,
    hashes: &HashMap<i64, [u8; 32]>,
) -> Result<HashMap<String, LiveObject>, ManagedApplyWithError<E>> {
    let planned = catalog::resolve_live(connection, manifest)
        .await
        .map_err(ManagedApplyError::from)?;
    let fresh = catalog::render_hashes(
        connection,
        live_kinds(&planned).filter(|(_, kind)| kind.is_trigger()),
    )
    .await
    .map_err(ManagedApplyError::from)?;
    for (id, object) in live.iter().chain(&planned) {
        if object.kind.is_some_and(ManagedObjectKind::is_trigger)
            && (live.get(id) != planned.get(id)
                || fresh.get(&object.oid) != hashes.get(&object.oid))
        {
            return Err(ManagedApplyWithError::ManagedStateChanged);
        }
    }
    Ok(planned)
}
