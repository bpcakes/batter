use super::{execute, statement};
use crate::managed::catalog::{self, LiveObject, Touched};
use crate::managed::{
    Identity, ManagedApplyError, ManagedObject, ManagedObjectKind, ManagedObjectManifest,
};
use crate::verification::{Identifier, QualifiedName};
use sqlx::{AssertSqlSafe, PgConnection};
use std::collections::{BTreeMap, HashMap};

#[cfg(test)]
mod tests;

const LOCK_ROUNDS: usize = 32;

#[derive(Clone, Copy)]
pub(super) enum Phase {
    Immediate,
    Reserve,
    Plan,
    Upgrade(std::time::Duration),
}

// Lock tables/partitions individually via `LOCK TABLE ONLY ... NOWAIT` inside
// savepoint rounds (rollback & wait on single contender) to avoid partition-tree
// deadlocks, then re-read to catch concurrent partition attaches/detaches.
pub(super) async fn lock_trigger_tables(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    live: &HashMap<String, LiveObject>,
    pending: &[&ManagedObject],
    phase: Phase,
) -> Result<LockSet, ManagedApplyError> {
    let requests = trigger_requests(manifest, live, pending);
    if matches!(phase, Phase::Plan) {
        return Ok(LockSet(
            lock_targets(connection, &requests)
                .await?
                .into_iter()
                .collect(),
        ));
    }
    take_all(connection, &requests, phase).await
}

pub(super) fn trigger_requests<'m>(
    manifest: &'m ManagedObjectManifest,
    live: &HashMap<String, LiveObject>,
    pending: &[&'m ManagedObject],
) -> Requests<'m> {
    let holder = |identity: &str| live.get(identity).and_then(|live| live.kind);
    let retired = manifest
        .retirements()
        .iter()
        .filter(|retirement| {
            retirement.kind().is_trigger()
                && holder(retirement.identity()) == Some(retirement.kind())
        })
        .map(|retirement| (retirement.structural_identity(), true));
    let replaced = pending
        .iter()
        .filter(|object| object.kind().is_trigger())
        .map(|object| {
            let drops = holder(object.identity())
                .is_some_and(|holder| drops_before_create(object.kind(), holder));
            (object.structural_identity(), drops)
        });
    coalesce(
        retired
            .chain(replaced)
            .filter_map(|(identity, exclusive)| match identity {
                Identity::Trigger { table, .. } => Some((table, exclusive)),
                Identity::Routine(_) => None,
            }),
    )
}

pub(super) type Requests<'m> = BTreeMap<(&'m str, &'m str), bool>;

fn coalesce<'m>(requests: impl IntoIterator<Item = (&'m QualifiedName, bool)>) -> Requests<'m> {
    let mut coalesced = Requests::new();
    for (table, exclusive) in requests {
        *coalesced
            .entry((table.schema(), table.name()))
            .or_insert(false) |= exclusive;
    }
    coalesced
}

type Target = (String, bool);

#[derive(PartialEq, Eq)]
pub(super) struct LockSet(pub(super) HashMap<String, bool>);

impl LockSet {
    fn holds(&self, relation: &str, exclusive: LockStrength) -> bool {
        let exclusive = exclusive == LockStrength::Exclusive;
        self.0
            .get(relation)
            .is_some_and(|held_exclusive| *held_exclusive || !exclusive)
    }
}

type Coverage<'m> = (&'m str, usize, bool);

fn first_uncovered<'m>(
    locks: &LockSet,
    trees: &[Vec<String>],
    entries: &[Coverage<'m>],
) -> Option<&'m str> {
    entries
        .iter()
        .find(|(_, tree, exclusive)| {
            !trees.get(*tree).is_none_or(|members| {
                members.iter().all(|relation| {
                    locks.holds(
                        relation,
                        if *exclusive {
                            LockStrength::Exclusive
                        } else {
                            LockStrength::Shared
                        },
                    )
                })
            })
        })
        .map(|(identity, ..)| *identity)
}

// Fail fast if another session replaced a trigger onto an uncovered table or
// stronger lock mode; requesting it while holding the lock set could deadlock.
pub(super) async fn require_covered(
    connection: &mut PgConnection,
    locks: &LockSet,
    pending: &[&ManagedObject],
    live: &HashMap<String, LiveObject>,
) -> Result<(), ManagedApplyError> {
    let mut tables = Vec::new();
    let mut positions = HashMap::new();
    let mut entries = Vec::new();
    for object in pending {
        let Identity::Trigger { table, .. } = object.structural_identity() else {
            continue;
        };
        let key = (table.schema(), table.name());
        let tree = *positions.entry(key).or_insert_with(|| {
            tables.push(key);
            tables.len() - 1
        });
        let exclusive = live
            .get(object.identity())
            .and_then(|live| live.kind)
            .is_some_and(|holder| drops_before_create(object.kind(), holder));
        entries.push((object.identity(), tree, exclusive));
    }
    if entries.is_empty() {
        return Ok(());
    }
    let mut trees = vec![Vec::new(); tables.len()];
    for (ordinal, relation) in catalog::partition_tree_members(connection, &tables)
        .await
        .map_err(statement)?
    {
        let position = usize::try_from(ordinal)
            .ok()
            .and_then(|ordinal| ordinal.checked_sub(1));
        if let Some(members) = position.and_then(|position| trees.get_mut(position)) {
            members.push(relation);
        }
    }
    match first_uncovered(locks, &trees, &entries) {
        Some(identity) => Err(ManagedApplyError::IdentityMismatch {
            identity: identity.to_owned(),
        }),
        None => Ok(()),
    }
}

