use crate::{
    CleanupPhase, MaintenanceError,
    statements::fixed_window as sql,
    transaction::{BoundedConnection, ConnectionOutcome, Maintenance},
};

pub(crate) async fn run_cleanup_transaction(
    connection: &mut BoundedConnection<Maintenance>,
    maximum_rows: u32,
) -> Result<u64, ConnectionOutcome<MaintenanceError>> {
    let mut transaction = connection.begin().await?;
    let deleted = transaction
        .execute(
            CleanupPhase::DeletingExpiredWindows,
            sql::CLEANUP_SQL.query().bind(i64::from(maximum_rows)),
        )
        .await?;
    transaction.commit().await?;
    Ok(deleted.rows_affected())
}
