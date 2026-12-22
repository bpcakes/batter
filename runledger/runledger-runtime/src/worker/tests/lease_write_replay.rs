use std::borrow::Cow;
use std::fmt;

use runledger_postgres::Error;
use sqlx::error::{DatabaseError, ErrorKind};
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
    let initial_expiry = persisted_job(&pool, running.job_id)
        .await
        .lease_expires_at
        .expect("initial lease expiry");
    let outage = Outage::begin(&running.worker_pool).await;
    drop(outage.next_attempt().await);
    outage.end_at_next_attempt().await;

    let deadline = Instant::now() + Duration::from_secs(4);
    while count_events(&pool, running.job_id, JobEventType::Heartbeat).await == 0 {
        assert!(
            Instant::now() < deadline,
            "heartbeat did not commit after outage ended"
        );
        sleep(Duration::from_millis(25)).await;
    }
    let renewed_expiry = persisted_job(&pool, running.job_id)
        .await
        .lease_expires_at
        .expect("renewed lease expiry");
    assert!(renewed_expiry > initial_expiry);

    running.finish().await;
    let job = persisted_job(&pool, running.job_id).await;
    assert_eq!(job.status, JobStatus::Succeeded);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn delayed_start_heartbeat_outage_still_aborts_before_lease_expiry() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_delayed_heartbeat_abort", 8).await;
    sqlx::raw_sql(
        "CREATE OR REPLACE FUNCTION fail_heartbeat() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             RAISE EXCEPTION 'injected' USING ERRCODE = '57P01';
         END $$;
         CREATE CONSTRAINT TRIGGER fail_heartbeat AFTER INSERT ON job_events
         NOT DEFERRABLE FOR EACH ROW WHEN (NEW.event_type = 'HEARTBEAT')
         EXECUTE FUNCTION fail_heartbeat();",
    )
    .execute(&pool)
    .await
    .expect("inject transient heartbeat rollback");

    let worker_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.url())
        .await
        .expect("connect worker pool");
    let (job_id, job) =
        enqueue_and_claim_job_with_lease_ttl(&pool, JOB, 2, json!({}), WORKER, 6).await;

    let mut lock_tx = pool.begin().await.expect("begin startup delay lock");
    sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
        .bind(job_id)
        .fetch_one(&mut *lock_tx)
        .await
        .expect("lock job row during startup");

    let finish = Arc::new(Notify::new());
    let observer = RecordingObserver::default();
    let mut registry = JobRegistry::new();
    registry.register(GatedHandler {
        finish: finish.clone(),
        dead_letters: Arc::new(AtomicUsize::new(0)),
        outcome: Ok(JobCompletion::success()),
    });
    let mut task = tokio::spawn(process_claimed_job_with_observer(
        worker_pool.clone(),
        Arc::new(registry),
        job,
        6,
        observer.lifecycle_observers(),
    ));

    sleep(Duration::from_millis(2_500)).await;
    lock_tx
        .rollback()
        .await
        .expect("release startup delay lock");
    wait_for_observer_count(|| observer.running().len(), 1, Duration::from_secs(2)).await;

    await_spawned_task(
        &mut task,
        Duration::from_secs(5),
        "delayed-start job should abort before lease expiry",
        "job task should not panic",
    )
    .await;
    let stopped_at = database_now(&pool).await;
    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(
        count_events(&pool, job_id, JobEventType::Heartbeat).await,
        0
    );
    assert!(
        persisted.lease_expires_at.expect("lease expiry") > stopped_at,
        "handler must stop before durable lease expiry even after delayed startup"
    );
    wait_for_observer_count(|| observer.lease_lost().len(), 1, Duration::from_secs(1)).await;
    assert_eq!(
        observer.lease_lost()[0].failure.code,
        "job.lease_maintenance_failed"
    );

    worker_pool.close().await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn slow_claim_pool_acquisition_refreshes_lease_instead_of_aborting() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_slow_claim_refresh", 8).await;
    let (job_id, job) =
        enqueue_and_claim_job_with_lease_ttl(&pool, JOB, 1, json!({}), WORKER, 6).await;

    let finish = Arc::new(Notify::new());
    let observer = RecordingObserver::default();
    let mut registry = JobRegistry::new();
    registry.register(GatedHandler {
        finish: finish.clone(),
        dead_letters: Arc::new(AtomicUsize::new(0)),
        outcome: Ok(JobCompletion::success()),
    });
    let claim_finished_at = Instant::now();
    let claim_started_at = claim_finished_at - Duration::from_secs(5);
    let mut task = tokio::spawn(super::super::process_claimed_job_with_lease_bounds(
        pool.clone(),
        Arc::new(registry),
        job,
        6,
        claim_started_at,
        claim_finished_at,
        observer.lifecycle_observers(),
        TerminalObserverTasks::detached(),
    ));

    wait_for_observer_count(|| observer.running().len(), 1, Duration::from_secs(2)).await;
    sleep(Duration::from_millis(200)).await;
    finish.notify_one();
    await_spawned_task(
        &mut task,
        Duration::from_secs(5),
        "slow-claim job should complete instead of aborting",
        "job task should not panic",
    )
    .await;

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::Succeeded);
    assert!(observer.lease_lost().is_empty());
    assert!(count_events(&pool, job_id, JobEventType::Heartbeat).await >= 1);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn slow_claim_in_truncated_heartbeat_window_refreshes_instead_of_aborting() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_truncated_hb_refresh", 8).await;
    sqlx::raw_sql(
        "CREATE OR REPLACE FUNCTION slow_heartbeat() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_sleep(0.15);
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER slow_heartbeat AFTER INSERT ON job_events
         NOT DEFERRABLE FOR EACH ROW WHEN (NEW.event_type = 'HEARTBEAT')
         EXECUTE FUNCTION slow_heartbeat();",
    )
    .execute(&pool)
    .await
    .expect("install heartbeat latency trigger");

    let (job_id, job) =
        enqueue_and_claim_job_with_lease_ttl(&pool, JOB, 1, json!({}), WORKER, 6).await;

    let finish = Arc::new(Notify::new());
    let observer = RecordingObserver::default();
    let mut registry = JobRegistry::new();
    registry.register(GatedHandler {
        finish: finish.clone(),
        dead_letters: Arc::new(AtomicUsize::new(0)),
        outcome: Ok(JobCompletion::success()),
    });
    let claim_finished_at = Instant::now();
    // 3.95s is inside [ttl/3, 2*ttl/3) for a 6s lease; without pre-start refresh the
    // first in-loop heartbeat would get <=50ms and time out on the 150ms trigger.
    let claim_started_at = claim_finished_at - Duration::from_millis(3_950);
    let mut task = tokio::spawn(super::super::process_claimed_job_with_lease_bounds(
        pool.clone(),
        Arc::new(registry),
        job,
        6,
        claim_started_at,
        claim_finished_at,
        observer.lifecycle_observers(),
        TerminalObserverTasks::detached(),
    ));

    wait_for_observer_count(|| observer.running().len(), 1, Duration::from_secs(2)).await;
    sleep(Duration::from_millis(200)).await;
    finish.notify_one();
    await_spawned_task(
        &mut task,
        Duration::from_secs(5),
        "claim delayed inside [ttl/3, 2*ttl/3) should refresh and succeed",
        "job task should not panic",
    )
    .await;

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::Succeeded);
    assert!(observer.lease_lost().is_empty());
    assert!(count_events(&pool, job_id, JobEventType::Heartbeat).await >= 1);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn completion_keeps_retrying_through_unobserved_in_flight_heartbeat_renewal() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_in_flight_hb_completion", 8).await;
    let (job_id, job) =
        enqueue_and_claim_job_with_lease_ttl(&pool, JOB, 2, json!({}), WORKER, 3).await;
    let initial_expiry = persisted_job(&pool, job_id)
        .await
        .lease_expires_at
        .expect("initial lease expiry");
    sqlx::query("CREATE TABLE completion_gate (resume_at timestamptz NOT NULL)")
        .execute(&pool)
        .await
        .expect("create completion gate");
    sqlx::query(
        "INSERT INTO completion_gate (resume_at) VALUES ($1 + interval '400 milliseconds')",
    )
    .bind(initial_expiry)
    .execute(&pool)
    .await
    .expect("set completion gate past initial ttl");
    sqlx::raw_sql(
        "CREATE OR REPLACE FUNCTION hold_heartbeat() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_advisory_xact_lock(hashtext('runledger-test-in-flight-hb'));
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER hold_heartbeat AFTER INSERT ON job_events
         NOT DEFERRABLE FOR EACH ROW WHEN (NEW.event_type = 'HEARTBEAT')
         EXECUTE FUNCTION hold_heartbeat();
         CREATE OR REPLACE FUNCTION gate_completion() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF clock_timestamp() < (SELECT resume_at FROM completion_gate) THEN
                 RAISE EXCEPTION 'injected' USING ERRCODE = '55P03';
             END IF;
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER gate_completion AFTER INSERT ON job_events
         NOT DEFERRABLE FOR EACH ROW WHEN (NEW.event_type = 'SUCCEEDED')
         EXECUTE FUNCTION gate_completion();",
    )
    .execute(&pool)
    .await
    .expect("install triggers");

    let mut hb_gate = pool.begin().await.expect("begin heartbeat blocker");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('runledger-test-in-flight-hb'))")
        .execute(&mut *hb_gate)
        .await
        .expect("hold heartbeat advisory lock");

    let finish = Arc::new(Notify::new());
    let observer = RecordingObserver::default();
    let mut registry = JobRegistry::new();
    registry.register(GatedHandler {
        finish: finish.clone(),
        dead_letters: Arc::new(AtomicUsize::new(0)),
        outcome: Ok(JobCompletion::success()),
    });
    let mut task = tokio::spawn(process_claimed_job_with_observer(
        pool.clone(),
        Arc::new(registry),
        job,
        3,
        observer.lifecycle_observers(),
    ));
    wait_for_observer_count(|| observer.running().len(), 1, Duration::from_secs(2)).await;

    let wait_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let blocked = sqlx::query_scalar::<_, i64>(
            "SELECT count(*)
             FROM pg_stat_activity
             WHERE datname = current_database()
               AND pid <> pg_backend_pid()
               AND wait_event_type = 'Lock'
               AND wait_event = 'advisory'",
        )
        .fetch_one(&pool)
        .await
        .expect("check blocked heartbeat");
        if blocked > 0 {
            break;
        }
        assert!(Instant::now() < wait_deadline, "heartbeat never started");
        sleep(Duration::from_millis(20)).await;
    }

    sleep(Duration::from_millis(400)).await;
    finish.notify_one();
    hb_gate.rollback().await.expect("release heartbeat blocker");
    sqlx::query(
        "UPDATE job_queue
         SET lease_expires_at = $2 + interval '1500 milliseconds'
         WHERE id = $1 AND status = 'LEASED'",
    )
    .bind(job_id)
    .bind(initial_expiry)
    .execute(&pool)
    .await
    .expect("simulate committed renewal before drop");

    await_spawned_task(
        &mut task,
        Duration::from_secs(6),
        "completion should retry past initial ttl while renewed lease is live",
        "job task should not panic",
    )
    .await;
    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::Succeeded);
    assert!(observer.persist_failed().is_empty());
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_completion_replays_after_real_backend_termination() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_completion_terminated", 8).await;
    sqlx::raw_sql(
        "CREATE SEQUENCE IF NOT EXISTS completion_tries;
         ALTER SEQUENCE completion_tries RESTART;
         DROP TRIGGER IF EXISTS fail_completion ON job_events;
         CREATE OR REPLACE FUNCTION fail_completion() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('completion_tries') = 1 THEN
                 PERFORM pg_terminate_backend(pg_backend_pid());
                 PERFORM pg_sleep(0.05);
             END IF;
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER fail_completion AFTER INSERT ON job_events
         NOT DEFERRABLE FOR EACH ROW WHEN (NEW.event_type = 'SUCCEEDED')
         EXECUTE FUNCTION fail_completion();",
    )
    .execute(&pool)
    .await
    .expect("install backend termination trigger");

    let mut running = Running::start(&pool, database.url(), 30, Ok(JobCompletion::success())).await;
    running.finish().await;

    assert_eq!(completion_tries(&pool).await, 2);
    assert_eq!(
        count_events(&pool, running.job_id, JobEventType::Succeeded).await,
        1
    );
    let persisted = persisted_job(&pool, running.job_id).await;
    assert_eq!(persisted.status, JobStatus::Succeeded);
    wait_for_observer_count(
        || running.observer.succeeded().len(),
        1,
        Duration::from_secs(1),
    )
    .await;
    assert!(running.observer.persist_failed().is_empty());
    teardown_ephemeral_pool(pool, database).await;
}

#[derive(Debug)]
struct FakeSqlStateError(&'static str);

impl fmt::Display for FakeSqlStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for FakeSqlStateError {}

impl DatabaseError for FakeSqlStateError {
    fn message(&self) -> &str {
        self.0
    }

    fn code(&self) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(self.0))
    }

    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> ErrorKind {
        ErrorKind::Other
    }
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
    let reset = Error::from_query_sqlx(sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into()));
    let lock_timeout =
        Error::from_query_sqlx(sqlx::Error::Database(Box::new(FakeSqlStateError("55P03"))));

    for (error, replayed) in [
        (&reset, true),
        (&lock_timeout, true),
        (&Error::from_query_sqlx(sqlx::Error::RowNotFound), false),
        (&invalid_json, false),
    ] {
        assert_eq!(is_transient_rollback(error, &pool), replayed, "{error:?}");
    }
    let no_connection = Error::ConnectionError("refused".to_owned());
    assert!(is_transient_rollback(&no_connection, &pool));
    pool.close().await;
    assert!(!is_transient_rollback(&no_connection, &pool));
    assert!(!is_transient_rollback(&reset, &pool));
    assert!(!is_transient_rollback(&lock_timeout, &pool));
}
