use runledger_runtime::RuntimeLoopExit;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant, sleep, timeout};

pub(super) async fn install(pool: &PgPool, trigger: &str) -> (Transaction<'static, Postgres>, i32) {
    sqlx::raw_sql(
        "CREATE SEQUENCE test_pass_count;
         CREATE FUNCTION test_gate_pass() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('test_pass_count') = 4 THEN
                 PERFORM pg_advisory_xact_lock(871239);
             END IF;
             RETURN NEW;
         END $$;",
    )
    .execute(pool)
    .await
    .expect("install fourth-pass gate");
    sqlx::raw_sql(sqlx::AssertSqlSafe(trigger.to_owned()))
        .execute(pool)
        .await
        .expect("install pass trigger");
    let mut gate = pool.begin().await.expect("gate transaction");
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("gate backend");
    sqlx::query("SELECT pg_advisory_xact_lock(871239)")
        .execute(&mut *gate)
        .await
        .expect("hold pass gate");
    (gate, pid)
}

pub(super) async fn wait(pool: &PgPool, blocker: i32) {
    timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event = 'advisory'
                   AND $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await
            .expect("observe the fourth pass at its gate");
            if blocked {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fourth pass reaches its gate");
}

pub(super) async fn wait_until<F, Fut>(what: &str, within: Duration, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + within;
    while !condition().await {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        sleep(Duration::from_millis(10)).await;
    }
}

pub(super) async fn stop(shutdown: watch::Sender<bool>, task: JoinHandle<RuntimeLoopExit>) {
    shutdown.send(true).expect("loop receives shutdown");
    assert_stopped(task).await;
}

pub(super) async fn stop_at_gate(
    shutdown: watch::Sender<bool>,
    task: JoinHandle<RuntimeLoopExit>,
    gate: Transaction<'static, Postgres>,
) {
    shutdown
        .send(true)
        .expect("request stop while pass four is held");
    gate.rollback().await.expect("release pass four");
    assert_stopped(task).await;
}

async fn assert_stopped(task: JoinHandle<RuntimeLoopExit>) {
    let exit = timeout(Duration::from_secs(5), task)
        .await
        .expect("loop returns within one pass of shutdown")
        .expect("loop task joins");
    assert_eq!(exit, RuntimeLoopExit::Shutdown);
}
