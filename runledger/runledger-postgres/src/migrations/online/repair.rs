use std::time::Duration;

use sqlx::{AssertSqlSafe, Connection, PgConnection, Postgres, Transaction};
use tokio::time::Instant;

use super::{IndexState, OnlineIndex, OnlineIndexProblem, check_valid, index_state, problem};
use crate::{OnlineIndexRollbackError, RunledgerDatabase, SchemaCompatibilityError};

const LOCK_RETRY_BUDGET: Duration = Duration::from_secs(5);
const FIRST_RETRY_DELAY: Duration = Duration::from_millis(10);
const MAX_RETRY_DELAY: Duration = Duration::from_millis(250);

// BEGIN and SET LOCAL must share one simple query: the outer session lifted
// timeouts, so a separate SET round trip would leave an unbounded lock window.
const BOUNDED_BEGIN: &str = "BEGIN; SET LOCAL lock_timeout = '100ms';
     SET LOCAL statement_timeout = '1s';
     SET LOCAL idle_in_transaction_session_timeout = '1s';
     SELECT CASE WHEN pg_catalog.current_setting('transaction_timeout', true) IS NOT NULL
                 THEN pg_catalog.set_config('transaction_timeout', '1s', true) END";

pub(super) async fn remove_invalid(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
    index: &OnlineIndex,
    expected_oid: i64,
) -> Result<bool, SchemaCompatibilityError> {
    let mut budget = RetryBudget::start();
    loop {
        let result = attempt(conn, database, index, expected_oid).await;
        if let Err(error) = &result
            && lock_refused(error)
            && budget.backoff().await
        {
            continue;
        }
        return result;
    }
}

struct RetryBudget {
    deadline: Instant,
    delay: Duration,
}

impl RetryBudget {
    fn start() -> Self {
        Self {
            deadline: Instant::now() + LOCK_RETRY_BUDGET,
            delay: FIRST_RETRY_DELAY,
        }
    }

    async fn backoff(&mut self) -> bool {
        if Instant::now() + self.delay >= self.deadline {
            return false;
        }
        tokio::time::sleep(self.delay).await;
        self.delay = (self.delay * 2).min(MAX_RETRY_DELAY);
        Instant::now() < self.deadline
    }
}

fn lock_refused(error: &SchemaCompatibilityError) -> bool {
    matches!(
        error,
        SchemaCompatibilityError::Query(cause)
            if cause.as_database_error().and_then(|e| e.code()).as_deref() == Some("55P03")
    )
}

async fn attempt(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
    index: &OnlineIndex,
    expected_oid: i64,
) -> Result<bool, SchemaCompatibilityError> {
    let cause = match conn.begin_with(BOUNDED_BEGIN).await {
        Ok(tx) => return settle(tx, database, index, expected_oid).await,
        Err(cause) => cause,
    };
    Err(end_failed_begin(conn, cause).await)
}

async fn settle(
    mut tx: Transaction<'_, Postgres>,
    database: &RunledgerDatabase,
    index: &OnlineIndex,
    expected_oid: i64,
) -> Result<bool, SchemaCompatibilityError> {
    let result = remove_locked(&mut tx, database, index, expected_oid).await;
    match result {
        Ok(true) => {
            tx.commit().await.map_err(|cause| {
                SchemaCompatibilityError::OnlineIndexRepairCommitUnconfirmed(
                    crate::CommitUnconfirmed::new("remove interrupted online index", cause),
                )
            })?;
            Ok(true)
        }
        Ok(false) => {
            tx.rollback().await?;
            Ok(false)
        }
        Err(cause) => match tx.rollback().await {
            Ok(()) => Err(cause),
            Err(rollback) => Err(SchemaCompatibilityError::OnlineIndexRollback(
                OnlineIndexRollbackError::new(cause, rollback),
            )),
        },
    }
}

// Keep explicit ROLLBACK even though SQLx 0.9.1 may queue one on error: the
// aborted txn block must end before restoring the session profile.
async fn end_failed_begin(conn: &mut PgConnection, cause: sqlx::Error) -> SchemaCompatibilityError {
    match sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await {
        Ok(_) => cause.into(),
        Err(rollback) => SchemaCompatibilityError::OnlineIndexRollback(
            OnlineIndexRollbackError::new(cause.into(), rollback),
        ),
    }
}

