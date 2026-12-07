use std::collections::HashSet;

use sqlx::migrate::{Migrate, Migration};
use sqlx::{AssertSqlSafe, PgConnection, SqlSafeStr};

use super::{
    MIGRATOR, OnlineIndexExecutionError, OnlineIndexPhase, SchemaCompatibilityError,
    applied_runledger_migrations, expected_runledger_migrations,
    first_conflicting_runledger_version, first_dirty_runledger_version,
    first_missing_runledger_version, has_migrations_table, has_runledger_migration_history_table,
    list_migration_history, list_recorded_runledger_migrations, validate_checksum,
};
use crate::{PgQueryExecutor, RunledgerDatabase};

mod definition;
mod lock;
mod repair;
mod report;
mod session;
use definition::definition_matches;
pub(super) use lock::MigrationLock;
pub use report::{OnlineIndexPreparation, OnlineIndexProblem};
use session::ProfileTimeouts;

#[derive(Clone, Copy)]
struct OnlineIndex {
    migration_version: i64,
    table: &'static str,
    name: &'static str,
    canonical_statement: &'static str,
    expected_definition: &'static str,
    expected_quoted_definition: &'static str,
}

impl OnlineIndex {
    fn adoptable_by_canonical_sql(&self) -> bool {
        self.canonical_statement
            .starts_with("CREATE INDEX IF NOT EXISTS ")
    }

    // The canonical statement as a concurrent build. It never uses
    // `IF NOT EXISTS`, which would keep an `INVALID` leftover.
    fn concurrent_statement(&self) -> String {
        let body = self
            .canonical_statement
            .strip_prefix("CREATE INDEX IF NOT EXISTS ")
            .or_else(|| self.canonical_statement.strip_prefix("CREATE INDEX "))
            .unwrap_or(self.canonical_statement);
        format!("CREATE INDEX CONCURRENTLY {body}")
    }
}

const ONLINE_INDEXES: [OnlineIndex; 5] = [
    OnlineIndex {
        migration_version: 202605220001,
        table: "job_queue",
        name: "idx_job_queue_missing_enqueue_request_snapshot",
        canonical_statement:
            "CREATE INDEX IF NOT EXISTS idx_job_queue_missing_enqueue_request_snapshot
    ON job_queue (id)
    WHERE idempotency_key IS NOT NULL
      AND enqueue_request IS NULL;",
        expected_definition: "btree (id) WHERE ((idempotency_key IS NOT NULL) AND (enqueue_request IS NULL))",
        expected_quoted_definition: r#""btree" ("id") WHERE (("idempotency_key" IS NOT NULL) AND ("enqueue_request" IS NULL))"#,
    },
    OnlineIndex {
        migration_version: 202605220001,
        table: "workflow_runs",
        name: "idx_workflow_runs_missing_enqueue_request_snapshot",
        canonical_statement:
            "CREATE INDEX IF NOT EXISTS idx_workflow_runs_missing_enqueue_request_snapshot
    ON workflow_runs (id)
    WHERE idempotency_key IS NOT NULL
      AND enqueue_request IS NULL;",
        expected_definition: "btree (id) WHERE ((idempotency_key IS NOT NULL) AND (enqueue_request IS NULL))",
        expected_quoted_definition: r#""btree" ("id") WHERE (("idempotency_key" IS NOT NULL) AND ("enqueue_request" IS NULL))"#,
    },
    OnlineIndex {
        migration_version: 202607280004,
        table: "job_queue",
        name: "idx_job_queue_execution_resource_claim_order",
        canonical_statement: "CREATE INDEX idx_job_queue_execution_resource_claim_order
    ON job_queue (
        priority DESC,
        next_run_at,
        created_at,
        id
    )
    INCLUDE (execution_resource_key, job_type)
    WHERE status = 'PENDING'
      AND execution_resource_key IS NOT NULL;",
        expected_definition: "btree (priority DESC, next_run_at, created_at, id) INCLUDE (execution_resource_key, job_type) WHERE ((status = 'PENDING'::job_status) AND (execution_resource_key IS NOT NULL))",
        expected_quoted_definition: r#""btree" ("priority" DESC, "next_run_at", "created_at", "id") INCLUDE ("execution_resource_key", "job_type") WHERE (("status" = 'PENDING'::"job_status") AND ("execution_resource_key" IS NOT NULL))"#,
    },
    OnlineIndex {
        migration_version: 202609050001,
        table: "job_queue",
        name: "idx_job_queue_scope_created_id",
        canonical_statement: "CREATE INDEX idx_job_queue_scope_created_id
    ON job_queue (organization_id, created_at DESC, id DESC);",
        expected_definition: "btree (organization_id, created_at DESC, id DESC)",
        expected_quoted_definition: r#""btree" ("organization_id", "created_at" DESC, "id" DESC)"#,
    },
    OnlineIndex {
        migration_version: 202609050001,
        table: "job_queue",
        name: "idx_job_queue_created_id",
        canonical_statement: "CREATE INDEX idx_job_queue_created_id
    ON job_queue (created_at DESC, id DESC);",
        expected_definition: "btree (created_at DESC, id DESC)",
        expected_quoted_definition: r#""btree" ("created_at" DESC, "id" DESC)"#,
    },
];

