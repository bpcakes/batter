//! A submission whose session is lost before COMMIT, through HTTP: the
//! runner's never-submitted outcome becomes 503 `submission_not_committed`,
//! and nothing of the submission commits.
use super::ProbeResult;
use super::delivery::{TOKEN_A, assert_code, envelope_request, prepare_commands};
use axum::http::{Method, StatusCode};
use sqlx::{Connection, PgConnection, PgPool};
use std::time::Duration;
use tokio::time::Instant;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const KEY: &str = "command-lost-session";
const COMMAND: &str = r#"{
    "expected_generation": 1,
    "idempotency_key": "command-lost-session",
    "payload": {"primary": 7}
}"#;

pub async fn lost_session_is_not_committed(pool: PgPool) -> ProbeResult {
    let fixture = prepare_commands(pool).await?;
    // The same login as the service, so it may end the service's backend.
    let options = fixture.pool.connect_options().as_ref().clone();
    let mut control = PgConnection::connect_with(&options).await?;
    // Hold the record row: the submission's `FOR UPDATE` waits inside its
    // transaction, after its first write, until its backend is ended.
    let mut holder = fixture.pool.begin().await?;
    sqlx::query("SELECT 1 FROM reference_records WHERE id = $1 FOR UPDATE")
        .bind(fixture.record_a)
        .execute(&mut *holder)
        .await?;
    let path = format!("/records/{}/deliveries", fixture.record_a);
    let (submitted, ended) = tokio::join!(
        envelope_request(&fixture.app_a, Method::POST, &path, TOKEN_A, Some(COMMAND)),
        end_waiting_backend(&mut control),
    );
    let released = holder.rollback().await;
    let closed = control.close().await;
    ended?;
    released?;
    closed?;
    let (status, body) = submitted?;
    assert_code(
        status,
        &body,
        StatusCode::SERVICE_UNAVAILABLE,
        "submission_not_committed",
    );
    assert_eq!(body["outcome"], "not_committed");
    assert_eq!(body["idempotency_key"], KEY);
    let retained: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM reference_delivery_commands WHERE idempotency_key = $1",
    )
    .bind(KEY)
    .fetch_one(&fixture.pool)
    .await?;
    assert_eq!(retained, 0, "the lost submission committed nothing");
    Ok(())
}

// End the one backend of this database that waits on a lock.
async fn end_waiting_backend(control: &mut PgConnection) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let waiting: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'
                AND pid <> pg_backend_pid()",
        )
        .fetch_optional(&mut *control)
        .await?;
        if let Some(pid) = waiting {
            let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
                .bind(pid)
                .fetch_one(&mut *control)
                .await?;
            return if ended {
                Ok(())
            } else {
                Err("backend termination was refused".into())
            };
        }
        if Instant::now() >= deadline {
            return Err("the submission never waited on the held record".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
