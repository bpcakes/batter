//! Where a receipt completes: a receipt carries the pool and schema of the
//! limiter that issued it, so another limiter, in another schema or another
//! database, completes it there and leaves any copy of its reservation alone,
//! and the low-level seam, pinned to another schema, matches no row.

use std::str::FromStr as _;

use sqlx::postgres::PgConnectOptions;

use super::*;

/// The stored attempt columns, the generated capacity shard aside.
const COPIED: &str = "config_fingerprint, subject_key, capacity_slot, failures, \
    last_failure_ms, retry_at_ms, quiet_ms, lease_until_ms, lease_token";

// Two attempt limiters may share a pool and use different schemas, and the
// other schema holds a copy of each live reservation.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL"]
async fn a_receipt_is_completed_only_in_its_own_schema() {
    let admin = admin_pool(2).await;
    let issuing = unique("rl_issuing");
    let other = unique("rl_other");
    administer(
        &admin,
        format!("CREATE SCHEMA {issuing}; CREATE SCHEMA {other}"),
    )
    .await;
    let first =
        PostgresAttemptLimiter::new(admin.clone(), PostgresSchema::new(issuing.clone()).unwrap());
    let second =
        PostgresAttemptLimiter::new(admin.clone(), PostgresSchema::new(other.clone()).unwrap());
    first.migrate().await.expect("migrate the issuing schema");
    second.migrate().await.expect("migrate the other schema");
    let policy = attempt_policy();
    let hasher = KeyHasher::new([7; 32]).unwrap();
    let mut receipts = Vec::new();
    for label in [&b"completed"[..], b"claimed", b"low-level"] {
        let AttemptAdmission::Admitted(receipt) = first
            .admit(hasher.hash_attempt_for(&policy, label))
            .await
            .expect("admit")
        else {
            panic!("a new subject is admitted");
        };
        receipts.push(receipt);
    }
    administer(
        &admin,
        format!(
            "INSERT INTO {other}.runlimit_attempts ({COPIED}) \
             SELECT {COPIED} FROM {issuing}.runlimit_attempts"
        ),
    )
    .await;
    let low_level_receipt = receipts.pop().expect("three receipts");
    let claimed_receipt = receipts.pop().expect("three receipts");
    let completed_receipt = receipts.pop().expect("three receipts");
    let elsewhere = second
        .complete(completed_receipt, AttemptOutcome::Success)
        .await;
    let completed_subject = hasher.hash_attempt_for(&policy, b"completed");
    let released = first.admit(completed_subject).await;
    let copy_kept = second.admit(completed_subject).await;
    let mut transaction = admin.begin().await.expect("begin the caller's transaction");
    let _pin = low_level::pin_in(
        &mut *transaction,
        &PostgresSchema::new(other.clone()).unwrap(),
    )
    .await
    .expect("pin the other schema");
    let claimed = low_level::claim_in(&mut *transaction, claimed_receipt).await;
    let completed = low_level::complete_in(
        &mut *transaction,
        low_level_receipt,
        AttemptOutcome::Success,
    )
    .await;
    transaction
        .commit()
        .await
        .expect("commit the caller's transaction");
    let still_leased = first
        .admit(hasher.hash_attempt_for(&policy, b"claimed"))
        .await;
    administer(
        &admin,
        format!("DROP SCHEMA {issuing} CASCADE; DROP SCHEMA {other} CASCADE"),
    )
    .await;
    assert!(
        matches!(elsewhere, Ok(AttemptCompletionResult::Applied(_))),
        "the other limiter completes the receipt in its own schema: {elsewhere:?}"
    );
    assert!(
        matches!(released, Ok(AttemptAdmission::Admitted(_))),
        "the issuing schema's lease is released: {released:?}"
    );
    assert!(
        matches!(copy_kept, Ok(AttemptAdmission::Denied(_))),
        "the other schema's copy is untouched: {copy_kept:?}"
    );
    assert!(
        matches!(claimed, Ok(PgAttemptClaimResult::Stale)),
        "claim_in under another schema's pin: {claimed:?}"
    );
    assert!(
        matches!(completed, Ok(StagedAttemptCompletion::Stale)),
        "complete_in under another schema's pin: {completed:?}"
    );
    assert!(
        matches!(still_leased, Ok(AttemptAdmission::Denied(_))),
        "the issuing schema's lease is untouched: {still_leased:?}"
    );
}

