//! A submission whose session is lost before COMMIT, through HTTP: the
//! runner's never-submitted outcome becomes 503 `submission_not_committed`.
//! The response speaks for that attempt only: nothing of it commits, and a
//! command an earlier attempt committed under the same key stays committed
//! and reachable through the advertised path, even for a dot-only key.
use super::ProbeResult;
use super::delivery::{TOKEN_A, assert_code, envelope_request, prepare_commands};
use axum::http::{Method, StatusCode};
use batter_example_reference_service::http::InProcessRequestClient;
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool};
use std::{fmt, time::Duration};
use tokio::time::Instant;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const KEY: &str = "command-lost-session";
const COMMAND: &str = r#"{
    "expected_generation": 1,
    "idempotency_key": "command-lost-session",
    "payload": {"primary": 7}
}"#;

// A dot-only key: URL clients drop `..` as a path segment, so the advertised
// path must carry it in a form they keep.
const REPLAYED_KEY: &str = "..";
const REPLAYED_PATH: &str = "/delivery-commands/~..";
const REPLAYED_COMMAND: &str = r#"{
    "expected_generation": 1,
    "idempotency_key": "..",
    "payload": {"primary": 8}
}"#;

const ATTEMPT_ONLY: &str = "this attempt committed nothing; an earlier attempt with this key may \
                            have; submit again with the same idempotency key or query the retained key";

pub async fn lost_session_is_not_committed(pool: PgPool) -> ProbeResult {
    let fixture = prepare_commands(pool).await?;
    let result = async {
        let (status, body) = lost_submission(
            &fixture.pool,
            &fixture.app_a,
            fixture.record_a,
            Hold::RecordRow,
            COMMAND,
        )
        .await?;
        assert_not_committed(
            status,
            &body,
            KEY,
            "/delivery-commands/command-lost-session",
        );
        assert_eq!(
            retained(&fixture.pool, KEY).await?,
            0,
            "the lost submission committed nothing"
        );
        Ok(())
    }
    .await;
    fixture.pool.close().await;
    result
}

pub async fn replayed_key_lost_session_speaks_for_the_attempt(pool: PgPool) -> ProbeResult {
    let fixture = prepare_commands(pool).await?;
    let result = async {
        let path = format!("/records/{}/deliveries", fixture.record_a);
        let (status, accepted) = envelope_request(
            &fixture.app_a,
            Method::POST,
            &path,
            TOKEN_A,
            Some(REPLAYED_COMMAND),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "unexpected response: {accepted}"
        );
        let delivery = accepted["delivery"]["delivery_id"].clone();
        let (status, body) = lost_submission(
            &fixture.pool,
            &fixture.app_a,
            fixture.record_a,
            Hold::CommandInserts,
            REPLAYED_COMMAND,
        )
        .await?;
        assert_not_committed(status, &body, REPLAYED_KEY, REPLAYED_PATH);
        assert_eq!(
            retained(&fixture.pool, REPLAYED_KEY).await?,
            1,
            "the earlier attempt's command stays committed"
        );
        let reconciliation = body["reconciliation_path"]
            .as_str()
            .ok_or("the response names no reconciliation path")?;
        let (status, by_key) =
            envelope_request(&fixture.app_a, Method::GET, reconciliation, TOKEN_A, None).await?;
        assert_eq!(status, StatusCode::OK, "unexpected response: {by_key}");
        assert_eq!(by_key["delivery"]["delivery_id"], delivery);
        Ok(())
    }
    .await;
    fixture.pool.close().await;
    result
}

// What keeps the submission waiting inside its transaction.
#[derive(Clone, Copy, Debug)]
enum Hold {
    // The record row: the submission's `FOR UPDATE` waits after its first
    // write.
    RecordRow,
    // The command table's inserts: an attempt with a committed key waits at
    // its idempotent insert, before it could replay the command.
    CommandInserts,
}

impl Hold {
    const fn blocked_table(self) -> &'static str {
        match self {
            Self::RecordRow => "reference_records",
            Self::CommandInserts => "reference_delivery_commands",
        }
    }
}

