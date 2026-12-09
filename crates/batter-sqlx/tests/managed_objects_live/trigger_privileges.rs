use super::constraint_triggers::{DEFERRED, check_function, check_log};
use super::trigger_drops::with_sqlstate;
use super::trigger_lock_order::{parted_check_objects, partitions};
use super::{Fixture, Role, catalog_state, sqlstate};
use crate::support::{Result, require};
use batter_sqlx::managed::{
    AppliedManagedObjects, ManagedApplyError, ManagedObject, ManagedObjectManifest, PublicExecute,
};
use batter_sqlx::verification::{Identifier, QualifiedName};

fn lock_denied(outcome: &std::result::Result<AppliedManagedObjects, ManagedApplyError>) -> bool {
    matches!(outcome, Err(error @ ManagedApplyError::Statement(_))
        if sqlstate(error).as_deref() == Some("42501"))
}

fn delegated_objects(fixture: &Fixture, trigger: ObjectKind) -> Result<ManagedObjectManifest> {
    let trigger = trigger == ObjectKind::Trigger;
    let schema = fixture.schema();
    let mut objects = vec![check_function(schema, "v1")?];
    if trigger {
        objects.push(ManagedObject::trigger(
            QualifiedName::new(schema, "delegated")?,
            Identifier::new("delegated_audit")?,
            format!(
                "CREATE OR REPLACE TRIGGER delegated_audit AFTER INSERT ON {schema}.delegated
                 FOR EACH ROW EXECUTE FUNCTION {schema}.check_record();"
            ),
        )?);
    }
    Ok(fixture
        .objects_with(PublicExecute::Revoke, objects, [])?
        .manifest)
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_locks_need_a_lock_privilege_on_a_delegated_table() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        let (migrator, delegate) = (fixture.migrator().to_owned(), fixture.delegate().to_owned());
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(format!(
            "CREATE TABLE {schema}.delegated (id bigint NOT NULL)"
        ));
        let applying = fixture.pool(Role::Migrator).await?;
        let observer = fixture.pool(Role::Migrator).await?;
        let (base, declared) = (
            delegated_objects(fixture, ObjectKind::Routine)?,
            delegated_objects(fixture, ObjectKind::Trigger)?,
        );
        let _ = fixture
            .apply(&applying, &base)
            .await
            .map_err(with_sqlstate)?;
        fixture
            .admin(&format!(
                "ALTER TABLE {schema}.delegated OWNER TO {delegate};
                 GRANT TRIGGER ON {schema}.delegated TO {migrator};"
            ))
            .await?;
        let catalog = catalog_state(&observer, &schema).await?;
        require!(
            lock_denied(&fixture.apply(&applying, &declared).await),
            "apply without a lock privilege on the trigger's table did not fail with 42501",
        )?;
        require!(
            catalog_state(&observer, &schema).await? == catalog,
            "an apply refused its lock changed the catalog",
        )?;
        fixture
            .admin(&format!(
                "GRANT MAINTAIN ON {schema}.delegated TO {migrator}"
            ))
            .await?;
        let applied = fixture
            .apply(&applying, &declared)
            .await
            .map_err(with_sqlstate)?;
        require!(
            applied.created_or_replaced() == 1,
            "apply did not create the trigger once the owner granted MAINTAIN",
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_locks_need_a_lock_privilege_on_a_separately_owned_partition() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        let (migrator, delegate) = (fixture.migrator().to_owned(), fixture.delegate().to_owned());
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(partitions(&schema));
        let applying = fixture.pool(Role::Migrator).await?;
        let observer = fixture.pool(Role::Migrator).await?;
        let (install, retire) = (
            parted_check_objects(fixture, Some(DEFERRED))?,
            parted_check_objects(fixture, None)?,
        );
        let _ = fixture
            .apply(&applying, &install)
            .await
            .map_err(with_sqlstate)?;
        fixture
            .admin(&format!(
                "ALTER TABLE {schema}.parted_east OWNER TO {delegate}"
            ))
            .await?;
        let catalog = catalog_state(&observer, &schema).await?;
        require!(
            lock_denied(&fixture.apply(&applying, &retire).await),
            "apply without a lock privilege on a partition did not fail with 42501",
        )?;
        require!(
            catalog_state(&observer, &schema).await? == catalog,
            "an apply refused its lock changed the catalog",
        )?;
        fixture
            .admin(&format!(
                "GRANT MAINTAIN ON {schema}.parted_east TO {migrator}"
            ))
            .await?;
        let applied = fixture
            .apply(&applying, &retire)
            .await
            .map_err(with_sqlstate)?;
        require!(
            applied.retired() == 1,
            "apply did not retire the trigger once the partition's owner granted MAINTAIN",
        )
    })
    .await
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ObjectKind {
    Trigger,
    Routine,
}
