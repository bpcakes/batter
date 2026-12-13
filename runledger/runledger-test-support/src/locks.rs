use std::time::Duration;

use sqlx::PgConnection;
use tokio::time::{sleep, timeout};

/// Polls `work` until PostgreSQL reports a waiter on the isolated `blocker`, then drops it.
/// Pass a mutable task handle to let that task continue after releasing the lock.
///
/// # Panics
/// Panics on query failure, early completion or no observed waiter within five seconds.
pub async fn assert_waits_for_lock(blocker: &mut PgConnection, work: impl Future + Send) {
    let observe = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_locks
                    WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
                 )",
            )
            .fetch_one(&mut *blocker)
            .await
            .expect("inspect lock wait");
            if blocked {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        biased;
        _ = work => panic!("operation completed before waiting for the held lock"),
        result = timeout(Duration::from_secs(5), observe) => {
            result.expect("operation never waited for the held lock");
        }
    }
}
