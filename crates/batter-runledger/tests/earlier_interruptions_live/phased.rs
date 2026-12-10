use super::*;
use batter_runledger::{JobFinalization, JobWork, PhasedJob, PhasedJobFailure, PhasedJobHandler};

struct InterruptedWork {
    invocations: AtomicUsize,
    classified: Arc<AtomicUsize>,
    shutdown: Arc<OnceLock<ShutdownHandle>>,
}

#[async_trait]
impl PhasedJobHandler for InterruptedWork {
    type Output = ();
    type Error = ();

    fn job_type(&self) -> JobType<'static> {
        JOB_TYPE
    }

    async fn work(&self, _: JobWork<'_>, _: Value) -> std::result::Result<(), ()> {
        if self.invocations.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("earlier work panic");
        }
        self.shutdown.get().unwrap().request();
        pending().await
    }

    async fn finalize(
        &self,
        _: JobFinalization<'_, (), ()>,
    ) -> std::result::Result<JobCompletion, ()> {
        Ok(JobCompletion::success())
    }

    fn failed(&self, _: PhasedJobFailure<(), ()>) -> JobFailure {
        self.classified.fetch_add(1, Ordering::SeqCst);
        JobFailure::terminal("test.phases_failed", "Phased execution failed.")
    }
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn stop_time_work_timeout_after_earlier_work_panic_denies_cleanup() -> Result {
    let fixture = SchemaFixture::create().await?;
    let url = fixture.url.clone();
    let schema = fixture.schema.clone();
    let body = tokio::spawn(async move {
        let shutdown = Arc::new(OnceLock::new());
        let classified = Arc::new(AtomicUsize::new(0));
        let handler = PhasedJob::new(
            InterruptedWork {
                invocations: AtomicUsize::new(0),
                classified: classified.clone(),
                shutdown: shutdown.clone(),
            },
            Duration::from_secs(3),
        )?;
        let (running, pool) = start_worker(
            url,
            schema,
            Duration::from_secs(10),
            handler,
            RegistrationMode::AssumeOwnedCallbacks,
            WorkerExtras::default(),
        )
        .await;
        assert!(shutdown.set(running.handle()).is_ok());
        enqueue(&pool, 5).await;
        enqueue(&pool, 5).await;

        let outcome = tokio::time::timeout(Duration::from_secs(15), running.wait_outcome()).await?;
        assert_stop_time_callback_skipped(outcome, &pool, 1).await;
        assert_eq!(
            classified.load(Ordering::SeqCst),
            2,
            "both phases returned ordinary job failures"
        );
        Ok(())
    })
    .await
    .unwrap_or_else(|error| Err(error.into()));
    fixture.finish(body).await
}
