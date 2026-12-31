use super::*;

type Trigger = (i64, i64, Vec<u8>);

pub(super) async fn verify_wiring<E>(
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
            added.insert(new.oid);
        }
    }
    let untouched = outside_changes(&before.triggers, removed.clone());
    if untouched != outside_changes(&wired.triggers, added.clone())
        || !written_clones_hold(connection, &added, &removed).await?
    {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    Ok(wired)
}

// Only what this apply wrote is certified here: a declared trigger must not have
// become a clone of a parent's replacement, on any partition, foreign ones
// included; every clone of a changed root, at any depth and on any table, must
// fire like its parent; and no clone may remain under a retired or replaced
// root that is gone. Clones of unchanged roots are left to managed
// verification, as on the normal path.
async fn written_clones_hold(
    connection: &mut PgConnection,
    added: &HashSet<i64>,
    removed: &HashSet<i64>,
) -> Result<bool, ManagedApplyError> {
    sqlx::query_scalar(
        "WITH RECURSIVE tree(oid) AS (
             SELECT t.oid FROM pg_catalog.pg_trigger t
             WHERE t.oid = ANY($1::bigint[]::oid[])
             UNION
             SELECT t.oid FROM pg_catalog.pg_trigger t JOIN tree ON t.tgparentid = tree.oid
         )
         SELECT NOT EXISTS (
             SELECT FROM pg_catalog.pg_trigger t
             WHERE t.oid = ANY($1::bigint[]::oid[]) AND t.tgparentid <> 0
         ) AND NOT EXISTS (
             SELECT FROM tree JOIN pg_catalog.pg_trigger t ON t.oid = tree.oid
             LEFT JOIN pg_catalog.pg_trigger p ON p.oid = t.tgparentid
             WHERE t.tgenabled <> 'O' OR (t.tgparentid <> 0 AND (p.oid IS NULL
                OR (p.tgfoid, p.tgargs, p.tgtype) <> (t.tgfoid, t.tgargs, t.tgtype)))
         ) AND NOT EXISTS (
             SELECT FROM pg_catalog.pg_trigger t
             WHERE t.tgparentid = ANY($2::bigint[]::oid[])
               AND NOT t.tgparentid = ANY($1::bigint[]::oid[])
         )",
    )
    .bind(added.iter().copied().collect::<Vec<_>>())
    .bind(removed.iter().copied().collect::<Vec<_>>())
    .fetch_one(connection)
    .await
    .map_err(statement)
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
                t.tgenabled, pg_catalog.pg_get_triggerdef(t.oid))::text,'UTF8'))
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

#[derive(PartialEq, Eq)]
pub(super) struct Inventory {
    pub(super) relations: Vec<(String, i64)>,
    pub(super) triggers: Vec<Trigger>,
}

pub(super) async fn inventory(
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
    // Trigger recursion also reaches foreign-table partitions, which no lock
    // plan lists; their triggers belong to the same trees. Legacy inheritance
    // children are not partitions and get no clones.
    let foreign: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE tree(oid) AS (
             SELECT name::regclass::oid FROM unnest($1::text[]) name
             UNION
             SELECT i.inhrelid FROM pg_catalog.pg_inherits i JOIN tree ON i.inhparent = tree.oid
             JOIN pg_catalog.pg_class parent ON parent.oid = tree.oid AND parent.relkind = 'p'
         )
         SELECT pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname)
         FROM tree JOIN pg_catalog.pg_class c ON c.oid = tree.oid
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind = 'f'",
    )
    .bind(&tables)
    .fetch_all(&mut *connection)
    .await
    .map_err(statement)?;
    tables.extend(foreign);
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

pub(super) async fn certify<E>(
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
    // Recording fires ledger triggers after the grant guard checked PUBLIC.
    if !findings.is_empty()
        || inventory(connection, manifest, targets).await? != *wired
        || !public_policy_holds(connection, manifest).await?
    {
        return Err(ManagedApplyWithError::ManagedStateChanged);
    }
    Ok(())
}
