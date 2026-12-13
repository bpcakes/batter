use crate::{
    CleanupPhase, MaintenanceError,
    statements::{fixed_window, gcra},
    transaction::{BoundedConnection, BoundedTransaction, ConnectionOutcome},
};
use sqlx::Row;

pub(crate) enum Maintenance {
    FixedWindow,
    Gcra,
}

type Failure = ConnectionOutcome<MaintenanceError>;

impl Maintenance {
    pub(crate) async fn run(
        self,
        connection: &mut BoundedConnection<Self>,
        maximum_rows: u32,
    ) -> Result<u64, Failure> {
        let mut transaction = connection.begin().await?;
        let delete = match self {
            Self::FixedWindow => fixed_window::CLEANUP_SQL.query(),
            Self::Gcra => {
                let shards = lock_gcra_shards(&mut transaction).await?;
                gcra::CLEANUP_DELETE.query().bind(shards)
            }
        };
        let deleted = transaction
            .execute(
                CleanupPhase::DeletingExpiredWindows,
                delete.bind(i64::from(maximum_rows)),
            )
            .await?;
        transaction.commit().await?;
        Ok(deleted.rows_affected())
    }
}

async fn lock_gcra_shards(
    transaction: &mut BoundedTransaction<'_, Maintenance>,
) -> Result<Vec<i16>, Failure> {
    let rows = transaction
        .fetch_all(
            CleanupPhase::DeletingExpiredWindows,
            gcra::CLEANUP_LOCKS.query(),
        )
        .await?;
    let shards = rows
        .iter()
        .map(|row| row.try_get::<i16, _>("capacity_shard"))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ConnectionOutcome::Reusable(MaintenanceError::Database(error)))?;
    // Cleanup forgets theoretical arrival times, so its clock observation must
    // survive the deleted rows. Keep that observation monotonic under the same
    // shard locks as admission, and persist it in the deletion transaction.
    // Use a separate statement: the deletion triggers also update ledger rows,
    // and PostgreSQL does not support updating a row twice in one command.
    transaction
        .execute(
            CleanupPhase::DeletingExpiredWindows,
            gcra::CLEANUP_ADVANCE_TIME.query().bind(&shards),
        )
        .await?;
    Ok(shards)
}