// Submit `command` while `hold` keeps it waiting, and end the waiting backend.
async fn lost_submission(
    pool: &PgPool,
    app: &InProcessRequestClient,
    record: Uuid,
    hold: Hold,
    command: &str,
) -> TestResult<(StatusCode, Value)> {
    // The same login as the service, so it may end the service's backend.
    let options = pool.connect_options().as_ref().clone();
    let mut control = PgConnection::connect_with(&options).await?;
    let mut holder = pool.begin().await?;
    let held = async {
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await?;
        match hold {
            Hold::RecordRow => {
                sqlx::query("SELECT 1 FROM reference_records WHERE id = $1 FOR UPDATE")
                    .bind(record)
                    .execute(&mut *holder)
                    .await?;
            }
            Hold::CommandInserts => {
                sqlx::query("LOCK TABLE reference_delivery_commands IN SHARE MODE")
                    .execute(&mut *holder)
                    .await?;
            }
        }
        Ok::<i32, sqlx::Error>(holder_pid)
    }
    .await;
    let (submitted, ended) = match held {
        Ok(holder_pid) => {
            let path = format!("/records/{record}/deliveries");
            tokio::join!(
                envelope_request(app, Method::POST, &path, TOKEN_A, Some(command)),
                end_waiting_backend(&mut control, holder_pid, hold.blocked_table()),
            )
        }
        Err(error) => (Err(error.into()), Ok(())),
    };
    let released = holder.rollback().await.map_err(Into::into);
    let closed = control.close().await.map_err(Into::into);
    retained_failures(submitted, [ended, released, closed])
}

// Every failure of one probe step, so a failed check never hides a failed
// teardown, or the other way round. Formatting gives only the count, since a
// retained native error can carry database contents; the first failure is the
// source, and every one stays in the field.
struct Failures(Vec<Box<dyn std::error::Error + Send + Sync>>);

impl fmt::Display for Failures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} probe failures retained", self.0.len())
    }
}

impl fmt::Debug for Failures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Failures({})", self.0.len())
    }
}

impl std::error::Error for Failures {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        let primary: &(dyn std::error::Error + Send + Sync + 'static) = self.0.first()?.as_ref();
        Some(primary)
    }
}

fn retained_failures<T>(primary: TestResult<T>, teardown: [TestResult; 3]) -> TestResult<T> {
    let mut failures: Vec<_> = teardown.into_iter().filter_map(Result::err).collect();
    match primary {
        Ok(value) if failures.is_empty() => Ok(value),
        Ok(_) => Err(Box::new(Failures(failures))),
        Err(error) => {
            failures.insert(0, error);
            Err(Box::new(Failures(failures)))
        }
    }
}

fn assert_not_committed(status: StatusCode, body: &Value, key: &str, path: &str) {
    assert_code(
        status,
        body,
        StatusCode::SERVICE_UNAVAILABLE,
        "submission_not_committed",
    );
    assert_eq!(body["outcome"], "not_committed");
    assert_eq!(body["idempotency_key"], key);
    assert_eq!(body["reconciliation_path"], path);
    assert_eq!(body["message"], ATTEMPT_ONLY);
}

async fn retained(pool: &PgPool, key: &str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM reference_delivery_commands WHERE idempotency_key = $1",
    )
    .bind(key)
    .fetch_one(pool)
    .await?)
}

// End the one submission backend blocked by `holder_pid` on `blocked_table`.
async fn end_waiting_backend(
    control: &mut PgConnection,
    holder_pid: i32,
    blocked_table: &str,
) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let waiting: Vec<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'
                AND pid <> pg_backend_pid()
                AND $1 = ANY(pg_blocking_pids(pid))
                AND strpos(query, $2) > 0",
        )
        .bind(holder_pid)
        .bind(blocked_table)
        .fetch_all(&mut *control)
        .await?;
        match waiting.as_slice() {
            [pid] => {
                let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
                    .bind(*pid)
                    .fetch_one(&mut *control)
                    .await?;
                return if ended {
                    Ok(())
                } else {
                    Err("backend termination was refused".into())
                };
            }
            [] => {}
            _ => return Err("multiple backends waited on the held lock".into()),
        }
        if Instant::now() >= deadline {
            return Err("the submission never waited on the held lock".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
