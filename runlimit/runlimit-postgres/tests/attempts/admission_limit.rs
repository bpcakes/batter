use super::{database, policy, receipt};
use runlimit_core::{
    BatchDecisionView, Check, FixedWindowPolicy, KeyHasher, PolicyId, ScopeId, SubjectKey,
    attempts::{AttemptCompletionResult, AttemptOutcome},
};
use runlimit_postgres::{
    BatchCheckError, CheckError, PostgresAdmissionLimit, PostgresLimiter,
    attempts::PostgresAttemptLimiter,
};
use std::{
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn pool_wait_holds_shared_admission_but_allows_completion_and_cleanup() {
    let mut db = database().await;
    let pool = db.additional_pool(1).await;
    let limit = PostgresAdmissionLimit::new(1).unwrap();
    let fixed =
        PostgresLimiter::new(pool.clone(), db.limiter_schema()).with_admission_limit(limit.clone());
    fixed.migrate().await.unwrap();
    let cleaner = PostgresLimiter::new(db.pool.clone(), db.limiter_schema())
        .with_admission_limit(limit.clone());
    let attempts = PostgresAttemptLimiter::new(db.pool.clone(), db.limiter_schema())
        .with_admission_limit(limit);
    let attempt_policy = policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&attempt_policy, "user");
    let reservation = receipt(attempts.admit(subject).await.unwrap());
    let quota = FixedWindowPolicy::new(
        PolicyId::new("quota").unwrap(),
        ScopeId::new("user").unwrap(),
        1,
        Duration::from_secs(60),
    )
    .unwrap();
    let checks = [1, 2].map(|id| Check::new(SubjectKey::from_digest([id; 32]).bind(&quota)));
    let clone = fixed.clone();
    let competing = clone.check_all(&checks);
    let held = pool.acquire().await.unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    {
        let mut waiting = pin!(fixed.check(&checks[0]));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            pin!(competing).poll(&mut cx),
            Poll::Ready(Err(BatchCheckError::Check(CheckError::Overloaded)))
        ));
        assert!(matches!(
            attempts.admit(subject).await,
            Err(CheckError::Overloaded)
        ));
        assert!(matches!(
            attempts
                .complete(reservation, AttemptOutcome::Success)
                .await
                .unwrap(),
            AttemptCompletionResult::Applied(_)
        ));
        assert_eq!(cleaner.cleanup_expired(1).await.unwrap(), 0);
    }
    let mut batch = pin!(clone.check_all(&checks));
    assert!(batch.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(
        pin!(fixed.check(&checks[0])).poll(&mut cx),
        Poll::Ready(Err(CheckError::Overloaded))
    ));
    drop(held);
    assert!(matches!(
        batch.await.unwrap().view(),
        BatchDecisionView::Allowed { allowances } if allowances.len() == checks.len()
    ));
    for check in &checks {
        assert!(!fixed.check(check).await.unwrap().permits_request());
    }
    db.teardown().await;
}
