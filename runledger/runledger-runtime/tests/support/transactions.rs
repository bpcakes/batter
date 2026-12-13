use runledger_postgres::jobs::test_support::workflow_run_release_lock_key;
use runledger_postgres::{DbPool, DbTx};
use sqlx::types::Uuid;

pub(super) async fn repeatable_read(pool: &DbPool) -> DbTx<'static> {
    let mut tx = pool.begin().await.expect("begin repeatable read tx");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await
        .expect("set repeatable read isolation");
    tx
}

pub(super) async fn hold_release_lock(pool: &DbPool, run_id: Uuid) -> DbTx<'static> {
    let mut tx = pool.begin().await.expect("begin release lock tx");
    sqlx::query!(
        "SELECT pg_advisory_xact_lock($1)",
        workflow_run_release_lock_key(run_id)
    )
    .execute(&mut *tx)
    .await
    .expect("hold exclusive workflow release lock");
    tx
}
