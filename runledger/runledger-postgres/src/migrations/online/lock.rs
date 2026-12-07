use std::time::Duration;

use sqlx::PgConnection;

use super::super::{
    MigrationCleanupError, MigrationLockTimeout, MigrationTimeoutSetting, SchemaCompatibilityError,
};
use crate::PgQueryExecutor;

const LOCK_ID_FACTOR: i64 = 0x3d32_ad9e;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

// Session owns the advisory lock; dropping the guard does not release it, so
// callers must keep `close_on_drop` to avoid returning a locked conn to pool.
#[must_use = "the lock is held by the session until released"]
pub(in crate::migrations) struct MigrationLock {
    id: i64,
}

impl MigrationLock {
    pub(in crate::migrations) async fn release_after<T>(
        lock: Option<Self>,
        conn: &mut PgConnection,
        result: Result<T, SchemaCompatibilityError>,
    ) -> Result<T, SchemaCompatibilityError> {
        let release = match lock {
            Some(lock) => lock
                .release(conn)
                .await
                .map_err(sqlx::migrate::MigrateError::Execute),
            None => Ok(()),
        };
        match (result, release) {
            (Err(operation), Err(unlock)) => Err(SchemaCompatibilityError::MigrationCleanup(
                MigrationCleanupError::new(operation, unlock),
            )),
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(error)) => Err(SchemaCompatibilityError::MigrationUnlock(error)),
            (Ok(value), Ok(())) => Ok(value),
        }
    }

    pub(in crate::migrations) async fn acquire(
        conn: &mut PgConnection,
    ) -> Result<Self, SchemaCompatibilityError> {
        // transaction_timeout exists from PostgreSQL 17; a server without it
        // yields NULL here and contributes no bound.
        let (database_name, statement_timeout_ms, lock_timeout_ms, transaction_timeout_ms): (
            String,
            i64,
            i64,
            Option<i64>,
        ) = sqlx::query_as(
            "SELECT pg_catalog.current_database(),
                    (EXTRACT(EPOCH FROM pg_catalog.current_setting('statement_timeout')::interval)
                     * 1000)::bigint,
                    (EXTRACT(EPOCH FROM pg_catalog.current_setting('lock_timeout')::interval)
                     * 1000)::bigint,
                    (EXTRACT(EPOCH FROM pg_catalog.current_setting('transaction_timeout', true)::interval)
                     * 1000)::bigint",
        )
        .fetch_one(&mut *conn)
        .await.map_err(|error| {
            SchemaCompatibilityError::Incompatible(sqlx::migrate::MigrateError::Execute(error))
        })?;
        let id = lock_id(&database_name);
        let bound = wait_bound(
            statement_timeout_ms,
            lock_timeout_ms,
            transaction_timeout_ms,
        );
        let started = tokio::time::Instant::now();
        loop {
            remaining_wait(started, bound)?;
            let poll = sqlx::query_scalar("SELECT pg_catalog.pg_try_advisory_lock($1)")
                .bind(id)
                .fetch_one(&mut *conn);
            let acquired: bool = match bound {
                Some((duration, setting)) => tokio::time::timeout_at(started + duration, poll)
                    .await
                    .map_err(|_| {
                        SchemaCompatibilityError::MigrationLockTimeout(MigrationLockTimeout::new(
                            setting, duration,
                        ))
                    })?,
                None => poll.await,
            }
            .map_err(|error| {
                SchemaCompatibilityError::Incompatible(sqlx::migrate::MigrateError::Execute(error))
            })?;
            // A ready response or a delayed wakeup cannot extend the total
            // bound. If this poll acquired too late, the caller's armed
            // close_on_drop retires the session together with its lock.
            let remaining = remaining_wait(started, bound)?;
            if acquired {
                return Ok(Self { id });
            }
            tokio::time::sleep(remaining.min(POLL_INTERVAL)).await;
        }
    }

    pub(in crate::migrations) async fn held_by_another_session(
        conn: &mut impl PgQueryExecutor,
    ) -> Result<bool, sqlx::Error> {
        let database_name: String = sqlx::query_scalar("SELECT pg_catalog.current_database()")
            .fetch_one(conn.executor())
            .await?;
        let id = lock_id(&database_name);
        // A bigint advisory lock is keyed by its high and low 32 bits.
        let class_id = (id >> 32) & 0xFFFF_FFFF;
        let object_id = id & 0xFFFF_FFFF;
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1
                FROM pg_catalog.pg_locks l
                WHERE l.locktype = 'advisory'
                  AND l.database = (
                      SELECT oid FROM pg_catalog.pg_database
                      WHERE datname = pg_catalog.current_database()
                  )
                  AND l.classid::bigint = $1
                  AND l.objid::bigint = $2
                  AND l.objsubid = 1
                  AND l.granted
                  AND l.pid <> pg_catalog.pg_backend_pid()
             )",
        )
        .bind(class_id)
        .bind(object_id)
        .fetch_one(conn.executor())
        .await
    }

    pub(in crate::migrations) async fn release(
        self,
        conn: &mut PgConnection,
    ) -> Result<(), sqlx::Error> {
        let released: bool = sqlx::query_scalar("SELECT pg_catalog.pg_advisory_unlock($1)")
            .bind(self.id)
            .fetch_one(conn)
            .await?;
        if released {
            Ok(())
        } else {
            Err(sqlx::Error::Protocol(
                "the migration advisory lock was not held by this session at release".into(),
            ))
        }
    }
}

