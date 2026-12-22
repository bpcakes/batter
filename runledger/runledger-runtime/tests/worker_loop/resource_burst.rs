use super::*;

#[tokio::test]
async fn a_burst_for_one_resource_does_not_delay_another_until_the_next_poll() {
    let (pool, database) = setup_ephemeral_pool("runledger_runtime_resource_burst", 10).await;
    let job_type = JobType::new("jobs.test.shutdown_wait");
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
    let release = Arc::new(Notify::new());
    let mut registry = JobRegistry::new();
    registry.register(BlockingHandler {
        runs: runs.clone(),
        release: release.clone(),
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

    shutdown_tx.send(true).expect("send worker shutdown");
    release.notify_waiters();
    timeout(Duration::from_secs(10), worker)
        .await
        .expect("worker shutdown timeout")
        .expect("worker task");
    teardown_ephemeral_pool(pool, database).await;
}