enum IndexState {
    Missing,
    Invalid(i64),
    Building,
    Foreign,
    Valid(String),
}

#[derive(Clone, Copy)]
enum BuildOutcome {
    Built,
    AlreadyValid,
}

#[derive(Clone, Copy)]
enum IndexHistory {
    Recorded,
    Pending,
}

fn execution_error(
    index: &OnlineIndex,
    history: IndexHistory,
    phase: OnlineIndexPhase,
    cause: SchemaCompatibilityError,
    restoration_error: Option<sqlx::Error>,
) -> SchemaCompatibilityError {
    SchemaCompatibilityError::OnlineIndexExecution(OnlineIndexExecutionError::new(
        index.name,
        matches!(history, IndexHistory::Recorded).then_some(index.migration_version),
        phase,
        cause,
        restoration_error,
    ))
}

fn problem(index: &OnlineIndex, problem: OnlineIndexProblem) -> SchemaCompatibilityError {
    SchemaCompatibilityError::OnlineIndex {
        index: index.name,
        problem,
    }
}

fn check_valid(
    index: &OnlineIndex,
    definition: &str,
    schema: &str,
) -> Result<(), SchemaCompatibilityError> {
    if definition_matches(index, definition, schema) {
        Ok(())
    } else {
        Err(problem(index, OnlineIndexProblem::DefinitionMismatch))
    }
}

#[derive(sqlx::FromRow)]
struct DeclaredNameRow {
    oid: i64,
    valid: Option<bool>,
    building: bool,
    table: Option<String>,
    named: bool,
    definition: Option<String>,
}

async fn index_state(
    conn: &mut impl PgQueryExecutor,
    database: &RunledgerDatabase,
    index: &OnlineIndex,
) -> Result<IndexState, sqlx::Error> {
    // Any relation with the declared name is looked up, so a same-named
    // relation of another kind or on another table is refused before the
    // migration is recorded instead of failing the later build. Other roles'
    // progress may hide the index but still exposes pid/datid. Correlate that
    // backend's table lock so manual builders need no migration-lock protocol.
    // Hidden progress can conservatively defer other indexes on the same table;
    // visible concurrent reindex names its replacement but locks the original.
    // The migration-lock fallback also covers builds not yet in the catalog.
    let row: Option<DeclaredNameRow> = sqlx::query_as(
        "SELECT i.indisvalid AS valid, c.oid::bigint AS oid,
                    EXISTS (
                        SELECT 1 FROM pg_catalog.pg_stat_progress_create_index p
                        WHERE p.datid = (
                              SELECT oid FROM pg_catalog.pg_database
                              WHERE datname = pg_catalog.current_database()
                          )
                          AND (p.index_relid = c.oid OR EXISTS (
                              SELECT 1 FROM pg_catalog.pg_locks l
                              WHERE l.pid = p.pid AND l.database = p.datid
                                AND l.locktype = 'relation' AND l.granted
                                AND ((p.index_relid IS NULL AND l.relation = i.indrelid
                                      AND l.mode IN ('ShareUpdateExclusiveLock', 'ShareLock'))
                                     OR (p.command = 'REINDEX CONCURRENTLY'
                                         AND l.relation = c.oid
                                         AND l.mode = 'ShareUpdateExclusiveLock'))
                          ))
                    ) AS building,
                    t.relname::text AS \"table\",
                    pg_catalog.to_regclass($3) IS NOT DISTINCT FROM c.oid::pg_catalog.regclass
                        AS named,
                    CASE WHEN i.indexrelid IS NULL THEN NULL
                         ELSE pg_catalog.pg_get_indexdef(i.indexrelid) END AS definition
             FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid
             LEFT JOIN pg_catalog.pg_class t ON t.oid = i.indrelid
             WHERE n.nspname = $1 AND c.relname = $2",
    )
    .bind(database.schema())
    .bind(index.name)
    .bind(database.relation(index.name))
    .fetch_optional(conn.executor())
    .await?;
    Ok(match row {
        // Between a recorded migration and the start of its build there is no
        // catalog row yet, but the builder already holds the migration lock.
        None if MigrationLock::held_by_another_session(conn).await? => IndexState::Building,
        None => IndexState::Missing,
        Some(DeclaredNameRow {
            oid,
            valid: Some(valid),
            building,
            table: Some(table),
            named,
            definition,
        }) if table == index.table => {
            // to_regclass and pg_get_indexdef read current syscache state,
            // while the joined catalog rows can retain an index that was
            // dropped, renamed away or swapped out by REINDEX CONCURRENTLY
            // after the snapshot. Its current definition no longer describes
            // the declared name, so it is never compared as a foreign one; a
            // visible builder or the migration lock makes it transient.
            // valid: Some and the table guard distinguish it from a foreign
            // non-index relation or an index on another table.
            let (true, Some(definition)) = (named, definition) else {
                return Ok(
                    if building || MigrationLock::held_by_another_session(conn).await? {
                        IndexState::Building
                    } else {
                        IndexState::Missing
                    },
                );
            };
            if valid {
                IndexState::Valid(definition)
            } else if !definition_matches(index, &definition, database.schema()) {
                // An INVALID leftover of someone else's build is refused like
                // any other foreign relation, never dropped.
                IndexState::Foreign
            } else if building || MigrationLock::held_by_another_session(conn).await? {
                IndexState::Building
            } else {
                IndexState::Invalid(oid)
            }
        }
        Some(_) => IndexState::Foreign,
    })
}