async fn remove_locked(
    conn: &mut PgConnection,
    database: &RunledgerDatabase,
    index: &OnlineIndex,
    expected_oid: i64,
) -> Result<bool, SchemaCompatibilityError> {
    let pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await?;
    let temporary = format!("_runledger_repair_{pid}_{expected_oid}");
    // ALTER INDEX RENAME locks the actual index (not merely its table) until
    // transaction completion. Restore its name inside the same transaction,
    // then inspect under that lock. A collision fails and rolls back; nothing
    // is ever committed under the temporary name. Even a swapped-in foreign
    // relation is restored on refusal. No statement here drops an object yet.
    let renamed = sqlx::raw_sql(AssertSqlSafe(format!(
        "ALTER INDEX {} RENAME TO \"{temporary}\";
         ALTER INDEX {} RENAME TO \"{}\"",
        database.relation(index.name),
        database.relation(&temporary),
        index.name,
    )))
    .execute(&mut *conn)
    .await;
    // Only the first RENAME can name an undefined relation: the second names
    // the temporary one this transaction just created. The inspected index was
    // removed or renamed away since inspection, so its identity changed; the
    // aborted transaction rolls back and the next startup sees `Missing`.
    if let Err(error) = &renamed
        && error.as_database_error().and_then(|e| e.code()).as_deref() == Some("42P01")
    {
        return Err(problem(index, OnlineIndexProblem::ChangedDuringRepair));
    }
    renamed?;
    // Never queue ACCESS EXCLUSIVE behind an active reader/writer; the caller
    // retries a refusal. Once held, it also protects table identity through
    // the final inspection and DROP.
    sqlx::raw_sql(AssertSqlSafe(format!(
        "LOCK TABLE ONLY {} IN ACCESS EXCLUSIVE MODE NOWAIT",
        database.relation(index.table),
    )))
    .execute(&mut *conn)
    .await?;
    match index_state(conn, database, index).await? {
        IndexState::Invalid(oid) if oid == expected_oid => {}
        IndexState::Valid(definition) => {
            check_valid(index, &definition, database.schema())?;
            return Ok(false);
        }
        IndexState::Foreign => return Err(problem(index, OnlineIndexProblem::DefinitionMismatch)),
        IndexState::Building => return Err(problem(index, OnlineIndexProblem::BuildInProgress)),
        IndexState::Missing | IndexState::Invalid(_) => {
            return Err(problem(index, OnlineIndexProblem::ChangedDuringRepair));
        }
    }
    // Regular DROP is transactional. Concurrent DROP cannot retain our locks
    // through its internal commits. Only metadata removal holds the table lock;
    // the long CREATE INDEX CONCURRENTLY starts after this transaction commits.
    sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP INDEX {}",
        database.relation(index.name)
    )))
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::pin::pin;
    use std::task::Poll;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_timely_wake_admits_another_attempt_with_a_longer_delay() {
        let started = Instant::now();
        let mut budget = RetryBudget::start();
        assert!(budget.backoff().await);
        let waited = started.elapsed();
        assert!(
            waited >= FIRST_RETRY_DELAY && waited < FIRST_RETRY_DELAY * 2,
            "{waited:?}"
        );
        assert_eq!(budget.delay, FIRST_RETRY_DELAY * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_after_the_deadline_admits_no_attempt() {
        let mut budget = RetryBudget::start();
        let deadline = budget.deadline;
        let mut backoff = pin!(budget.backoff());
        let sleeping = poll_fn(|cx| Poll::Ready(backoff.as_mut().poll(cx).is_pending())).await;
        assert!(
            sleeping,
            "the first backoff is planned well before the deadline"
        );
        tokio::time::advance(LOCK_RETRY_BUDGET).await;
        assert!(!backoff.await, "a late wake must return the last refusal");
        assert!(Instant::now() >= deadline);
    }

    #[tokio::test(start_paused = true)]
    async fn admitted_attempts_all_start_before_the_deadline() {
        let mut budget = RetryBudget::start();
        let deadline = budget.deadline;
        let mut admitted = 0;
        while budget.backoff().await {
            assert!(Instant::now() < deadline);
            admitted += 1;
        }
        assert!(admitted > 1, "the budget allows several retries");
        assert!(
            Instant::now() < deadline,
            "the final refusal does not sleep past it"
        );
        assert_eq!(budget.delay, MAX_RETRY_DELAY);
    }
}
