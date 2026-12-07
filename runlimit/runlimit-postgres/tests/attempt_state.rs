//! Live tests of the shared attempt lease state against PostgreSQL.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests provision and inspect database state with their own SQL"
)]
use runlimit_core::{
    KeyHasher,
    attempts::{AttemptAdmission, AttemptOutcome, AttemptPolicy},
};
use runlimit_memory::attempts::MemoryAttemptLimiter;
use runlimit_postgres::attempts::PostgresAttemptLimiter;
use sqlx::AssertSqlSafe;
use std::{
    num::NonZeroUsize,
    sync::{Arc, atomic::Ordering},
};

#[path = "support/mod.rs"]
mod schema;
#[path = "attempt_state/support.rs"]
mod support;
use support::{Database, MINUTE, Recorder, ScriptClock, Seen, Step, completed, denied, policy};

fn script() -> Vec<(Step, Option<Seen>)> {
    use AttemptOutcome::{Abandoned, Failure, Success};
    use Step::{Admit, Advance, Complete};
    vec![
        (Admit, Some(Seen::Admitted)),
        (Admit, Some(Seen::Busy(20))),
        (Advance(5), None),
        (Admit, Some(Seen::Busy(15))),
        (Complete(0, Failure), Some(Seen::Applied(Failure, 1, 10))),
        (Admit, Some(Seen::Backoff(10))),
        (Advance(5), None),
        (Admit, Some(Seen::Backoff(5))),
        (Advance(5), None),
        (Admit, Some(Seen::Admitted)),
        (
            Complete(1, Abandoned),
            Some(Seen::Applied(Abandoned, 2, 20)),
        ),
        (Advance(20), None),
        (Admit, Some(Seen::Admitted)),
        (Complete(2, Failure), Some(Seen::Applied(Failure, 3, 40))),
        (Advance(40), None),
        (Admit, Some(Seen::Admitted)),
        (Complete(3, Failure), Some(Seen::Applied(Failure, 4, 40))),
        (Advance(40), None),
        (Admit, Some(Seen::Admitted)),
        (Advance(20), None),
        (Admit, Some(Seen::Backoff(40))),
        (Complete(4, Success), Some(Seen::Stale)),
        (Admit, Some(Seen::Backoff(40))),
        (Advance(40), None),
        (Admit, Some(Seen::Admitted)),
        (Complete(5, Success), Some(Seen::Applied(Success, 0, 0))),
        (Admit, Some(Seen::Admitted)),
        (Complete(6, Failure), Some(Seen::Applied(Failure, 1, 10))),
        (Advance(100), None),
        (Admit, Some(Seen::Admitted)),
        (Complete(7, Failure), Some(Seen::Applied(Failure, 1, 10))),
        (Advance(10), None),
        (Admit, Some(Seen::Admitted)),
        (Advance(119), None),
        (Admit, Some(Seen::Admitted)),
        (Complete(8, Success), Some(Seen::Stale)),
        (Complete(9, Failure), Some(Seen::Applied(Failure, 3, 40))),
        (Advance(40), None),
        (Admit, Some(Seen::Admitted)),
        (Advance(120), None),
        (Admit, Some(Seen::Admitted)),
        (Complete(10, Failure), Some(Seen::Stale)),
        (Complete(11, Failure), Some(Seen::Applied(Failure, 1, 10))),
    ]
}

fn run_memory(policy: &AttemptPolicy, recorder: Arc<Recorder>) -> Vec<Seen> {
    let clock = ScriptClock::default();
    let limiter = MemoryAttemptLimiter::builder(NonZeroUsize::MIN)
        .with_clock(clock.clone())
        .build()
        .with_observer(recorder);
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(policy, b"user");
    let mut receipts = Vec::new();
    let mut seen = Vec::new();
    for (step, _) in script() {
        match step {
            Step::Advance(minutes) => {
                clock.0.fetch_add(minutes * MINUTE, Ordering::SeqCst);
            }
            Step::Admit => seen.push(match limiter.admit(subject).unwrap() {
                AttemptAdmission::Admitted(receipt) => {
                    receipts.push(Some(receipt));
                    Seen::Admitted
                }
                AttemptAdmission::Denied(denial) => denied(denial),
            }),
            Step::Complete(index, outcome) => {
                let receipt = receipts[index].take().expect("receipt completed once");
                seen.push(completed(limiter.complete(receipt, outcome).unwrap()));
            }
        }
    }
    seen
}