async fn table_exists(
    conn: &mut impl PgQueryExecutor,
    database: &RunledgerDatabase,
    table: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, bool>("SELECT pg_catalog.to_regclass($1) IS NOT NULL")
        .bind(database.relation(table))
        .fetch_one(conn.executor())
        .await
}

async fn build_concurrently(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
    index: &OnlineIndex,
    invalid_oid: Option<i64>,
) -> Result<BuildOutcome, SchemaCompatibilityError> {
    if let Some(oid) = invalid_oid
        && !repair::remove_invalid(conn, database, index, oid).await?
    {
        return Ok(BuildOutcome::AlreadyValid);
    }
    sqlx::raw_sql(AssertSqlSafe(index.concurrent_statement()))
        .execute(&mut *conn)
        .await?;
    match index_state(conn, database, index).await? {
        IndexState::Valid(definition) => {
            check_valid(index, &definition, database.schema()).map(|()| BuildOutcome::Built)
        }
        IndexState::Building => Err(problem(index, OnlineIndexProblem::BuildInProgress)),
        IndexState::Foreign => Err(problem(index, OnlineIndexProblem::DefinitionMismatch)),
        IndexState::Invalid(_) => Err(problem(index, OnlineIndexProblem::Invalid)),
        IndexState::Missing => Err(problem(index, OnlineIndexProblem::Missing)),
    }
}

async fn ensure_index_built(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
    index: &OnlineIndex,
    history: IndexHistory,
) -> Result<BuildOutcome, SchemaCompatibilityError> {
    let invalid_oid = match index_state(conn, database, index).await.map_err(|error| {
        execution_error(
            index,
            history,
            OnlineIndexPhase::Inspect,
            error.into(),
            None,
        )
    })? {
        IndexState::Valid(definition) => {
            return check_valid(index, &definition, database.schema())
                .map(|()| BuildOutcome::AlreadyValid);
        }
        IndexState::Building => return Err(problem(index, OnlineIndexProblem::BuildInProgress)),
        IndexState::Foreign => {
            return Err(problem(index, OnlineIndexProblem::DefinitionMismatch));
        }
        IndexState::Invalid(oid) => Some(oid),
        IndexState::Missing => None,
    };
    let timeouts = ProfileTimeouts::lift(conn).await.map_err(|error| {
        execution_error(
            index,
            history,
            OnlineIndexPhase::Configure,
            error.into(),
            None,
        )
    })?;
    let built = build_concurrently(conn, database, index, invalid_oid).await;
    let restored = timeouts.restore(conn).await;
    match (built, restored) {
        (Err(error), restored) => Err(execution_error(
            index,
            history,
            OnlineIndexPhase::Build,
            error,
            restored.err(),
        )),
        (Ok(outcome), Ok(())) => Ok(outcome),
        (Ok(_), Err(error)) => Err(execution_error(
            index,
            history,
            OnlineIndexPhase::Restore,
            error.into(),
            None,
        )),
    }
}

