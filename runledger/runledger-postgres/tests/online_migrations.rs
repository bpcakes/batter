mod online_compatibility;
mod online_identity;
mod online_indexes;
mod online_preparation;
mod online_support;
mod support;

#[tokio::test]
async fn interrupt_build_isolates_its_own_builder_on_a_two_connection_pool() {
    let harness = online_support::Harness::fresh("online_interrupt_isolated").await;
    support::migrate_profiled(&harness.pool)
        .await
        .expect("canonical schema");
    sqlx::raw_sql("DROP INDEX idx_job_queue_created_id")
        .execute(&harness.pool)
        .await
        .expect("remove canonical index");
    let other_writer = online_support::hold_writer_lock(&harness.pool).await;
    let mut other_conn = harness.pool.acquire().await.expect("other builder");
    other_conn.close_on_drop();
    let other_pid: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *other_conn)
        .await
        .expect("other builder pid");
    let other_builder = tokio::spawn(async move {
        let result = sqlx::raw_sql("CREATE INDEX CONCURRENTLY other_waiting_idx ON job_queue (id)")
            .execute(&mut *other_conn)
            .await;
        other_conn.close().await.expect("close other builder");
        result
    });
    online_support::wait_for("competing build waiting for its writer", || {
        online_support::build_waits_for_writers(&harness.pool)
    })
    .await;
    let two_conn_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(harness.database.url())
        .await
        .expect("two-connection pool");
    let interrupt_pool = two_conn_pool.clone();
    let interrupt = tokio::spawn(async move {
        online_support::interrupt_build(
            &interrupt_pool,
            "CREATE INDEX CONCURRENTLY idx_job_queue_created_id
             ON job_queue (created_at DESC, id DESC)",
        )
        .await;
    });
    online_support::wait_for(
        "second builder queued on ShareUpdateExclusiveLock",
        || async {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (
                SELECT 1 FROM pg_catalog.pg_locks
                WHERE database = (SELECT oid FROM pg_catalog.pg_database
                                  WHERE datname = pg_catalog.current_database())
                  AND locktype = 'relation'
                  AND relation = 'job_queue'::regclass
                  AND mode = 'ShareUpdateExclusiveLock'
                  AND NOT granted
             )",
            )
            .fetch_one(&harness.pool)
            .await
            .expect("lock queue")
        },
    )
    .await;
    assert!(
        !interrupt.is_finished(),
        "interrupt_build must not match another builder's wait phase"
    );
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT pg_catalog.pg_cancel_backend($1)")
            .bind(other_pid)
            .fetch_one(&harness.pool)
            .await
            .expect("cancel competing build")
    );
    let other_error = tokio::time::timeout(std::time::Duration::from_secs(10), other_builder)
        .await
        .expect("competing build stops")
        .expect("competing builder task")
        .expect_err("canceled competing build must fail");
    assert_eq!(
        other_error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("57014")
    );
    other_writer
        .rollback()
        .await
        .expect("release competing writer");
    tokio::time::timeout(std::time::Duration::from_secs(10), interrupt)
        .await
        .expect("interrupt_build completes once its own builder waits")
        .expect("interrupt_build task");
    let catalog = online_support::index_catalog(&harness.pool).await;
    assert!(matches!(
        catalog.get("idx_job_queue_created_id"),
        Some((_, false))
    ));
    assert!(matches!(catalog.get("other_waiting_idx"), Some((_, false))));
    two_conn_pool.close().await;
    harness.teardown().await;
}

#[tokio::test]
async fn interrupt_build_surfaces_early_builder_failure_promptly() {
    let harness = online_support::Harness::fresh("online_interrupt_early_error").await;
    support::migrate_profiled(&harness.pool)
        .await
        .expect("canonical schema");
    let pool = harness.pool.clone();
    let task = tokio::spawn(async move {
        online_support::interrupt_build(
            &pool,
            "CREATE INDEX CONCURRENTLY idx_job_queue_created_id
             ON job_queue (created_at DESC, id DESC)",
        )
        .await;
    });
    let join_error = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("early builder failure must not wait for the progress timeout")
        .expect_err("duplicate index build must panic");
    let payload = join_error.into_panic();
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("build finished before waiting for its writer")
            && message.contains("42P07"),
        "unexpected panic message: {message}"
    );
    let held_locks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_locks
         WHERE database = (SELECT oid FROM pg_catalog.pg_database
                           WHERE datname = pg_catalog.current_database())
           AND locktype = 'relation'
           AND relation = 'job_queue'::regclass",
    )
    .fetch_one(&harness.pool)
    .await
    .expect("remaining locks");
    assert_eq!(
        held_locks, 0,
        "writer lock must be released on early failure"
    );
    harness.teardown().await;
}