// Two attempt limiters may use the same schema name in different databases,
// and the other database holds a copy of the live reservation; the schema
// name alone cannot tell the two stores apart.
#[tokio::test]
#[ignore = "requires RUNLIMIT_POSTGRES_TEST_DATABASE_URL with a login that may create databases"]
async fn a_receipt_is_completed_only_in_its_own_database() {
    let admin = admin_pool(2).await;
    let may_create_databases: bool = sqlx::query_scalar(
        "SELECT rolsuper OR rolcreatedb FROM pg_catalog.pg_roles WHERE rolname = current_user",
    )
    .fetch_one(&admin)
    .await
    .expect("read the login's role attributes");
    assert!(
        may_create_databases,
        "this case needs a test login that may create databases (superuser or CREATEDB)"
    );
    let name = unique("rl_store");
    let database = unique("rl_store_db");
    administer(&admin, format!("CREATE SCHEMA {name}")).await;
    // CREATE DATABASE cannot run inside a multi-statement batch.
    administer(&admin, format!("CREATE DATABASE {database}")).await;
    let url = std::env::var(TEST_DATABASE_URL).expect("RUNLIMIT_POSTGRES_TEST_DATABASE_URL");
    let other_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(
            PgConnectOptions::from_str(&url)
                .expect("parse the integration-test database URL")
                .database(&database),
        )
        .await
        .expect("connect to the other database");
    administer(&other_pool, format!("CREATE SCHEMA {name}")).await;
    let schema = PostgresSchema::new(name.clone()).unwrap();
    let issuing = PostgresAttemptLimiter::new(admin.clone(), schema.clone());
    let other = PostgresAttemptLimiter::new(other_pool.clone(), schema);
    issuing
        .migrate()
        .await
        .expect("migrate the issuing database");
    other.migrate().await.expect("migrate the other database");
    let policy = attempt_policy();
    let subject = KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(&policy, b"user");
    let AttemptAdmission::Admitted(receipt) = issuing.admit(subject).await.expect("admit") else {
        panic!("a new subject is admitted");
    };
    let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT pg_catalog.row_to_json(r)::pg_catalog.text FROM {name}.runlimit_attempts r"
    )))
    .fetch_one(&admin)
    .await
    .expect("read the live reservation");
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO {name}.runlimit_attempts ({COPIED}) SELECT {COPIED} \
         FROM pg_catalog.json_populate_record(NULL::{name}.runlimit_attempts, $1::pg_catalog.json)"
    )))
    .bind(row)
    .execute(&other_pool)
    .await
    .expect("copy the live reservation into the other database");
    let completed = other.complete(receipt, AttemptOutcome::Success).await;
    let released = issuing.admit(subject).await;
    let copy_kept = other.admit(subject).await;
    other_pool.close().await;
    administer(&admin, format!("DROP DATABASE {database} WITH (FORCE)")).await;
    administer(&admin, format!("DROP SCHEMA {name} CASCADE")).await;
    assert!(
        matches!(completed, Ok(AttemptCompletionResult::Applied(_))),
        "the other limiter completes the receipt in its own database: {completed:?}"
    );
    assert!(
        matches!(released, Ok(AttemptAdmission::Admitted(_))),
        "the issuing database's lease is released: {released:?}"
    );
    assert!(
        matches!(copy_kept, Ok(AttemptAdmission::Denied(_))),
        "the other database's copy is untouched: {copy_kept:?}"
    );
}
