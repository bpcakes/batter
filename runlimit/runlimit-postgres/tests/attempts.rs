//! Live transaction, concurrency, capacity, and fencing tests for attempts.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests provision and inspect database state with their own SQL"
)]
#[path = "attempts/admission_limit.rs"]
mod admission_limit;
#[path = "attempts/cleanup.rs"]
mod cleanup;
#[path = "attempts/lock_timeout.rs"]
mod lock_timeout;
mod support;

use runlimit_core::{
    KeyHasher, PolicyId, QuotaPeriod, ScopeId,
    attempts::{
        AttemptAdmission, AttemptCompletionResult, AttemptDenial, AttemptOutcome, AttemptPolicy,
        AttemptSubject, StagedAttemptCompletion,
    },
};
use runlimit_postgres::{
    PostgresConfig,
    attempts::{PgAttemptClaimResult, PgAttemptReceipt, low_level},
};
use std::time::Duration;
use support::IsolatedSchema;

async fn database() -> IsolatedSchema {
    let db = IsolatedSchema::create("attempt", 20).await;
    db.attempt_limiter().migrate().await.unwrap();
    db
}

fn period(ms: u64) -> QuotaPeriod {
    QuotaPeriod::new(Duration::from_millis(ms)).unwrap()
}

fn policy() -> AttemptPolicy {
    AttemptPolicy::new(
        PolicyId::new("auth").unwrap(),
        ScopeId::new("identifier").unwrap(),
        period(10),
        period(40),
        period(1000),
        period(30_000),
    )
    .unwrap()
}

fn user(policy: &AttemptPolicy) -> AttemptSubject<'_> {
    KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(policy, b"user")
}

fn subjects_in_one_shard<const N: usize>(policy: &AttemptPolicy) -> [AttemptSubject<'_>; N] {
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let first = hasher.hash_attempt_for(policy, b"first");
    let shard = first.into_unbound_subject_key().as_bytes()[0];
    let others = (0..100_000)
        .map(|value| hasher.hash_attempt_for(policy, value.to_string()))
        .filter(|subject| subject.into_unbound_subject_key().as_bytes()[0] == shard);
    let mut subjects = std::iter::once(first).chain(others);
    std::array::from_fn(|_| subjects.next().expect("enough subjects in one shard"))
}

