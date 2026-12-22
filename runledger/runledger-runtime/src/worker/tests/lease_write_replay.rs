use runledger_postgres::Error;
use sqlx::postgres::PgConnectOptions;
use tokio::net::{TcpListener, TcpStream};

use super::*;

const JOB: JobType<'static> = JobType::new("jobs.test.lease_write_replay");
const WORKER: &str = "worker-lease-write-replay";

struct GatedHandler {
    finish: Arc<Notify>,
    dead_letters: Arc<AtomicUsize>,
    outcome: Result<JobCompletion, JobFailure>,
}

#[async_trait::async_trait]
impl JobHandler for GatedHandler {
    fn job_type(&self) -> JobType<'static> {
        JOB
    }

    async fn execute(&self, _: JobContext, _: Value) -> Result<JobCompletion, JobFailure> {
        self.finish.notified().await;
        self.outcome.clone()
    }

    async fn on_dead_letter(&self, _: JobContext, _: Value, _: JobDeadLetterInfo) {
        self.dead_letters.fetch_add(1, Ordering::SeqCst);
    }
}

struct Running {
    job_id: uuid::Uuid,
    worker_pool: PgPool,
    observer: RecordingObserver,
    finish: Arc<Notify>,
    dead_letters: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Running {
    async fn start(
        pool: &PgPool,
        database_url: &str,
        lease_ttl_seconds: i32,
        outcome: Result<JobCompletion, JobFailure>,
    ) -> Self {
        let worker_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(database_url)
            .await
            .expect("connect worker pool");
        let (job_id, job) = enqueue_and_claim_job_with_lease_ttl(
            pool,
            JOB,
            2,
            json!({}),
            WORKER,
            lease_ttl_seconds,
        )
        .await;
        let finish = Arc::new(Notify::new());
        let dead_letters = Arc::new(AtomicUsize::new(0));
        let observer = RecordingObserver::default();
        let mut registry = JobRegistry::new();
        registry.register(GatedHandler {
            finish: finish.clone(),
            dead_letters: dead_letters.clone(),
            outcome,
        });
        let task = tokio::spawn(process_claimed_job_with_observer(
            worker_pool.clone(),
            Arc::new(registry),
            job,
            lease_ttl_seconds,
            observer.lifecycle_observers(),
        ));
        wait_for_observer_count(|| observer.running().len(), 1, Duration::from_secs(5)).await;
        Self {
            job_id,
            worker_pool,
            observer,
            finish,
            dead_letters,
            task,
        }
    }

    async fn join(&mut self) {
        await_spawned_task(
            &mut self.task,
            Duration::from_secs(10),
            "job did not finish in time",
            "job task should not panic",
        )
        .await;
        self.worker_pool.close().await;
    }

    async fn finish(&mut self) {
        self.finish.notify_one();
        self.join().await;
    }
}

// New connections reach a listener that hangs up, so every write fails at once and is counted.
struct Outage {
    pool: PgPool,
    database: PgConnectOptions,
    listener: TcpListener,
}

impl Outage {
    async fn begin(pool: &PgPool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind outage");
        let port = listener.local_addr().expect("outage address").port();
        let database = pool.connect_options().as_ref().clone();
        pool.set_connect_options(database.clone().host("127.0.0.1").port(port));
        let connection = pool.acquire().await.expect("worker connection");
        connection.close().await.expect("close worker connection");
        Self {
            pool: pool.clone(),
            database,
            listener,
        }
    }

    async fn next_attempt(&self) -> TcpStream {
        timeout(Duration::from_secs(5), self.listener.accept())
            .await
            .expect("the write should be attempted again")
            .expect("accept attempt")
            .0
    }

    async fn end_at_next_attempt(self) {
        let refused = self.next_attempt().await;
        self.pool.set_connect_options(self.database);
        drop(refused);
    }