async fn run_postgres(policy: &AttemptPolicy, recorder: Arc<Recorder>) -> Vec<Seen> {
    let db = Database::new().await;
    let limiter =
        PostgresAttemptLimiter::new(db.pool.clone(), db.limiter_schema()).with_observer(recorder);
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(policy, b"user");
    let mut receipts = Vec::new();
    let mut seen = Vec::new();
    for (step, _) in script() {
        match step {
            Step::Advance(minutes) => db.advance(i64::try_from(minutes).unwrap()).await,
            Step::Admit => seen.push(match limiter.admit(subject).await.unwrap() {
                AttemptAdmission::Admitted(receipt) => {
                    receipts.push(Some(receipt));
                    Seen::Admitted
                }
                AttemptAdmission::Denied(denial) => denied(denial),
            }),
            Step::Complete(index, outcome) => {
                let receipt = receipts[index].take().expect("receipt completed once");
                seen.push(completed(limiter.complete(receipt, outcome).await.unwrap()));
            }
        }
    }
    db.close().await;
    seen
}

fn expected() -> Vec<Seen> {
    script().into_iter().filter_map(|(_, seen)| seen).collect()
}

#[test]
fn memory_follows_the_scripted_attempt_lifecycle() {
    let recorder = Arc::new(Recorder::default());
    assert_eq!(run_memory(&policy(), recorder.clone()), expected());
    assert_eq!(*recorder.0.lock().unwrap(), expected());
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn memory_and_postgres_share_attempt_transition_semantics() {
    let policy = policy();
    let memory_observed = Arc::new(Recorder::default());
    let postgres_observed = Arc::new(Recorder::default());
    let memory = run_memory(&policy, memory_observed.clone());
    let postgres = run_postgres(&policy, postgres_observed.clone()).await;
    assert_eq!(memory, expected());
    assert_eq!(postgres, memory);
    assert_eq!(
        *postgres_observed.0.lock().unwrap(),
        *memory_observed.0.lock().unwrap()
    );
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn a_delay_without_failures_is_a_storage_invariant_until_the_row_is_corrected() {
    let db = Database::new().await;
    let limiter = PostgresAttemptLimiter::new(db.pool.clone(), db.limiter_schema());
    let policy = policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let AttemptAdmission::Admitted(receipt) = limiter.admit(subject).await.unwrap() else {
        panic!("first admission was denied");
    };
    assert_eq!(
        completed(
            limiter
                .complete(receipt, AttemptOutcome::Success)
                .await
                .unwrap()
        ),
        Seen::Applied(AttemptOutcome::Success, 0, 0)
    );
    let rewrite = |assignment: &'static str| {
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE runlimit_attempts SET {assignment}"
        )))
        .execute(&db.pool)
    };

    rewrite("retry_at_ms=last_failure_ms+600000").await.unwrap();
    let error = limiter.admit(subject).await.unwrap_err();
    assert_eq!(
        error.consumption(),
        runlimit_core::ConsumptionStatus::NotConsumed
    );
    let runlimit_postgres::CheckError::StorageInvariant(error) = error else {
        panic!("expected storage invariant")
    };
    assert_eq!(
        error.detail(),
        "attempt without failures carries a retry delay"
    );
    assert!(std::error::Error::source(&error).is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM runlimit_attempts WHERE lease_until_ms IS NULL AND failures=0"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        1,
        "the refused admission reserved nothing and rewrote nothing"
    );

    rewrite("failures=1").await.unwrap();
    assert_eq!(
        match limiter.admit(subject).await.unwrap() {
            AttemptAdmission::Denied(denial) => denied(denial),
            AttemptAdmission::Admitted(_) => panic!("held subject was admitted"),
        },
        Seen::Backoff(10)
    );
    rewrite("retry_at_ms=0").await.unwrap();
    let AttemptAdmission::Admitted(receipt) = limiter.admit(subject).await.unwrap() else {
        panic!("released subject was denied");
    };
    assert_eq!(
        completed(
            limiter
                .complete(receipt, AttemptOutcome::Failure)
                .await
                .unwrap()
        ),
        Seen::Applied(AttemptOutcome::Failure, 2, 20)
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn a_backwards_clock_step_revives_an_unreplaced_expired_lease() {
    let db = Database::new().await;
    let limiter = PostgresAttemptLimiter::new(db.pool.clone(), db.limiter_schema());
    let policy = policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let admit = async || match limiter.admit(subject).await.unwrap() {
        AttemptAdmission::Admitted(receipt) => Ok(receipt),
        AttemptAdmission::Denied(denial) => Err(denied(denial)),
    };
    let stored = async || {
        sqlx::query_as::<_, (i64, bool)>(
            "SELECT failures, lease_token IS NULL AND lease_until_ms IS NULL FROM runlimit_attempts",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };

    let receipt = admit().await.expect("first admission was denied");
    assert_eq!(admit().await.err(), Some(Seen::Busy(20)));
    db.advance(20).await;
    assert_eq!(admit().await.err(), Some(Seen::Backoff(10)));
    assert_eq!(stored().await, (0, false));

    db.advance(-1).await;
    assert_eq!(admit().await.err(), Some(Seen::Busy(1)));
    assert_eq!(
        completed(
            limiter
                .complete(receipt, AttemptOutcome::Success)
                .await
                .unwrap()
        ),
        Seen::Applied(AttemptOutcome::Success, 0, 0)
    );
    assert_eq!(stored().await, (0, true));

    let receipt = admit().await.expect("cleared subject was denied");
    db.advance(20).await;
    assert_eq!(
        completed(
            limiter
                .complete(receipt, AttemptOutcome::Success)
                .await
                .unwrap()
        ),
        Seen::Stale
    );
    assert_eq!(stored().await, (0, false));
    db.advance(-1).await;
    assert_eq!(admit().await.err(), Some(Seen::Busy(1)));
    db.close().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn completing_a_lease_with_an_invalid_failure_count_is_a_storage_invariant() {
    for (stored, detail) in [
        (-1, "attempt completion metadata contradicts its outcome"),
        (-2, "invalid attempt failure count"),
    ] {
        let db = Database::new().await;
        let limiter = PostgresAttemptLimiter::new(db.pool.clone(), db.limiter_schema());
        let policy = policy();
        let subject = KeyHasher::new([7; 32])
            .unwrap()
            .hash_attempt_for(&policy, b"user");
        let AttemptAdmission::Admitted(receipt) = limiter.admit(subject).await.unwrap() else {
            panic!("first admission was denied");
        };
        sqlx::raw_sql(
            "ALTER TABLE runlimit_attempts DROP CONSTRAINT runlimit_attempts_failures_check",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let rows = "SELECT failures FROM runlimit_attempts WHERE lease_token IS NOT NULL";
        sqlx::query("UPDATE runlimit_attempts SET failures=$1")
            .bind(stored)
            .execute(&db.pool)
            .await
            .unwrap();
        let error = limiter
            .complete(receipt, AttemptOutcome::Failure)
            .await
            .unwrap_err();
        assert_eq!(
            error.consumption(),
            runlimit_core::ConsumptionStatus::NotConsumed
        );
        let runlimit_postgres::CheckError::StorageInvariant(error) = error else {
            panic!("expected storage invariant, got {error:?}")
        };
        assert_eq!(error.detail(), detail);
        let kept: Vec<i64> = sqlx::query_scalar(rows).fetch_all(&db.pool).await.unwrap();
        assert_eq!(kept, [stored]);
        db.close().await;
    }
}