fn receipt(value: AttemptAdmission<PgAttemptReceipt>) -> PgAttemptReceipt {
    match value {
        AttemptAdmission::Admitted(r) => r,
        AttemptAdmission::Denied(d) => panic!("denied {d:?}"),
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn failure_escalation_cap_and_success_reset() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let s = user(&p);
    for (failures, delay) in [(1, 10), (2, 20), (3, 40), (4, 40)] {
        let r = receipt(limiter.admit(s).await.unwrap());
        let AttemptCompletionResult::Applied(done) =
            limiter.complete(r, AttemptOutcome::Failure).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(done.consecutive_failures(), failures);
        assert_eq!(done.retry_after().duration(), Duration::from_millis(delay));
        sqlx::query("UPDATE runlimit_attempts SET retry_at_ms=0")
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let r = receipt(limiter.admit(s).await.unwrap());
    assert!(
        matches!(limiter.complete(r,AttemptOutcome::Success).await.unwrap(),AttemptCompletionResult::Applied(done) if done.consecutive_failures()==0)
    );
    let r = receipt(limiter.admit(s).await.unwrap());
    assert!(
        matches!(limiter.complete(r,AttemptOutcome::Abandoned).await.unwrap(),AttemptCompletionResult::Applied(done) if done.consecutive_failures()==1)
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn stored_capacity_shard_matches_the_protocol_vector() {
    let db = database().await;
    let p = AttemptPolicy::new(
        PolicyId::new("sign-in").unwrap(),
        ScopeId::new("account").unwrap(),
        period(1_000),
        period(60_000),
        period(600_000),
        period(30_000),
    )
    .unwrap();
    let s = KeyHasher::new([0x42; 32])
        .unwrap()
        .hash_attempt_for(&p, b"user@example.test");
    drop(receipt(db.attempt_limiter().admit(s).await.unwrap()));
    let shard: i16 = sqlx::query_scalar("SELECT capacity_shard FROM runlimit_attempts")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(shard, 254);
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn concurrent_replicas_admit_exactly_one_verification() {
    let db = database().await;
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let limiter = db.attempt_limiter();
        tasks.push(tokio::spawn(async move {
            limiter.admit(user(&policy())).await.unwrap()
        }));
    }
    let mut admitted = 0;
    for task in tasks {
        match task.await.unwrap() {
            AttemptAdmission::Admitted(_) => admitted += 1,
            AttemptAdmission::Denied(AttemptDenial::Busy { .. }) => {}
            other @ AttemptAdmission::Denied(_) => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(admitted, 1);
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn completion_and_application_writes_rollback_together() {
    let db = database().await;
    sqlx::query("CREATE TABLE app_events (id INT)")
        .execute(&db.pool)
        .await
        .unwrap();
    let limiter = db.attempt_limiter();
    let p = policy();
    let s = user(&p);
    let r = receipt(limiter.admit(s).await.unwrap());
    let mut tx = db.pool.begin().await.unwrap();
    let PgAttemptClaimResult::Claimed(claim) = low_level::claim_in(&mut *tx, r).await.unwrap()
    else {
        panic!()
    };
    sqlx::query("INSERT INTO app_events VALUES(1)")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(matches!(
        low_level::finish_in(&mut *tx, claim, AttemptOutcome::Failure)
            .await
            .unwrap(),
        StagedAttemptCompletion::Applied(_)
    ));
    tx.rollback().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM app_events")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT failures FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    assert!(matches!(
        limiter.admit(s).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { .. })
    ));
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn claim_is_transaction_fenced_and_survives_lease_elapsed_while_locked() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let s = user(&p);
    let r = receipt(limiter.admit(s).await.unwrap());
    let mut tx = db.pool.begin().await.unwrap();
    let PgAttemptClaimResult::Claimed(claim) = low_level::claim_in(&mut *tx, r).await.unwrap()
    else {
        panic!()
    };
    sqlx::query("UPDATE runlimit_attempts SET lease_until_ms=0")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(matches!(
        low_level::finish_in(&mut *tx, claim, AttemptOutcome::Success)
            .await
            .unwrap(),
        StagedAttemptCompletion::Applied(_)
    ));
    tx.commit().await.unwrap();
    let r = receipt(limiter.admit(s).await.unwrap());
    let mut tx = db.pool.begin().await.unwrap();
    let PgAttemptClaimResult::Claimed(claim) = low_level::claim_in(&mut *tx, r).await.unwrap()
    else {
        panic!()
    };
    tx.commit().await.unwrap();
    let mut other = db.pool.begin().await.unwrap();
    assert_eq!(
        low_level::finish_in(&mut *other, claim, AttemptOutcome::Success)
            .await
            .unwrap(),
        StagedAttemptCompletion::Stale
    );
    other.rollback().await.unwrap();
    assert!(matches!(
        limiter.admit(s).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { .. })
    ));
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn expired_receipt_cannot_clear_newer_failures() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let s = user(&p);
    let old = receipt(limiter.admit(s).await.unwrap());
    sqlx::query("UPDATE runlimit_attempts SET lease_until_ms=floor(extract(epoch FROM clock_timestamp())*1000)::bigint-100").execute(&db.pool).await.unwrap();
    let new = receipt(limiter.admit(s).await.unwrap());
    assert_eq!(
        limiter
            .complete(old, AttemptOutcome::Success)
            .await
            .unwrap(),
        AttemptCompletionResult::Stale
    );
    assert!(
        matches!(limiter.complete(new,AttemptOutcome::Failure).await.unwrap(),AttemptCompletionResult::Applied(done) if done.consecutive_failures()==2)
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn capacity_is_bounded_and_quiet_expiry_reclaims_slots() {
    let db = database().await;
    let limiter = db.attempt_limiter().with_config(
        PostgresConfig::new()
            .with_maximum_rows_per_shard(1)
            .unwrap(),
    );
    let p = policy();
    let [first, second] = subjects_in_one_shard(&p);
    drop(receipt(limiter.admit(first).await.unwrap()));
    assert!(matches!(
        limiter.admit(second).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::StorageCapacity)
    ));
    sqlx::query("UPDATE runlimit_attempts SET lease_until_ms=0")
        .execute(&db.pool)
        .await
        .unwrap();
    drop(receipt(limiter.admit(second).await.unwrap()));
    assert!(
        sqlx::query("UPDATE runlimit_attempts SET capacity_slot=65536")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn dropped_unpolled_admission_does_no_work() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    drop(limiter.admit(user(&p)));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn claim_checks_expiry_after_waiting_for_the_row_lock() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let r = receipt(limiter.admit(user(&p)).await.unwrap());
    let mut blocker = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM runlimit_attempts FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let mut waiting = db.pool.acquire().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *waiting)
        .await
        .unwrap();
    let task = tokio::spawn(async move {
        use sqlx::Acquire;
        let mut tx = waiting.begin().await.unwrap();
        let result = low_level::claim_in(&mut *tx, r).await.unwrap();
        tx.rollback().await.unwrap();
        result
    });
    let mut observed_wait = false;
    for _ in 0..200 {
        let waiting: bool = sqlx::query_scalar(
            "SELECT COALESCE(wait_event_type='Lock',false) FROM pg_stat_activity WHERE pid=$1",
        )
        .bind(pid)
        .fetch_one(&db.admin_pool)
        .await
        .unwrap();
        if waiting {
            observed_wait = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(observed_wait, "claim never waited for row lock");
    sqlx::query("UPDATE runlimit_attempts SET lease_until_ms=0")
        .execute(&mut *blocker)
        .await
        .unwrap();
    blocker.commit().await.unwrap();
    assert!(matches!(task.await.unwrap(), PgAttemptClaimResult::Stale));
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn cancelled_host_transaction_does_not_reset_retry_state() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let s = user(&p);
    let r = receipt(limiter.admit(s).await.unwrap());
    let mut tx = db.pool.begin().await.unwrap();
    let PgAttemptClaimResult::Claimed(claim) = low_level::claim_in(&mut *tx, r).await.unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        low_level::finish_in(&mut *tx, claim, AttemptOutcome::Success)
            .await
            .unwrap(),
        StagedAttemptCompletion::Applied(_)
    ));
    drop(tx);
    assert!(matches!(
        limiter.admit(s).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { .. })
    ));
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn lowered_capacity_counts_live_slots_outside_the_new_allocation_interval() {
    let db = database().await;
    let broad = db.attempt_limiter().with_config(
        PostgresConfig::new()
            .with_maximum_rows_per_shard(2)
            .unwrap(),
    );
    let narrow = db.attempt_limiter().with_config(
        PostgresConfig::new()
            .with_maximum_rows_per_shard(1)
            .unwrap(),
    );
    let p = policy();
    let [first, second, third] = subjects_in_one_shard(&p);
    drop(receipt(broad.admit(first).await.unwrap()));
    let live = receipt(broad.admit(second).await.unwrap());
    sqlx::query("UPDATE runlimit_attempts SET lease_until_ms=0 WHERE capacity_slot=0")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(matches!(
        narrow.admit(third).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::StorageCapacity)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM runlimit_attempts WHERE lease_until_ms>0"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT capacity_slot::bigint FROM runlimit_attempts WHERE lease_until_ms>0"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap(),
        1
    );
    assert!(matches!(
        narrow
            .complete(live, AttemptOutcome::Success)
            .await
            .unwrap(),
        AttemptCompletionResult::Applied(_)
    ));
    sqlx::query("UPDATE runlimit_attempts SET last_failure_ms=0,lease_until_ms=CASE WHEN lease_until_ms IS NULL THEN NULL ELSE 0 END").execute(&db.pool).await.unwrap();
    drop(receipt(narrow.admit(third).await.unwrap()));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        1
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn malformed_admission_state_is_a_semantic_storage_invariant() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let s = user(&p);
    drop(receipt(limiter.admit(s).await.unwrap()));
    sqlx::raw_sql("ALTER TABLE runlimit_attempts DROP CONSTRAINT runlimit_attempts_failures_check; UPDATE runlimit_attempts SET failures=-1;").execute(&db.pool).await.unwrap();
    let error = limiter.admit(s).await.unwrap_err();
    assert_eq!(
        error.consumption(),
        runlimit_core::ConsumptionStatus::NotConsumed
    );
    let runlimit_postgres::CheckError::StorageInvariant(error) = error else {
        panic!("expected storage invariant")
    };
    assert_eq!(error.detail(), "invalid attempt failure count");
    assert!(std::error::Error::source(&error).is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT failures FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        -1
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn malformed_admission_receipt_is_a_decode_storage_invariant_and_rolls_back() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    sqlx::raw_sql("CREATE FUNCTION corrupt_attempt_receipt() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN NEW.lease_token=NULL; NEW.lease_until_ms=NULL; RETURN NEW; END $$; CREATE TRIGGER corrupt_attempt_receipt BEFORE INSERT ON runlimit_attempts FOR EACH ROW EXECUTE FUNCTION corrupt_attempt_receipt();").execute(&db.pool).await.unwrap();
    let error = limiter.admit(user(&p)).await.unwrap_err();
    assert_eq!(
        error.consumption(),
        runlimit_core::ConsumptionStatus::NotConsumed
    );
    let runlimit_postgres::CheckError::StorageInvariant(error) = error else {
        panic!("expected storage invariant")
    };
    assert_eq!(error.detail(), "decode attempt admission response");
    assert!(
        std::error::Error::source(&error)
            .is_some_and(|source| source.downcast_ref::<sqlx::Error>().is_some())
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn contradictory_completion_metadata_is_storage_invariant_and_rolls_back() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let s = user(&p);
    let r = receipt(limiter.admit(s).await.unwrap());
    sqlx::raw_sql("CREATE FUNCTION corrupt_attempt_completion() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN NEW.failures=1; RETURN NEW; END $$; CREATE TRIGGER corrupt_attempt_completion BEFORE UPDATE ON runlimit_attempts FOR EACH ROW EXECUTE FUNCTION corrupt_attempt_completion();").execute(&db.pool).await.unwrap();
    let error = limiter
        .complete(r, AttemptOutcome::Success)
        .await
        .unwrap_err();
    assert_eq!(
        error.consumption(),
        runlimit_core::ConsumptionStatus::NotConsumed
    );
    let runlimit_postgres::CheckError::StorageInvariant(error) = error else {
        panic!("expected storage invariant")
    };
    assert_eq!(
        error.detail(),
        "attempt completion metadata contradicts its outcome"
    );
    assert!(std::error::Error::source(&error).is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT failures FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    assert!(matches!(
        limiter.admit(s).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { .. })
    ));
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn malformed_completion_response_retains_decode_source_and_rolls_back() {
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let s = user(&p);
    let r = receipt(limiter.admit(s).await.unwrap());
    sqlx::raw_sql("ALTER TABLE runlimit_attempts ALTER COLUMN failures DROP NOT NULL; CREATE FUNCTION null_attempt_completion() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN NEW.failures=NULL; RETURN NEW; END $$; CREATE TRIGGER null_attempt_completion BEFORE UPDATE ON runlimit_attempts FOR EACH ROW EXECUTE FUNCTION null_attempt_completion();").execute(&db.pool).await.unwrap();
    let error = limiter
        .complete(r, AttemptOutcome::Success)
        .await
        .unwrap_err();
    assert_eq!(
        error.consumption(),
        runlimit_core::ConsumptionStatus::NotConsumed
    );
    let runlimit_postgres::CheckError::StorageInvariant(error) = error else {
        panic!("expected storage invariant")
    };
    assert_eq!(error.detail(), "decode attempt completion response");
    assert!(
        std::error::Error::source(&error)
            .is_some_and(|source| source.downcast_ref::<sqlx::Error>().is_some())
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT failures FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    assert!(matches!(
        limiter.admit(s).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::Busy { .. })
    ));
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn lowered_capacity_reclaims_expired_rows_across_denied_cleanup_batches() {
    let db = database().await;
    let broad = db.attempt_limiter();
    let narrow = db.attempt_limiter().with_config(
        PostgresConfig::new()
            .with_maximum_rows_per_shard(1)
            .unwrap(),
    );
    let p = policy();
    let subjects = subjects_in_one_shard::<34>(&p);
    for &subject in &subjects[..33] {
        drop(receipt(broad.admit(subject).await.unwrap()));
    }
    sqlx::query("UPDATE runlimit_attempts SET lease_until_ms=0")
        .execute(&db.pool)
        .await
        .unwrap();
    let fresh = subjects[33];
    assert!(matches!(
        narrow.admit(fresh).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::StorageCapacity)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        17
    );
    assert!(matches!(
        narrow.admit(fresh).await.unwrap(),
        AttemptAdmission::Denied(AttemptDenial::StorageCapacity)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        1
    );
    drop(receipt(narrow.admit(fresh).await.unwrap()));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runlimit_attempts")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        1
    );
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn rolled_back_savepoint_invalidates_claim_even_in_same_transaction() {
    use sqlx::Acquire;
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let r = receipt(limiter.admit(user(&p)).await.unwrap());
    let mut outer = db.pool.begin().await.unwrap();
    let xid_before: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text")
        .fetch_one(&mut *outer)
        .await
        .unwrap();
    let mut savepoint = outer.begin().await.unwrap();
    let PgAttemptClaimResult::Claimed(claim) =
        low_level::claim_in(&mut *savepoint, r).await.unwrap()
    else {
        panic!()
    };
    savepoint.rollback().await.unwrap();
    let xid_after: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text")
        .fetch_one(&mut *outer)
        .await
        .unwrap();
    assert_eq!(xid_before, xid_after);
    sqlx::query("UPDATE runlimit_attempts SET lease_until_ms=0,failures=2")
        .execute(&mut *outer)
        .await
        .unwrap();
    assert_eq!(
        low_level::finish_in(&mut *outer, claim, AttemptOutcome::Success)
            .await
            .unwrap(),
        StagedAttemptCompletion::Stale
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT failures FROM runlimit_attempts")
            .fetch_one(&mut *outer)
            .await
            .unwrap(),
        2
    );
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT lease_token IS NOT NULL FROM runlimit_attempts")
            .fetch_one(&mut *outer)
            .await
            .unwrap()
    );
    outer.rollback().await.unwrap();
    db.teardown().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn released_savepoint_preserves_claim_and_lock_past_admission_expiry() {
    use sqlx::Acquire;
    let db = database().await;
    let limiter = db.attempt_limiter();
    let p = policy();
    let r = receipt(limiter.admit(user(&p)).await.unwrap());
    let mut outer = db.pool.begin().await.unwrap();
    let mut savepoint = outer.begin().await.unwrap();
    let PgAttemptClaimResult::Claimed(claim) =
        low_level::claim_in(&mut *savepoint, r).await.unwrap()
    else {
        panic!()
    };
    savepoint.commit().await.unwrap();
    sqlx::query("UPDATE runlimit_attempts SET lease_until_ms=0")
        .execute(&mut *outer)
        .await
        .unwrap();
    assert!(matches!(
        low_level::finish_in(&mut *outer, claim, AttemptOutcome::Success)
            .await
            .unwrap(),
        StagedAttemptCompletion::Applied(_)
    ));
    outer.commit().await.unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT lease_token IS NULL AND failures=0 FROM runlimit_attempts"
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    );
    db.teardown().await;
}
