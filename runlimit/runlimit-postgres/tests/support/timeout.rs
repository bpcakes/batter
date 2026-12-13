use std::{error::Error, time::Duration};

use runlimit_core::{Check, ConsumptionStatus, Limiter};
use runlimit_postgres::{BatchCheckError, CheckError, CheckPhase, PostgresConfig};
use sqlx::PgPool;

use super::{IsolatedSchema, backend_pid, sqlstate::source_sqlstate};

pub struct TimeoutProbe {
    pub pool: PgPool,
    pid: i32,
}

impl TimeoutProbe {
    pub async fn new(db: &mut IsolatedSchema) -> Self {
        let pool = db.additional_pool(1).await;
        let pid = backend_pid(&pool).await;
        Self { pool, pid }
    }

    pub fn config() -> PostgresConfig {
        PostgresConfig::new()
            .with_operation_timeout(Duration::from_millis(250))
            .expect("valid operation timeout")
    }

    pub async fn server_response<F: Future>(request: F) -> F::Output {
        // A real blocking task prevents Tokio from auto-advancing the paused client
        // clock while PostgreSQL's own lock and statement timeouts run.
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let watchdog =
            tokio::task::spawn_blocking(move || hold.recv_timeout(Duration::from_secs(5)));
        tokio::time::pause();
        let result = tokio::select! {
            result = request => result,
            _ = watchdog => panic!("PostgreSQL timeout probe exceeded five seconds"),
        };
        tokio::time::resume();
        drop(release);
        result
    }

    pub async fn assert_lock(&self, error: &(dyn Error + 'static)) {
        assert_eq!(source_sqlstate(error).as_deref(), Some("55P03"));
        self.assert_reused().await;
    }

    pub async fn assert_check_lock(&self, error: &CheckError) {
        assert!(
            matches!(error, CheckError::DefinitelyNotConsumed(_)),
            "{error:?}"
        );
        assert_eq!(error.consumption(), ConsumptionStatus::NotConsumed);
        self.assert_lock(error).await;
    }

    pub async fn assert_quota_locks<L>(&self, limiter: &L, check: &Check<'_, L::Policy>)
    where
        L: Limiter<CheckError = CheckError, CheckAllError = BatchCheckError>,
    {
        let error = Self::server_response(limiter.check(check))
            .await
            .expect_err("held lock must reject a single check");
        self.assert_check_lock(&error).await;
        let error = Self::server_response(limiter.check_all(std::slice::from_ref(check)))
            .await
            .expect_err("held lock must reject a batch");
        assert!(
            matches!(
                error,
                BatchCheckError::Check(CheckError::DefinitelyNotConsumed(_))
            ),
            "{error:?}"
        );
        assert_eq!(error.consumption(), ConsumptionStatus::NotConsumed);
        self.assert_lock(&error).await;
    }

    pub async fn assert_statement(&self, error: &(dyn Error + 'static)) {
        assert_eq!(source_sqlstate(error), None);
        self.assert_reused().await;
    }

    pub async fn assert_check_statement(&self, error: &CheckError, phase: CheckPhase) {
        assert_timeout_phase(error, phase);
        self.assert_reused().await;
    }

    async fn assert_reused(&self) {
        // The server's 57014 keeps the connection reusable. A client deadline closes it.
        assert_eq!(backend_pid(&self.pool).await, self.pid);
    }
}

#[track_caller]
pub fn assert_timeout_phase(error: &CheckError, phase: CheckPhase) {
    assert_eq!(error.consumption(), ConsumptionStatus::NotConsumed);
    let CheckError::TimedOutBeforeCommit { phase: actual } = error else {
        panic!("expected pre-commit timeout, got {error:?}")
    };
    assert_eq!(*actual, phase);
    assert_eq!(source_sqlstate(error), None);
}

#[track_caller]
pub fn assert_lock_deadline(error: &CheckError) {
    // Server lock_timeout and the client deadline can race on a tight budget.
    assert!(
        matches!(error, CheckError::TimedOutBeforeCommit { .. })
            || matches!(error, CheckError::DefinitelyNotConsumed(_)
                if source_sqlstate(error).as_deref() == Some("55P03")),
        "unexpected lock timeout error: {error:?}"
    );
    assert_eq!(error.consumption(), ConsumptionStatus::NotConsumed);
}
