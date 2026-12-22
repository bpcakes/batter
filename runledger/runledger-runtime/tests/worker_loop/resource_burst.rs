use super::*;

struct LatchedBlockingHandler {
    job_type: JobType<'static>,
    runs: Arc<AtomicUsize>,
    release: watch::Receiver<bool>,
}

#[async_trait::async_trait]
impl JobHandler for LatchedBlockingHandler {
    fn job_type(&self) -> JobType<'static> {
        self.job_type
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let mut release = self.release.clone();
        let _ = release.wait_for(|&go| go).await;
        Ok(JobCompletion::success())
    }
}

#[tokio::test]
async fn a_burst_for_one_resource_does_not_delay_another_until_the_next_poll() {
    let (pool, database) = setup_ephemeral_pool("runledger_runtime_resource_burst", 10).await;
    let job_type = JobType::new("jobs.test.resource_burst");
    register_jobs(&pool, &[job_type], 3, 30).await;
    // A claim examines the first 1024 due resource jobs, so this burst fills it.
    sqlx::query(
        "INSERT INTO job_queue (job_type, max_attempts, priority, execution_resource_key)
         SELECT $1, 3, 300, 'burst' FROM generate_series(1, 1100)
         UNION ALL SELECT $1, 3, 100, 'other'",
    )
    .bind(job_type.as_str())
    .execute(&pool)
    .await
    .expect("insert resource jobs");

    let runs = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = watch::channel(false);
    let mut registry = JobRegistry::new();
    registry.register(LatchedBlockingHandler {
        job_type,
        runs: runs.clone(),
        release: release_rx,
    });
    let config = JobsConfig {
        poll_interval: Duration::from_secs(60),
        claim_batch_size: 2,
        max_global_concurrency: 2,
        ..worker_config("resource-burst-worker")
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(run_worker_loop(pool.clone(), registry, config, shutdown_rx));

    timeout(Duration::from_secs(20), async {
        while runs.load(Ordering::SeqCst) < 2 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the other resource must not wait for the next poll");

    let leased_resources: Vec<String> = sqlx::query_scalar(
        "SELECT execution_resource_key
         FROM job_queue
         WHERE status = 'LEASED'
         ORDER BY execution_resource_key",
    )
    .fetch_all(&pool)
    .await
    .expect("read leased resources");
    assert_eq!(leased_resources, vec!["burst", "other"]);

    shutdown_tx.send(true).expect("send worker shutdown");
    release_tx.send(true).expect("release blocked handlers");
    let exit = timeout(Duration::from_secs(10), worker)
        .await
        .expect("worker shutdown timeout")
        .expect("worker task");
    assert_eq!(exit, RuntimeLoopExit::Shutdown);
    teardown_ephemeral_pool(pool, database).await;
}
