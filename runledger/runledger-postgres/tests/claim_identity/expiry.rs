use super::{
    DbPool, Duration, Error, JOB_TYPE, OWNER_MISMATCH, RELEASE_NOT_APPLICABLE, ReleasedBy, Write,
    assert_refused, claim, durable_state, json, reap_expired_leases_with_diagnostics, reclaim,
    release_unstarted_job_claim, setup_ephemeral_pool, support, teardown_ephemeral_pool,
};

#[tokio::test]
async fn a_deferred_unreadable_expiry_refuses_every_retained_worker_write() {
    use runledger_postgres::{JobLeaseDecodeError, JobLeaseTimestampField};

    let (pool, database) = setup_ephemeral_pool("release_expiry_range", 3).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let (stale, claimed) = reclaim(&pool, ReleasedBy::Worker).await;
    let id = claimed.id;

    for expiry in ["infinity", "270000-01-01 UTC", "262143-01-01 UTC"] {
        sqlx::query("UPDATE job_queue SET reap_deferred_until = NULL, lease_expires_at = $2::text::timestamptz WHERE id = $1")
            .bind(id)
            .bind(expiry)
            .execute(&pool)
            .await
            .expect("seed unreadable expiry");
        let reaped = reap_expired_leases_with_diagnostics(&pool, 1, 60_000)
            .await
            .expect("defer the unreadable expiry");
        let [deferred] = reaped.deferred_row_errors.as_slice() else {
            panic!("expected exactly one deferred row for {expiry}");
        };
        assert_eq!(deferred.job_id, id);
        assert_eq!(
            deferred.lease_decode_error,
            Some(JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::LeaseExpiresAt,
            })
        );
        let before = durable_state(&pool, id).await;
        let mut holder = pool.begin().await.expect("begin holder");
        sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *holder)
            .await
            .expect("hold malformed lease");
        let (old, exact) = tokio::time::timeout(Duration::from_secs(2), async {
            let old = release_unstarted_job_claim(&pool, stale.identity(), "STALE", 0).await;
            let exact = release_unstarted_job_claim(&pool, claimed.identity(), "RELEASE", 0).await;
            (old, exact)
        })
        .await
        .expect("neither release may wait for the replacement's row lock");
        for write in Write::ALL {
            if matches!(write, Write::ReleaseUnstarted) {
                continue;
            }
            assert_refused(
                tokio::time::timeout(
                    Duration::from_secs(2),
                    write.call(&pool, claimed.identity()),
                )
                .await
                .unwrap_or_else(|_| panic!("{write:?} waited on an unreadable lease at {expiry}")),
                OWNER_MISMATCH,
                &format!("{write:?} at {expiry}"),
            );
        }
        holder.rollback().await.expect("release queue lock");
        assert_refused(old, RELEASE_NOT_APPLICABLE, "previous generation");
        let Err(Error::QueryError(error)) = exact else {
            panic!("expected a decode error for {expiry}");
        };
        assert_eq!(
            error.lease_decode_error(),
            Some(JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::LeaseExpiresAt,
            }),
            "{expiry}"
        );
        assert_eq!(durable_state(&pool, id).await, before);
    }

    sqlx::query("UPDATE job_queue SET lease_expires_at = TIMESTAMPTZ '262142-12-31 23:59:59.999999+00' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .expect("seed last decodable microsecond");
    release_unstarted_job_claim(&pool, claimed.identity(), "RELEASE", 0)
        .await
        .expect("the last decodable expiry grants a live release");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn expiry_after_failure_lookup_refuses_retry_and_dead_letter_without_writes() {
    let (pool, database) = setup_ephemeral_pool("failure_write_expiry", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    for write in [Write::RetryableFailure, Write::TerminalFailure] {
        let id = support::enqueue_test_job(&pool, JOB_TYPE, None, &json!({})).await;
        let claimed = claim(&pool).await;
        for lease_seconds in [2, 8, 30] {
            let mut holder = pool.begin().await.expect("begin settlement blocker");
            sqlx::query(
                "UPDATE job_queue SET lease_expires_at = clock_timestamp() + make_interval(secs => $2) WHERE id = $1",
            )
            .bind(id)
            .bind(f64::from(lease_seconds))
            .execute(&pool)
            .await
            .expect("arm a live lease");
            // SHARE admits the lookup's ROW SHARE lock and blocks only the UPDATE.
            sqlx::query("LOCK TABLE job_queue IN SHARE MODE")
                .execute(&mut *holder)
                .await
                .expect("block the queue write");
            let writer = pool.clone();
            let current = claimed.clone();
            let mut task =
                tokio::spawn(async move { write.call(&writer, current.identity()).await });
            tokio::select! {
                early = &mut task => {
                    assert_refused(early.expect("join the early writer"), OWNER_MISMATCH, "early lookup");
                    let expired: bool = sqlx::query_scalar(
                        "SELECT lease_expires_at <= clock_timestamp() FROM job_queue WHERE id = $1",
                    )
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .expect("check early expiry");
                    assert!(expired && lease_seconds < 30, "live lookup never reached the queue write");
                    holder.rollback().await.expect("release blocker before retry");
                    continue;
                }
                observed = tokio::time::timeout(Duration::from_secs(40), wait_for_failure_update(&pool)) => {
                    observed.expect("wait for the failure UPDATE");
                }
            }
            let before = durable_state(&pool, id).await;
            sqlx::query(
                "SELECT pg_sleep(GREATEST(0, EXTRACT(EPOCH FROM lease_expires_at - clock_timestamp()))::float8)
                 FROM job_queue WHERE id = $1",
            )
            .bind(id)
            .execute(&pool)
            .await
            .expect("wait until the held write crosses expiry");
            holder.rollback().await.expect("allow the failure write");
            assert_refused(
                task.await.expect("join the writer"),
                OWNER_MISMATCH,
                "expiry at failure write",
            );
            assert_eq!(durable_state(&pool, id).await, before);
            break;
        }
    }
    teardown_ephemeral_pool(pool, database).await;
}

async fn wait_for_failure_update(pool: &DbPool) {
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM pg_locks
                WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
                  AND relation = 'job_queue'::regclass
                  AND mode = 'RowExclusiveLock' AND NOT granted
             )",
        )
        .fetch_one(pool)
        .await
        .expect("inspect blocked queue writes");
        if waiting {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