    async fn outlast(self, job: impl Future<Output = ()>) {
        tokio::select! {
            () = job => {}
            () = async { loop { drop(self.next_attempt().await); } } => {}
        }
    }
}

async fn count_events(pool: &PgPool, job_id: uuid::Uuid, event: JobEventType) -> usize {
    list_job_events(pool, None, job_id, 50, None)
        .await
        .expect("list events")
        .iter()
        .filter(|stored| stored.event_type == event)
        .count()
}

async fn fail_first_two_writes(pool: &PgPool, event: JobEventType, sqlstate: &str, timing: &str) {
    let event = event.as_db_value();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SEQUENCE IF NOT EXISTS completion_tries;
         ALTER SEQUENCE completion_tries RESTART;
         DROP TRIGGER IF EXISTS fail_completion ON job_events;
         CREATE OR REPLACE FUNCTION fail_completion() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('completion_tries') < 3 THEN
                 RAISE EXCEPTION 'injected' USING ERRCODE = '{sqlstate}';
             END IF;
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER fail_completion AFTER INSERT ON job_events
         {timing} FOR EACH ROW WHEN (NEW.event_type = '{event}')
         EXECUTE FUNCTION fail_completion();"
    )))
    .execute(pool)
    .await
    .expect("inject completion failures");
}

async fn completion_tries(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT last_value FROM completion_tries")
        .fetch_one(pool)
        .await
        .expect("read completion tries")
}