fn residual_sql(
    migration: &Migration,
    declared: &[&OnlineIndex],
) -> Result<String, SchemaCompatibilityError> {
    let mut residual = migration.sql.as_str().to_owned();
    for index in declared {
        if residual.matches(index.canonical_statement).count() != 1 {
            return Err(problem(index, OnlineIndexProblem::StatementNotEmbedded));
        }
        residual = residual.replacen(index.canonical_statement, "", 1);
    }
    Ok(residual)
}

async fn apply_online(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
    migration: &Migration,
) -> Result<(), SchemaCompatibilityError> {
    let declared: Vec<&OnlineIndex> = ONLINE_INDEXES
        .iter()
        .filter(|index| index.migration_version == migration.version)
        .collect();
    if declared.is_empty() {
        conn.apply("_sqlx_migrations", migration).await?;
        return Ok(());
    }
    for index in &declared {
        match index_state(conn, database, index).await? {
            IndexState::Valid(definition) => {
                check_valid(index, &definition, database.schema())?;
            }
            IndexState::Foreign => {
                return Err(problem(index, OnlineIndexProblem::DefinitionMismatch));
            }
            IndexState::Building => {
                return Err(problem(index, OnlineIndexProblem::BuildInProgress));
            }
            IndexState::Invalid(_) | IndexState::Missing => {}
        }
    }
    let rendition = Migration {
        version: migration.version,
        description: migration.description.clone(),
        migration_type: migration.migration_type,
        sql: AssertSqlSafe(residual_sql(migration, &declared)?).into_sql_str(),
        checksum: migration.checksum.clone(),
        no_tx: migration.no_tx,
    };
    conn.apply("_sqlx_migrations", &rendition).await?;
    for index in declared {
        ensure_index_built(conn, database, index, IndexHistory::Recorded).await?;
    }
    Ok(())
}

pub(super) async fn run_migrations_with_filtered_history(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
) -> Result<(), SchemaCompatibilityError> {
    conn.ensure_migrations_table("_sqlx_migrations").await?;

    let expected_migrations = expected_runledger_migrations();
    let history = checked_history(conn, database, &expected_migrations).await?;

    let applied_by_version: std::collections::HashMap<_, _> =
        applied_runledger_migrations(&history, &expected_migrations)
            .into_iter()
            .map(|migration| (migration.version, migration))
            .collect();

    for migration in MIGRATOR
        .iter()
        .filter(|migration| migration.migration_type.is_up_migration())
    {
        match applied_by_version.get(&migration.version) {
            Some(applied_migration) => {
                validate_checksum(migration.version, applied_migration, migration)?;
            }
            None => apply_online(conn, database, migration).await?,
        }
    }

    for index in &ONLINE_INDEXES {
        ensure_index_built(conn, database, index, IndexHistory::Recorded).await?;
    }
    Ok(())
}

pub(super) async fn verify_applied_indexes(
    conn: &mut impl PgQueryExecutor,
    database: &RunledgerDatabase,
    applied_versions: &HashSet<i64>,
) -> Result<(), SchemaCompatibilityError> {
    for index in &ONLINE_INDEXES {
        if !applied_versions.contains(&index.migration_version) {
            continue;
        }
        match index_state(conn, database, index).await? {
            IndexState::Valid(definition) => {
                check_valid(index, &definition, database.schema())?;
            }
            IndexState::Building => {
                return Err(problem(index, OnlineIndexProblem::BuildInProgress));
            }
            IndexState::Foreign => {
                return Err(problem(index, OnlineIndexProblem::DefinitionMismatch));
            }
            IndexState::Invalid(_) => return Err(problem(index, OnlineIndexProblem::Invalid)),
            IndexState::Missing => return Err(problem(index, OnlineIndexProblem::Missing)),
        }
    }
    Ok(())
}

async fn checked_history(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
    expected: &super::RunledgerMigrationMap,
) -> Result<Vec<super::MigrationHistoryRow>, SchemaCompatibilityError> {
    let history = if has_migrations_table(conn, database).await? {
        list_migration_history(conn, database).await?
    } else {
        Vec::new()
    };
    if let Some(version) = first_conflicting_runledger_version(&history, expected) {
        return Err(sqlx::migrate::MigrateError::VersionMismatch(version).into());
    }
    if let Some(version) = first_dirty_runledger_version(&history, expected) {
        return Err(sqlx::migrate::MigrateError::Dirty(version).into());
    }
    if has_runledger_migration_history_table(conn, database).await? {
        let recorded = list_recorded_runledger_migrations(conn, database).await?;
        if let Some(version) = first_missing_runledger_version(&recorded, expected) {
            return Err(sqlx::migrate::MigrateError::VersionMissing(version).into());
        }
    }
    Ok(history)
}