fn remaining_wait(
    started: tokio::time::Instant,
    bound: Option<(Duration, MigrationTimeoutSetting)>,
) -> Result<Duration, SchemaCompatibilityError> {
    match bound {
        Some((bound, setting)) => bound
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| {
                SchemaCompatibilityError::MigrationLockTimeout(MigrationLockTimeout::new(
                    setting, bound,
                ))
            }),
        None => Ok(POLL_INTERVAL),
    }
}

// PostgreSQL ignores a narrower timeout equal to a wider one, so attribute
// equal values to the wider scope: transaction > statement > lock.
fn wait_bound(
    statement_timeout_ms: i64,
    lock_timeout_ms: i64,
    transaction_timeout_ms: Option<i64>,
) -> Option<(Duration, MigrationTimeoutSetting)> {
    let nonzero = |ms: i64| u64::try_from(ms).ok().filter(|ms| *ms > 0);
    [
        (
            MigrationTimeoutSetting::Transaction,
            transaction_timeout_ms.and_then(nonzero),
        ),
        (
            MigrationTimeoutSetting::Statement,
            nonzero(statement_timeout_ms),
        ),
        (MigrationTimeoutSetting::Lock, nonzero(lock_timeout_ms)),
    ]
    .into_iter()
    .filter_map(|(setting, ms)| ms.map(|ms| (ms, setting)))
    .min_by_key(|(ms, _)| *ms)
    .map(|(ms, setting)| (Duration::from_millis(ms), setting))
}

fn lock_id(database_name: &str) -> i64 {
    LOCK_ID_FACTOR * i64::from(crc32_iso_hdlc(database_name.as_bytes()))
}

fn crc32_iso_hdlc(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_iso_hdlc_check_value() {
        assert_eq!(crc32_iso_hdlc(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_iso_hdlc(b""), 0);
    }

    #[test]
    fn wait_bound_is_the_smallest_nonzero_session_timeout() {
        let bound = |ms, setting| Some((Duration::from_millis(ms), setting));
        assert_eq!(wait_bound(0, 0, None), None);
        assert_eq!(wait_bound(0, 0, Some(0)), None);
        assert_eq!(
            wait_bound(2000, 250, None),
            bound(250, MigrationTimeoutSetting::Lock)
        );
        assert_eq!(
            wait_bound(500, 0, Some(0)),
            bound(500, MigrationTimeoutSetting::Statement)
        );
        assert_eq!(
            wait_bound(0, 750, None),
            bound(750, MigrationTimeoutSetting::Lock)
        );
        assert_eq!(
            wait_bound(300, 900, None),
            bound(300, MigrationTimeoutSetting::Statement)
        );
        assert_eq!(
            wait_bound(0, 0, Some(400)),
            bound(400, MigrationTimeoutSetting::Transaction)
        );
        assert_eq!(
            wait_bound(2000, 250, Some(100)),
            bound(100, MigrationTimeoutSetting::Transaction)
        );
        assert_eq!(
            wait_bound(2000, 250, Some(900)),
            bound(250, MigrationTimeoutSetting::Lock)
        );
        assert_eq!(
            wait_bound(0, 600, Some(900)),
            bound(600, MigrationTimeoutSetting::Lock)
        );
        assert_eq!(
            wait_bound(500, 0, Some(500)),
            bound(500, MigrationTimeoutSetting::Transaction)
        );
        assert_eq!(
            wait_bound(500, 500, None),
            bound(500, MigrationTimeoutSetting::Statement)
        );
        assert_eq!(wait_bound(-1, -1, Some(-1)), None);
    }

    #[test]
    fn lock_id_applies_the_sqlx_factor_without_overflow() {
        assert_eq!(lock_id("123456789"), 0x3d32_ad9e * 0xCBF4_3926_i64);
        assert_eq!(lock_id(""), 0);
        assert!(LOCK_ID_FACTOR.checked_mul(i64::from(u32::MAX)).is_some());
    }
}
