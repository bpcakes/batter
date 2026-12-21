use crate::{
    PgAtomicError, PgAtomicScope, PgProfiledPool,
    atomic_runner::{atomic, atomic_profiled_pool},
};
use batter_core::operation::{OperationContext, OperationError};
use sqlx::PgPool;
use std::{convert::Infallible, future::Future, sync::Mutex};

/// Runs [`crate::run_atomic`] under the parent deadline, retaining acknowledged outcomes on cancellation.
/// Passing `db.pool()` resets the session before `BEGIN`. Use [`PgProfiledPool::run_atomic_in`] to keep the profile.
/// Dropping the future loses the result and retires the connection without proving rollback.
///
/// ```no_run
/// use batter_core::operation::OperationContext;
/// # async fn example(pool: &sqlx::PgPool, context: &OperationContext) {
/// let result = batter_sqlx::run_atomic_in(pool, context, "audit.append", async |scope| {
///     scope.application(async |sql| {
///         sqlx::query_scalar::<_, i64>("INSERT INTO audit_events DEFAULT VALUES RETURNING id")
///             .fetch_one(sql.executor()).await
///     }).await
/// }).await;
/// // Only Ok(id) proves COMMIT acknowledgement; errors retain native disposition.
/// # let _ = result;
/// # }
/// ```
pub async fn run_atomic_in<T, E>(
    pool: &PgPool,
    context: &OperationContext,
    operation: &'static str,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, OperationError<PgAtomicError<T, E>>> {
    Box::pin(retain(context, operation, || atomic(pool, None, work))).await
}

/// Runs atomic work within the parent operation budget using the profile of [`PgProfiledPool`].
/// Acquisition resets and verifies the session before `BEGIN`. Interruption follows [`run_atomic_in`].
///
/// ```no_run
/// # async fn example(database: &batter_sqlx::PgProfiledPool,
/// # context: &batter_core::operation::OperationContext) {
/// let result = batter_sqlx::run_atomic_profiled_in(database, context, "audit.append",
///     async |scope| scope.application(async |sql| {
///         sqlx::query("INSERT INTO audit_events DEFAULT VALUES")
///             .execute(sql.executor()).await
///     }).await).await;
/// # let _ = result;
/// # }
/// ```
pub async fn run_atomic_profiled_in<T, E>(
    database: &PgProfiledPool,
    context: &OperationContext,
    operation: &'static str,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, OperationError<PgAtomicError<T, E>>> {
    Box::pin(retain(context, operation, || {
        atomic_profiled_pool(database, work)
    }))
    .await
}

pub(crate) async fn retain<T, E, Work: Future<Output = Result<T, E>>>(
    context: &OperationContext,
    operation: &'static str,
    work: impl FnOnce() -> Work,
) -> Result<T, OperationError<E>> {
    retain_with_fallback(context, operation, work, || None).await
}