async fn lock_targets(
    connection: &mut PgConnection,
    requests: &Requests<'_>,
) -> Result<Vec<Target>, ManagedApplyError> {
    catalog::lockable_tables_in_lock_order(connection, requests)
        .await
        .map_err(statement)
}

fn lock_sql((relation, exclusive): &Target, phase: Phase) -> String {
    let mode = if matches!(phase, Phase::Reserve) {
        "SHARE UPDATE EXCLUSIVE"
    } else if *exclusive {
        "ACCESS EXCLUSIVE"
    } else {
        "SHARE ROW EXCLUSIVE"
    };
    format!("LOCK TABLE ONLY {relation} IN {mode} MODE")
}

enum Retry {
    Refused(Target, sqlx::Error),
    Changed(Vec<Target>),
}

// Always release the savepoint so later statements run in the top-level txn
// and match its `xmin` during identity verification.
async fn take_all(
    connection: &mut PgConnection,
    requests: &Requests<'_>,
    phase: Phase,
) -> Result<LockSet, ManagedApplyError> {
    let mut targets = lock_targets(connection, requests).await?;
    let mut busy: Option<Target> = None;
    for round in 1..=LOCK_ROUNDS {
        if targets.is_empty() {
            return Ok(LockSet(HashMap::new()));
        }
        execute(connection, "SAVEPOINT batter_managed_locks")
            .await
            .map_err(statement)?;
        let retry = match take_round(connection, &targets, busy.as_ref(), phase).await? {
            Some(refused) => refused,
            None => {
                // Holding the set, apply sees partition trees that no other
                // session can change before commit.
                let current = lock_targets(connection, requests).await?;
                if current == targets {
                    execute(connection, "RELEASE SAVEPOINT batter_managed_locks")
                        .await
                        .map_err(statement)?;
                    return Ok(LockSet(targets.into_iter().collect()));
                }
                Retry::Changed(current)
            }
        };
        for sql in [
            "ROLLBACK TO SAVEPOINT batter_managed_locks",
            "RELEASE SAVEPOINT batter_managed_locks",
        ] {
            execute(connection, sql).await.map_err(statement)?;
        }
        if let Phase::Upgrade(delay) = phase
            && round < LOCK_ROUNDS
        {
            // Release upgrades for the observer. Weak reservations persist.
            tokio::time::sleep(delay).await;
        }
        match retry {
            Retry::Refused(_, error) if round == LOCK_ROUNDS => return Err(statement(error)),
            Retry::Refused(target, _) => busy = Some(target),
            Retry::Changed(current) if current.is_empty() => return Ok(LockSet(HashMap::new())),
            Retry::Changed(current) => {
                targets = current;
                busy = None;
            }
        }
    }
    Err(ManagedApplyError::Capacity)
}

async fn take_round(
    connection: &mut PgConnection,
    targets: &[Target],
    busy: Option<&Target>,
    phase: Phase,
) -> Result<Option<Retry>, ManagedApplyError> {
    if let Some(target) = busy {
        // Only the refused target may block. Other locks from this round were released.
        match execute(connection, AssertSqlSafe(lock_sql(target, phase))).await {
            Ok(()) => {}
            // An upgrade outlasting `lock_timeout` yields to writers and retries;
            // failing here would discard the grants that already ran.
            Err(error) if matches!(phase, Phase::Upgrade(_)) && lock_not_available(&error) => {
                return Ok(Some(Retry::Refused(target.clone(), error)));
            }
            Err(error) => return Err(statement(error)),
        }
    }
    for target in targets {
        if busy == Some(target) {
            continue;
        }
        match execute(
            connection,
            AssertSqlSafe(format!("{} NOWAIT", lock_sql(target, phase))),
        )
        .await
        {
            Ok(()) => {}
            Err(error) if lock_not_available(&error) => {
                return Ok(Some(Retry::Refused(target.clone(), error)));
            }
            Err(error) => return Err(statement(error)),
        }
    }
    Ok(None)
}

fn lock_not_available(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| code == "55P03")
}

pub(super) struct Retired {
    pub(super) triggers: usize,
    pub(super) routines: usize,
}

