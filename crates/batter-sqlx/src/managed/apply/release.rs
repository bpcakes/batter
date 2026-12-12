use super::{
    ManagedApplyError, ManagedObjectManifest, ManagedReleaseError, ManagedRevision, SET_ROW,
    catalog, statement,
};
use crate::verification::QualifiedName;
use sqlx::{AssertSqlSafe, Connection, PgConnection};

pub(super) enum LedgerOrigin {
    Created,
    Existing,
}

pub(super) struct AuthorizedRelease<'a>(&'a ManagedObjectManifest);

impl<'a> AuthorizedRelease<'a> {
    pub(super) fn manifest(&self) -> &'a ManagedObjectManifest {
        self.0
    }
}

pub(super) fn authorize<'a>(
    manifest: &'a ManagedObjectManifest,
    rows: &[catalog::LedgerRow],
    origin: LedgerOrigin,
) -> Result<AuthorizedRelease<'a>, ManagedApplyError> {
    let refuse = ManagedApplyError::Release;
    if matches!(origin, LedgerOrigin::Created) && rows.is_empty() {
        return Ok(AuthorizedRelease(manifest));
    }
    let row = rows
        .iter()
        .find(|row| row.identity == SET_ROW)
        .ok_or_else(|| refuse(ManagedReleaseError::InvalidLedger))?;
    if row.kind != SET_ROW
        || row.source_checksum.len() != 32
        || row.rendered_checksum.len() != 32
        || rows
            .iter()
            .any(|row| row.identity != SET_ROW && row.release_revision != 0)
    {
        return Err(refuse(ManagedReleaseError::InvalidLedger));
    }
    let installed = u64::try_from(row.release_revision)
        .ok()
        .and_then(ManagedRevision::new)
        .ok_or_else(|| refuse(ManagedReleaseError::InvalidLedger))?;
    let requested = manifest.revision();
    if requested < installed {
        return Err(refuse(ManagedReleaseError::Downgrade {
            requested,
            installed,
        }));
    }
    if requested == installed && row.source_checksum != manifest.digest().as_bytes() {
        return Err(refuse(ManagedReleaseError::RevisionConflict {
            revision: requested,
        }));
    }
    Ok(AuthorizedRelease(manifest))
}

// Early exit only: a migration can write the ledger or release the session
// lock, so `authorize` decides again inside `apply`. Lock `ACCESS SHARE`
// before checking the OID's shape so `SELECT` cannot reach a swapped relation.
pub(super) async fn refuse_before_migrations(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
) -> Result<(), ManagedApplyError> {
    let ledger = manifest.ledger();
    let mut transaction = connection.begin().await.map_err(statement)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .persistent(false)
        .execute(&mut *transaction)
        .await
        .map_err(statement)?;
    let _pinned = catalog::RenderSettings::apply(&mut transaction)
        .await
        .map_err(statement)?;
    let rows = if matches!(
        catalog::named_relation(&mut transaction, ledger)
            .await
            .map_err(statement)?,
        Some((_, kind)) if kind == "r"
    ) {
        match lock_existing_ledger(&mut transaction, ledger).await? {
            Some(oid)
                if catalog::inspect_ledger_shape(&mut transaction, oid)
                    .await
                    .map_err(statement)?
                    == catalog::LedgerShape::Exact =>
            {
                Some(catalog::load_ledger_rows(&mut transaction, ledger).await?)
            }
            _ => None,
        }
    } else {
        None
    };
    transaction.rollback().await.map_err(statement)?;
    let Some(rows) = rows else {
        return Ok(());
    };
    match authorize(manifest, &rows, LedgerOrigin::Existing) {
        Err(
            error @ ManagedApplyError::Release(
                ManagedReleaseError::Downgrade { .. }
                | ManagedReleaseError::RevisionConflict { .. },
            ),
        ) => Err(error),
        _ => Ok(()),
    }
}

async fn lock_existing_ledger(
    connection: &mut PgConnection,
    ledger: &QualifiedName,
) -> Result<Option<i64>, ManagedApplyError> {
    let locked = sqlx::query(AssertSqlSafe(format!(
        "LOCK TABLE ONLY {} IN ACCESS SHARE MODE",
        ledger.quoted()
    )))
    .persistent(false)
    .execute(&mut *connection)
    .await;
    match locked {
        Ok(_) => sqlx::query_scalar(
            "SELECT c.oid::bigint
             FROM pg_catalog.pg_class AS c
             JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
             JOIN pg_catalog.pg_locks AS l ON l.relation = c.oid
             WHERE n.nspname = $1 AND c.relname = $2
               AND l.pid = pg_catalog.pg_backend_pid()
               AND l.locktype = 'relation'
               AND l.mode = 'AccessShareLock'
               AND l.granted
             LIMIT 1",
        )
        .bind(ledger.schema())
        .bind(ledger.name())
        .fetch_optional(connection)
        .await
        .map_err(statement),
        Err(error)
            if matches!(
                error
                    .as_database_error()
                    .and_then(|db| db.code())
                    .as_deref(),
                Some("42P01" | "3F000" | "42809")
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(statement(error)),
    }
}

pub(super) async fn upgrade_legacy(
    connection: &mut PgConnection,
    manifest: &ManagedObjectManifest,
) -> Result<(), ManagedApplyError> {
    let ledger = manifest.ledger().quoted();
    let row = sqlx::query_as::<_, (String, Vec<u8>)>(AssertSqlSafe(format!(
        "SELECT kind, source_checksum FROM ONLY {ledger} WHERE identity = 'manifest'"
    )))
    .persistent(false)
    .fetch_optional(&mut *connection)
    .await
    .map_err(statement)?;
    if !row.is_some_and(|(kind, digest)| kind == SET_ROW && digest == manifest.digest().as_bytes())
    {
        return Err(ManagedApplyError::Release(
            ManagedReleaseError::LegacyBaselineRequired,
        ));
    }
    sqlx::query(AssertSqlSafe(format!(
        "ALTER TABLE {ledger} ADD COLUMN release_revision pg_catalog.int8 NOT NULL DEFAULT 0"
    )))
    .persistent(false)
    .execute(&mut *connection)
    .await
    .map_err(statement)?;
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE ONLY {ledger} SET release_revision = $1 WHERE identity = 'manifest'"
    )))
    .persistent(false)
    .bind(manifest.revision().get())
    .execute(connection)
    .await
    .map_err(statement)?;
    Ok(())
}