async fn prepare_adoptable_indexes(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
) -> Result<OnlineIndexPreparation, SchemaCompatibilityError> {
    let expected = expected_runledger_migrations();
    let history = checked_history(conn, database, &expected).await?;
    let applied: HashSet<_> = applied_runledger_migrations(&history, &expected)
        .into_iter()
        .map(|migration| migration.version)
        .collect();
    let mut report = OnlineIndexPreparation {
        built: Vec::new(),
        already_valid: Vec::new(),
        deferred: Vec::new(),
        external_build_blocks: Vec::new(),
    };
    let mut eligible = Vec::new();
    for index in &ONLINE_INDEXES {
        if applied.contains(&index.migration_version) {
            continue;
        }
        let table_exists = table_exists(conn, database, index.table).await?;
        if !index.adoptable_by_canonical_sql() {
            if table_exists {
                match index_state(conn, database, index).await? {
                    IndexState::Missing => report.external_build_blocks.push(index.name),
                    IndexState::Foreign => {
                        return Err(problem(index, OnlineIndexProblem::DefinitionMismatch));
                    }
                    IndexState::Building => {
                        return Err(problem(index, OnlineIndexProblem::BuildInProgress));
                    }
                    IndexState::Valid(definition) => {
                        check_valid(index, &definition, database.schema())?;
                        return Err(problem(index, OnlineIndexProblem::ExternalCannotAdopt));
                    }
                    IndexState::Invalid(_) => {
                        return Err(problem(index, OnlineIndexProblem::ExternalCannotAdopt));
                    }
                }
            } else {
                report.deferred.push(index.name);
            }
            continue;
        }
        let earlier_pending = expected
            .keys()
            .any(|version| *version < index.migration_version && !applied.contains(version));
        if earlier_pending || !table_exists {
            report.deferred.push(index.name);
            continue;
        }
        eligible.push(index);
    }
    for index in eligible {
        match ensure_index_built(conn, database, index, IndexHistory::Pending).await? {
            BuildOutcome::Built => report.built.push(index.name),
            BuildOutcome::AlreadyValid => report.already_valid.push(index.name),
        }
    }
    Ok(report)
}

/// Builds pending adoptable indexes outside a transaction via `CREATE INDEX CONCURRENTLY`
/// while holding the SQLx migration advisory lock so external DDL skips blocking builds.
/// Lifts session timeouts during builds (caller must bound cancellation) and leaves applied
/// migrations untouched; do not run alongside blocking `pg_advisory_lock` tooling.
///
/// ```rust,no_run
/// # async fn demo(database: &runledger_postgres::RunledgerDatabase) -> Result<(), Box<dyn std::error::Error>> {
/// let report = runledger_postgres::prepare_online_indexes_for_external_migrator(database).await?;
/// if !report.deferred().is_empty() {
///     // Stop here on a populated database. Apply only the prerequisite prefix,
///     // then prepare again before applying the index's own migration.
///     return Err("indexes deferred: prerequisite migration prefix required".into());
/// }
/// if !report.external_build_blocks().is_empty() {
///     // Use the protected runner only if every pending migration is approved,
///     // or obtain application approval for blocking builds in a rollout window.
///     return Err("external tooling would still perform blocking index builds".into());
/// }
/// // Both lists empty means no index-preparation blockers were reported.
/// // Select external migrations only after their separate rollout gates are met,
/// // including draining old writers before a staged contract migration.
/// # Ok(())
/// # }
/// ```
pub async fn prepare_online_indexes_for_external_migrator(
    database: &RunledgerDatabase,
) -> Result<OnlineIndexPreparation, SchemaCompatibilityError> {
    let mut conn = database.pool().acquire().await?;
    // The advisory lock is session-scoped; never return a possibly locked
    // session to the pool if this future is cancelled. The wait polls without
    // a snapshot so a concurrent build on the lock holder cannot deadlock here.
    let lock = if MIGRATOR.locking {
        conn.close_on_drop();
        Some(MigrationLock::acquire(&mut conn).await?)
    } else {
        None
    };
    let result = prepare_adoptable_indexes(&mut conn, database).await;
    MigrationLock::release_after(lock, &mut conn, result).await
}

#[cfg(test)]
mod tests;
