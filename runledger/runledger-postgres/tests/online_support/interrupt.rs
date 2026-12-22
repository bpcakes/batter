use std::time::Duration;

use sqlx::{AssertSqlSafe, PgPool};

use super::hold_writer_lock;

type BuildOutcome = (
    Result<sqlx::postgres::PgQueryResult, sqlx::Error>,
    Result<(), sqlx::Error>,
);

struct AbortOnDrop(Option<tokio::task::JoinHandle<BuildOutcome>>);

impl AbortOnDrop {
    fn handle(&mut self) -> &mut tokio::task::JoinHandle<BuildOutcome> {
        self.0.as_mut().expect("active build handle")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }

    async fn abort_and_join(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

async fn waiting_build_index(
    conn: &mut sqlx::PgConnection,
    backend: i32,
) -> Result<Option<i64>, sqlx::Error> {
    // PostgreSQL caches pg_stat_* per transaction; clear the snapshot so each
    // poll on `writer` reads live progress.
    sqlx::query("SELECT pg_catalog.pg_stat_clear_snapshot()")
        .execute(&mut *conn)
        .await?;
    sqlx::query_scalar(
        "SELECT index_relid::bigint
         FROM pg_catalog.pg_stat_progress_create_index
         WHERE pid = $1
           AND datid = (SELECT oid FROM pg_catalog.pg_database
                        WHERE datname = pg_catalog.current_database())
           AND command = 'CREATE INDEX CONCURRENTLY'
           AND relid = 'job_queue'::regclass
           AND phase LIKE 'waiting for%'
           AND index_relid IS NOT NULL
           AND index_relid <> 0::oid",
    )
    .bind(backend)
    .fetch_optional(conn)
    .await
}

async fn wait_for_builder_wait(
    writer: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    backend: i32,
    build: &mut AbortOnDrop,
) -> Result<i64, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match waiting_build_index(&mut *writer, backend).await {
            Ok(Some(index_oid)) => return Ok(index_oid),
            Ok(None) => {}
            Err(error) => return Err(format!("progress view failed for pid {backend}: {error}")),
        }
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            if build.handle().is_finished() {
                let outcome = build.handle().await;
                build.disarm();
                return Err(format!(
                    "build finished before waiting for its writer: {outcome:?}"
                ));
            }
            return Err(format!(
                "timed out waiting for the build (pid {backend}) to wait for its writer"
            ));
        };
        tokio::select! {
            biased;
            outcome = build.handle() => {
                build.disarm();
                return Err(format!("build finished before waiting for its writer: {outcome:?}"));
            }
            () = tokio::time::sleep(remaining.min(Duration::from_millis(20))) => {}
        }
    }
}

async fn cancel_and_join_build(
    writer: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    backend: i32,
    build: &mut AbortOnDrop,
) -> Result<BuildOutcome, String> {
    let canceled: bool = sqlx::query_scalar("SELECT pg_catalog.pg_cancel_backend($1)")
        .bind(backend)
        .fetch_one(&mut **writer)
        .await
        .map_err(|error| format!("cancel build (pid {backend}) failed: {error}"))?;
    if !canceled {
        return Err(format!("pg_cancel_backend({backend}) returned false"));
    }
    match tokio::time::timeout(Duration::from_secs(10), build.handle()).await {
        Ok(Ok(outcome)) => {
            build.disarm();
            Ok(outcome)
        }
        Ok(Err(error)) => {
            build.disarm();
            Err(format!("join build (pid {backend}) failed: {error}"))
        }
        Err(_) => Err(format!(
            "timed out waiting for canceled build (pid {backend}) to stop"
        )),
    }
}

async fn cleanup_and_panic(
    mut writer: sqlx::Transaction<'static, sqlx::Postgres>,
    mut build: AbortOnDrop,
    backend: i32,
    message: String,
) -> ! {
    if build.0.is_some() {
        let _ = sqlx::query("SELECT pg_catalog.pg_cancel_backend($1)")
            .bind(backend)
            .execute(&mut *writer)
            .await;
        build.abort_and_join().await;
    }
    let _ = writer.rollback().await;
    panic!("{message}");
}

pub async fn interrupt_build(pool: &PgPool, statement: &str) {
    let mut writer = hold_writer_lock(pool).await;
    let mut builder = pool.acquire().await.expect("builder connection");
    builder.close_on_drop();
    let backend: i32 = sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(&mut *builder)
        .await
        .expect("builder backend");
    let statement = AssertSqlSafe(statement.to_owned());
    // Declared after `writer` so an early drop aborts the builder task before
    // rolling back the writer transaction.
    let mut build = AbortOnDrop(Some(tokio::spawn(async move {
        let result = sqlx::raw_sql(statement).execute(&mut *builder).await;
        let close = builder.close().await;
        (result, close)
    })));
    // PostgreSQL commits the INVALID index before it waits for writers, so
    // canceling during that wait always leaves the index behind. Probing and
    // canceling on `writer` keeps concurrent pool demand at two connections.
    let index_oid = match wait_for_builder_wait(&mut writer, backend, &mut build).await {
        Ok(index_oid) => index_oid,
        Err(message) => cleanup_and_panic(writer, build, backend, message).await,
    };
    let (result, close) = match cancel_and_join_build(&mut writer, backend, &mut build).await {
        Ok(outcome) => outcome,
        Err(message) => cleanup_and_panic(writer, build, backend, message).await,
    };
    writer.rollback().await.expect("release writer");
    let error = result.expect_err("the canceled build must fail");
    assert_eq!(
        error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("57014"),
        "expected query_canceled, got {error}"
    );
    close.expect("retire interrupted builder");
    let valid: Option<bool> = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_catalog.pg_index WHERE indexrelid = $1::bigint::oid",
    )
    .bind(index_oid)
    .fetch_optional(pool)
    .await
    .expect("verify interrupted index");
    assert_eq!(
        valid,
        Some(false),
        "interrupted build must leave an INVALID index (oid {index_oid})"
    );
}
