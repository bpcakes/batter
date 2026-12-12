use std::sync::Arc;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::CheckError;

/// A process-local cap on concurrent quota checks and new attempt reservations, including pool waits.
/// Pass clones to limiters that should share one budget. Completion and maintenance use no permits.
#[derive(Clone, Debug)]
pub struct PostgresAdmissionLimit(Arc<Semaphore>);

impl PostgresAdmissionLimit {
    /// Creates a shared admission budget with `maximum` permits.
    ///
    /// # Errors
    /// Returns [`InvalidAdmissionLimit`] for zero or a value above [`Semaphore::MAX_PERMITS`].
    pub fn new(maximum: usize) -> Result<Self, InvalidAdmissionLimit> {
        if !(1..=Semaphore::MAX_PERMITS).contains(&maximum) {
            return Err(InvalidAdmissionLimit(maximum));
        }
        Ok(Self(Arc::new(Semaphore::new(maximum))))
    }

    pub(crate) fn try_acquire(&self) -> Result<SemaphorePermit<'_>, CheckError> {
        self.0.try_acquire().map_err(|_| CheckError::Overloaded)
    }
}

/// A requested concurrency cap outside the supported range.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("admission limit must be between 1 and {max}, got {0}", max = Semaphore::MAX_PERMITS)]
pub struct InvalidAdmissionLimit(usize);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BatchCheckError::{self, InvalidBatch},
        PostgresConfig, PostgresGcraLimiter,
        schema::unit_test_schema,
    };
    use runlimit_core::{
        BatchError, Check, ConsumptionStatus, GcraPolicy, PolicyId, QuotaMode, ScopeId, SubjectKey,
    };
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use std::time::Duration;

    #[test]
    fn validated_capacity_is_shared_by_clones() {
        assert!(PostgresAdmissionLimit::new(0).is_err());
        assert!(PostgresAdmissionLimit::new(Semaphore::MAX_PERMITS + 1).is_err());
        let limit = PostgresAdmissionLimit::new(2).unwrap();
        let clone = limit.clone();
        let first = limit.try_acquire().unwrap();
        let _second = clone.try_acquire().unwrap();
        assert!(matches!(clone.try_acquire(), Err(CheckError::Overloaded)));
        drop(first);
        assert!(clone.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn gcra_reports_overload_before_pool_errors_and_after_batch_validation() {
        let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        pool.close().await;
        let uncapped = PostgresGcraLimiter::new(pool, unit_test_schema());
        let limit = PostgresAdmissionLimit::new(1).unwrap();
        let limiter = uncapped.clone().with_admission_limit(limit.clone());
        let policy = GcraPolicy::new(
            PolicyId::new("test").unwrap(),
            ScopeId::new("user").unwrap(),
            1,
            Duration::from_secs(1),
            1,
        )
        .unwrap();
        let check = Check::new(SubjectKey::from_digest([1; 32]).bind(&policy));
        let permit = limit.try_acquire().unwrap();
        assert!(matches!(
            limiter.check(&check).await,
            Err(CheckError::Overloaded)
        ));
        let batch_error = limiter.check_all(&[check]).await.unwrap_err();
        assert!(matches!(
            batch_error,
            BatchCheckError::Check(CheckError::Overloaded)
        ));
        assert_eq!(batch_error.consumption(), ConsumptionStatus::NotConsumed);
        assert!(matches!(
            limiter.check_all(&[]).await,
            Err(InvalidBatch(BatchError::EmptyBatch))
        ));
        assert!(matches!(
            limiter.check_all(&[check, check]).await,
            Err(InvalidBatch(BatchError::DuplicateKey { .. }))
        ));
        let oversized = [check; PostgresConfig::DEFAULT_MAX_BATCH_SIZE + 1];
        assert!(matches!(
            limiter.check_all(&oversized).await,
            Err(InvalidBatch(BatchError::BatchTooLarge { .. }))
        ));
        let shadow = policy.clone().with_quota_mode(QuotaMode::Shadow);
        let shadow_check = Check::new(SubjectKey::from_digest([2; 32]).bind(&shadow));
        assert!(matches!(
            limiter.check_all(&[check, shadow_check]).await,
            Err(InvalidBatch(BatchError::MixedQuotaModes { .. }))
        ));
        assert!(matches!(
            uncapped.check(&check).await,
            Err(CheckError::DefinitelyNotConsumed(sqlx::Error::PoolClosed))
        ));
        drop(permit);
        assert!(matches!(
            limiter.check(&check).await,
            Err(CheckError::DefinitelyNotConsumed(sqlx::Error::PoolClosed))
        ));
        assert!(limit.try_acquire().is_ok());
    }
}