// `work` constructs the adapter future inside the boundary, exactly once. A
// future passed by value would be copied into every enclosing boundary layer,
// multiplying its size (and the stack used to move it) about ninefold.
pub(crate) async fn retain_with_fallback<T, E, Work: Future<Output = Result<T, E>>>(
    context: &OperationContext,
    operation: &'static str,
    work: impl FnOnce() -> Work,
    fallback: impl FnOnce() -> Option<Result<T, E>>,
) -> Result<T, OperationError<E>> {
    let retained = Mutex::new(None);
    let slot = &retained;
    context
        .run_resolved(
            operation,
            move |_| async move {
                let result = work().await;
                *slot.lock().expect("private atomic outcome slot") = Some(result);
                Ok::<(), Infallible>(())
            },
            |boundary| match retained.lock().expect("private atomic outcome slot").take() {
                Some(result) => result.map_err(OperationError::Failed),
                None => match fallback() {
                    Some(result) => result.map_err(OperationError::Failed),
                    None => match boundary {
                        Err(OperationError::Interrupted(reason)) => {
                            Err(OperationError::Interrupted(reason))
                        }
                        Err(OperationError::Failed(never)) => match never {},
                        Ok(()) => unreachable!("completed atomic future must retain its result"),
                    },
                },
            },
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use batter_core::operation::Interruption;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    #[tokio::test]
    async fn acknowledged_output_and_native_error_survive_completion_poll_cancellation() {
        for outcome in [Ok(42), Err("commit uncertain")] {
            let owner =
                batter_core::operation::OperationOwner::new(Duration::from_secs(1)).unwrap();
            let context = owner.context().clone();
            let result = retain(&context, "test.atomic", || async {
                owner.cancel();
                outcome
            })
            .await;
            match outcome {
                Ok(value) => assert_eq!(result.unwrap(), value),
                Err(error) => assert!(
                    matches!(result, Err(OperationError::Failed(actual)) if actual == error)
                ),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_before_acknowledgement_remains_interrupted() {
        let context = batter_core::operation::OperationOwner::new(Duration::from_millis(10))
            .unwrap()
            .into_context();
        let observed = AtomicUsize::new(0);
        let result = retain(&context, "test.atomic", || async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            observed.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ()>(42)
        })
        .await;
        assert!(matches!(
            result,
            Err(OperationError::Interrupted(Interruption::DeadlineExceeded))
        ));
        assert_eq!(
            observed.load(Ordering::SeqCst),
            0,
            "an unobserved simultaneous completion must not be fabricated"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn acknowledged_outcome_survives_deadline_crossed_in_the_completion_poll() {
        for outcome in [Ok(42), Err("unconfirmed commit")] {
            let context = batter_core::operation::OperationOwner::new(Duration::from_millis(10))
                .unwrap()
                .into_context();
            let result = retain(&context, "test.atomic", || {
                std::future::poll_fn(|cx| {
                    let before = tokio::time::Instant::now();
                    let mut advance =
                        std::pin::pin!(tokio::time::advance(Duration::from_millis(11)));
                    let _ = advance.as_mut().poll(cx);
                    assert_eq!(
                        tokio::time::Instant::now() - before,
                        Duration::from_millis(11)
                    );
                    assert!(matches!(
                        context.check(),
                        Err(Interruption::DeadlineExceeded)
                    ));
                    std::task::Poll::Ready(outcome)
                })
            })
            .await;
            match outcome {
                Ok(value) => assert_eq!(result.unwrap(), value),
                Err(error) => assert!(
                    matches!(result, Err(OperationError::Failed(actual)) if actual == error)
                ),
            }
        }
    }

    #[tokio::test]
    async fn unpolled_and_cancelled_atomic_work_never_acquires_or_invokes_callback() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .unwrap();
        let owner = batter_core::operation::OperationOwner::new(Duration::from_secs(1)).unwrap();
        let context = owner.context().clone();
        let called = AtomicUsize::new(0);
        drop(run_atomic_in(&pool, &context, "test.atomic", async |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Ok::<(), ()>(())
        }));
        owner.cancel();
        let result = run_atomic_in(&pool, &context, "test.atomic", async |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Ok::<(), ()>(())
        })
        .await;
        assert!(matches!(
            result,
            Err(OperationError::Interrupted(Interruption::Cancelled))
        ));
        assert_eq!(called.load(Ordering::SeqCst), 0);
        assert_eq!(pool.size(), 0);
    }

    #[tokio::test]
    async fn profiled_unpolled_and_cancelled_work_never_acquires() {
        let profile = crate::PgSessionProfile::new(
            "login",
            "serving",
            vec!["public".into()],
            crate::PgSessionTimeouts::disabled(),
        )
        .unwrap();
        let database = crate::low_level::connect_profiled_pool_lazy(
            "postgres://login@127.0.0.1:1/unused".parse().unwrap(),
            profile,
            sqlx::postgres::PgPoolOptions::new().min_connections(0),
        )
        .unwrap();
        let owner = batter_core::operation::OperationOwner::new(Duration::from_secs(1)).unwrap();
        let context = owner.context().clone();
        let called = AtomicUsize::new(0);
        drop(run_atomic_profiled_in(
            &database,
            &context,
            "test.profiled",
            async |_| {
                called.fetch_add(1, Ordering::SeqCst);
                Ok::<(), ()>(())
            },
        ));
        owner.cancel();
        let result = run_atomic_profiled_in(&database, &context, "test.profiled", async |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Ok::<(), ()>(())
        })
        .await;
        assert!(matches!(
            result,
            Err(OperationError::Interrupted(Interruption::Cancelled))
        ));
        assert_eq!(called.load(Ordering::SeqCst), 0);
        assert_eq!(database.pool().size(), 0);
        database.pool().close().await;
    }
}