pub(super) async fn retire(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
    live: &HashMap<String, LiveObject>,
) -> Result<Retired, ManagedApplyError> {
    let mut retired = Retired {
        triggers: 0,
        routines: 0,
    };
    for trigger_phase in [true, false] {
        // An object of another kind under the same identity (a procedure for
        // a retired function, an aggregate, or the other trigger kind) is not
        // the retired object.
        for retirement in manifest.retirements().iter().filter(|retirement| {
            retirement.kind().is_trigger() == trigger_phase
                && live
                    .get(retirement.identity())
                    .is_some_and(|live| live.kind == Some(retirement.kind()))
        }) {
            if let Identity::Trigger { table, name } = retirement.structural_identity() {
                let Some(holder) = locked_trigger(connection, table, name).await? else {
                    continue;
                };
                if holder.kind != Some(retirement.kind()) {
                    continue;
                }
                drop_trigger(
                    connection,
                    retirement.structural_identity(),
                    retirement.identity(),
                    holder,
                )
                .await?;
            } else {
                let sql = drop_statement(retirement.kind(), retirement.structural_identity());
                execute(connection, AssertSqlSafe(sql))
                    .await
                    .map_err(statement)?;
            }
            if trigger_phase {
                retired.triggers += 1;
            } else {
                retired.routines += 1;
            }
        }
    }
    Ok(retired)
}

pub(in crate::managed) fn drop_statement(kind: ManagedObjectKind, identity: &Identity) -> String {
    let target = match identity {
        Identity::Trigger { table, name } => format!("{} ON {}", name.quoted(), table.quoted()),
        Identity::Routine(signature) => signature.quoted().to_owned(),
    };
    format!("DROP {} {target}", kind.sql_keyword())
}

pub(in crate::managed) const fn drops_before_create(
    declared: ManagedObjectKind,
    holder: ManagedObjectKind,
) -> bool {
    use ManagedObjectKind::{ConstraintTrigger, Function, Procedure, Trigger};
    match (declared, holder) {
        (Function | Procedure, _) | (Trigger, Trigger) => false,
        (Trigger | ConstraintTrigger, ConstraintTrigger) | (ConstraintTrigger, Trigger) => true,
        (Trigger | ConstraintTrigger, Function | Procedure) => false,
    }
}

#[derive(Clone, Copy)]
struct Holder {
    relation: i64,
    kind: Option<ManagedObjectKind>,
}

// Lock table ACCESS EXCLUSIVE ONLY before re-reading trigger kind to avoid
// TOCTOU replacement; skip locking views/foreign tables (verified on drop).
async fn locked_trigger(
    connection: &mut PgConnection,
    table: &QualifiedName,
    name: &Identifier,
) -> Result<Option<Holder>, ManagedApplyError> {
    let Some((relation, relkind)) = catalog::named_relation(connection, table)
        .await
        .map_err(statement)?
    else {
        return Ok(None);
    };
    if relkind == "r" || relkind == "p" {
        execute(
            connection,
            AssertSqlSafe(format!(
                "LOCK TABLE ONLY {} IN ACCESS EXCLUSIVE MODE",
                table.quoted()
            )),
        )
        .await
        .map_err(statement)?;
    }
    let current = catalog::resolve_triggers(
        connection,
        &[(table.schema(), table.name(), name.as_str())],
        Touched::Ignore,
    )
    .await?;
    Ok(Some(Holder {
        relation,
        kind: current.into_values().next().and_then(|live| live.kind),
    }))
}

// Re-verify target relation after DROP TRIGGER: an unlocked view/foreign table
// could be replaced concurrently by an ordinary table with a constraint trigger.
async fn drop_trigger(
    connection: &mut PgConnection,
    identity: &Identity,
    rendered: &str,
    holder: Holder,
) -> Result<(), ManagedApplyError> {
    let (Identity::Trigger { table, .. }, Some(kind)) = (identity, holder.kind) else {
        return Ok(());
    };
    execute(connection, AssertSqlSafe(drop_statement(kind, identity)))
        .await
        .map_err(statement)?;
    let dropped_on = catalog::named_relation(connection, table)
        .await
        .map_err(statement)?;
    if dropped_on.is_some_and(|(relation, _)| relation == holder.relation) {
        Ok(())
    } else {
        Err(ManagedApplyError::IdentityMismatch {
            identity: rendered.to_owned(),
        })
    }
}

pub(super) async fn drop_holder(
    connection: &mut PgConnection,
    object: &ManagedObject,
    holder: Option<ManagedObjectKind>,
) -> Result<(), ManagedApplyError> {
    let Identity::Trigger { table, name } = object.structural_identity() else {
        return Ok(());
    };
    if !holder.is_some_and(|holder| drops_before_create(object.kind(), holder)) {
        return Ok(());
    }
    match locked_trigger(connection, table, name).await? {
        Some(current)
            if current
                .kind
                .is_some_and(|holder| drops_before_create(object.kind(), holder)) =>
        {
            drop_trigger(
                connection,
                object.structural_identity(),
                object.identity(),
                current,
            )
            .await
        }
        _ => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LockStrength {
    Exclusive,
    Shared,
}