#[tokio::test]
async fn a_rolled_back_completion_is_replayed_and_recorded_once() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_completion_replay", 8).await;
    let success = Ok(JobCompletion::success());
    let continuation = JobCompletion::continue_after(Duration::from_secs(3_600));
    let terminal = JobFailure::terminal("job.test.terminal", "terminal");
    let retryable = JobFailure::retryable("job.test.retry", "retry");
    for (sqlstate, outcome, event) in [
        ("55P03", success.clone(), JobEventType::Succeeded),
        ("57014", success, JobEventType::Succeeded),
        ("40001", Ok(continuation.clone()), JobEventType::Requeued),
        ("40P01", Ok(continuation), JobEventType::Requeued),
        (
            "25P03",
            Err(retryable.clone()),
            JobEventType::RetryScheduled,
        ),
        ("25P04", Err(terminal.clone()), JobEventType::DeadLettered),
        ("57P01", Err(terminal), JobEventType::DeadLettered),
        ("57P02", Err(retryable), JobEventType::RetryScheduled),
    ] {
        fail_first_two_writes(&pool, event, sqlstate, "NOT DEFERRABLE").await;
        let mut running = Running::start(&pool, database.url(), 30, outcome).await;
        running.finish().await;

        assert_eq!(completion_tries(&pool).await, 3, "{sqlstate}");
        assert_eq!(count_events(&pool, running.job_id, event).await, 1);
        let observer = &running.observer;
        let reported =
            || observer.succeeded().len() + observer.continued().len() + observer.failed().len();
        wait_for_observer_count(reported, 1, Duration::from_secs(1)).await;
        assert_eq!(reported(), 1, "{sqlstate}");
        assert!(observer.persist_failed().is_empty(), "{sqlstate}");
        assert_eq!(
            running.dead_letters.load(Ordering::SeqCst),
            usize::from(event == JobEventType::DeadLettered),
            "{sqlstate}"
        );
    }
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_completion_that_cannot_pass_or_may_have_landed_is_tried_once() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_completion_no_replay", 8).await;
    for (sqlstate, timing) in [
        ("23514", "NOT DEFERRABLE"),
        ("P0001", "NOT DEFERRABLE"),
        ("40001", "DEFERRABLE INITIALLY DEFERRED"),
    ] {
        fail_first_two_writes(&pool, JobEventType::Succeeded, sqlstate, timing).await;
        let mut running =
            Running::start(&pool, database.url(), 30, Ok(JobCompletion::success())).await;
        running.finish().await;

        assert_eq!(completion_tries(&pool).await, 1, "{sqlstate} {timing}");
        let persist_failed = || running.observer.persist_failed().len();
        wait_for_observer_count(persist_failed, 1, Duration::from_secs(1)).await;
    }
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_completion_outlasts_an_outage_shorter_than_the_lease() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_completion_outage", 8).await;
    let mut running = Running::start(&pool, database.url(), 30, Ok(JobCompletion::success())).await;
    let outage = Outage::begin(&running.worker_pool).await;
    tokio::join!(running.finish(), async {
        drop(outage.next_attempt().await);
        outage.end_at_next_attempt().await;
    });
    let job = persisted_job(&pool, running.job_id).await;
    assert_eq!(job.status, JobStatus::Succeeded);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_replayed_completion_loses_to_a_new_lease_owner() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_completion_takeover", 8).await;
    let mut running = Running::start(&pool, database.url(), 30, Ok(JobCompletion::success())).await;
    let job_id = running.job_id;
    let outage = Outage::begin(&running.worker_pool).await;
    tokio::join!(running.finish(), async {
        drop(outage.next_attempt().await);
        sqlx::query("UPDATE job_queue SET worker_id = 'replacement' WHERE id = $1")
            .bind(job_id)
            .execute(&pool)
            .await
            .expect("replace lease owner");
        outage.end_at_next_attempt().await;
    });
    let lease_lost = || running.observer.lease_lost().len();
    wait_for_observer_count(lease_lost, 1, Duration::from_secs(1)).await;
    let job = persisted_job(&pool, job_id).await;
    assert_eq!(job.status, JobStatus::Leased);
    assert_eq!(job.worker_id.as_deref(), Some("replacement"));
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn completion_replay_ends_once_the_lease_cannot_be_held() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_completion_expiry", 8).await;
    let mut running = Running::start(&pool, database.url(), 3, Ok(JobCompletion::success())).await;
    let outage = Outage::begin(&running.worker_pool).await;
    outage.outlast(running.finish()).await;
    let persist_failed = || running.observer.persist_failed().len();
    wait_for_observer_count(persist_failed, 1, Duration::from_secs(1)).await;
    let job = persisted_job(&pool, running.job_id).await;
    assert_eq!(job.status, JobStatus::Leased);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_heartbeat_outlasts_an_outage_shorter_than_its_budget() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_heartbeat_outage", 8).await;
    let mut running = Running::start(&pool, database.url(), 6, Ok(JobCompletion::success())).await;
    let outage = Outage::begin(&running.worker_pool).await;
    drop(outage.next_attempt().await);
    outage.end_at_next_attempt().await;
    running.finish().await;
    let job = persisted_job(&pool, running.job_id).await;
    assert_eq!(job.status, JobStatus::Succeeded);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn an_outage_longer_than_the_heartbeat_budget_aborts_while_the_lease_is_live() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_heartbeat_abort", 8).await;
    let mut running = Running::start(&pool, database.url(), 6, Ok(JobCompletion::success())).await;
    let outage = Outage::begin(&running.worker_pool).await;
    outage.outlast(running.join()).await;
    let stopped_at = database_now(&pool).await;
    let job = persisted_job(&pool, running.job_id).await;
    assert!(job.lease_expires_at.expect("lease expiry") > stopped_at);
    let lease_lost = || running.observer.lease_lost().len();
    wait_for_observer_count(lease_lost, 1, Duration::from_secs(1)).await;
    let failure = &running.observer.lease_lost()[0].failure;
    assert_eq!(failure.code, "job.lease_maintenance_failed");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn without_a_sqlstate_only_a_lost_connection_on_an_open_pool_is_replayed() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .expect("lazy pool");
    let output = json!("\0");
    let update = JobCompletionUpdate {
        progress_done: None,
        progress_total: None,
        checkpoint: None,
        output: Some(&output),
    };
    let invalid_json = complete_job_success(&pool, uuid::Uuid::nil(), 1, 1, WORKER, Some(&update))
        .await
        .expect_err("output is rejected before any connection");
    assert_eq!(query_error_code(&invalid_json), Some("job.invalid_json"));
    let reset = sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into());

    for (error, replayed) in [
        (Error::from_query_sqlx(reset), true),
        (Error::from_query_sqlx(sqlx::Error::RowNotFound), false),
        (invalid_json, false),
    ] {
        assert_eq!(is_transient_rollback(&error, &pool), replayed, "{error:?}");
    }
    let no_connection = Error::ConnectionError("refused".to_owned());
    assert!(is_transient_rollback(&no_connection, &pool));
    pool.close().await;
    assert!(!is_transient_rollback(&no_connection, &pool));
}
