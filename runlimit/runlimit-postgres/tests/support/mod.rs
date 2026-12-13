#![allow(
    dead_code,
    reason = "each live suite compiles this module and uses a different subset"
)]

use std::{
    borrow::Cow,
    error::Error as StdError,
    process,
    str::FromStr as _,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use runlimit_core::{
    ConsumptionStatus, KeyHasher, RateLimitPolicy, SubjectKey,
    attempts::{AttemptAdmission, AttemptPolicy, AttemptSubject},
};
use runlimit_postgres::{
    CheckError, PostgresLimiter, PostgresSchema, StorageInvariantError,
    attempts::{PgAttemptReceipt, PostgresAttemptLimiter},
};
use sqlx::{
    AssertSqlSafe, PgPool,
    error::DatabaseError,
    postgres::{PgConnectOptions, PgPoolOptions},
};

pub const TEST_DATABASE_URL: &str = "RUNLIMIT_POSTGRES_TEST_DATABASE_URL";

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

pub fn database_url() -> String {
    assert!(
        std::env::var_os("PGHOSTADDR").is_none(),
        "unset PGHOSTADDR before running runlimit-postgres live tests"
    );
    std::env::var(TEST_DATABASE_URL)
        .expect("RUNLIMIT_POSTGRES_TEST_DATABASE_URL is required for ignored integration tests")
}

pub fn default_schema() -> PostgresSchema {
    PostgresSchema::new("public").expect("public is a valid limiter schema")
}

pub async fn admin_pool(maximum_connections: u32) -> PgPool {
    let options = PgConnectOptions::from_str(&database_url())
        .expect("parse the integration-test database URL")
        .options([("search_path", "public")]);
    PgPoolOptions::new()
        .max_connections(maximum_connections)
        .connect_with(options)
        .await
        .expect("connect to integration-test PostgreSQL")
}

pub struct IsolatedSchema {
    pub admin_pool: PgPool,
    pub pool: PgPool,
    pub schema: String,
    additional_pools: Vec<PgPool>,
}

impl IsolatedSchema {
    pub async fn create(label: &str, maximum_connections: u32) -> Self {
        Self::create_with_admin(admin_pool(2).await, label, maximum_connections).await
    }

    pub async fn with_attempts(label: &str, maximum_connections: u32) -> Self {
        let db = Self::create(label, maximum_connections).await;
        db.attempt_limiter()
            .migrate()
            .await
            .expect("migrate attempts schema");
        db
    }

    pub async fn create_with_admin(
        admin_pool: PgPool,
        label: &str,
        maximum_connections: u32,
    ) -> Self {
        let schema = format!(
            "runlimit_{label}_{}_{}_{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock is after the Unix epoch")
                .as_nanos(),
            NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed)
        );
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin_pool)
            .await
            .expect("create isolated test schema");
        let pool = Self::schema_bound_pool(&schema, maximum_connections).await;

        Self {
            admin_pool,
            pool,
            schema,
            additional_pools: Vec::new(),
        }
    }

    async fn schema_bound_pool(schema: &str, maximum_connections: u32) -> PgPool {
        let connection_schema = schema.to_owned();
        let pool = PgPoolOptions::new()
            .max_connections(maximum_connections)
            .after_connect(move |connection, _metadata| {
                let search_path_sql = format!("SET search_path = {connection_schema}, pg_catalog");
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(search_path_sql))
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&database_url())
            .await
            .expect("connect isolated-schema pool");
        let search_path = sqlx::query_scalar::<_, Vec<String>>("SELECT current_schemas(false)")
            .fetch_one(&pool)
            .await
            .expect("read isolated-schema search path");
        assert_eq!(search_path, [schema, "pg_catalog"]);
        pool
    }

    pub fn limiter_schema(&self) -> PostgresSchema {
        PostgresSchema::new(self.schema.clone()).expect("fixture schema names are valid")
    }

    pub fn fixed_window_limiter(&self) -> PostgresLimiter {
        PostgresLimiter::new(self.pool.clone(), self.limiter_schema())
    }

    pub fn attempt_limiter(&self) -> PostgresAttemptLimiter {
        PostgresAttemptLimiter::new(self.pool.clone(), self.limiter_schema())
    }

    pub async fn additional_pool(&mut self, maximum_connections: u32) -> PgPool {
        let pool = Self::schema_bound_pool(&self.schema, maximum_connections).await;
        self.additional_pools.push(pool.clone());
        pool
    }

    pub async fn teardown(self) {
        for pool in self.additional_pools {
            pool.close().await;
            assert!(
                pool.is_closed(),
                "additional pool must close before schema drop"
            );
        }
        self.pool.close().await;
        assert!(
            self.pool.is_closed(),
            "primary pool must close before schema drop"
        );
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin_pool)
        .await
        .expect("drop isolated test schema");
        self.admin_pool.close().await;
        assert!(self.admin_pool.is_closed(), "admin pool must close last");
    }
}

pub fn key_in_capacity_shard<P: RateLimitPolicy>(
    policy: &P,
    capacity_shard: u8,
    fill: u8,
) -> SubjectKey {
    let mut digest = [fill; 32];
    digest[0] = policy.fingerprint().as_bytes()[0] ^ capacity_shard;
    SubjectKey::from_digest(digest)
}

pub fn capacity_shard_for<P: RateLimitPolicy>(policy: &P, subject: SubjectKey) -> i16 {
    i16::from(policy.fingerprint().as_bytes()[0] ^ subject.as_bytes()[0])
}

pub fn user(policy: &AttemptPolicy) -> AttemptSubject<'_> {
    KeyHasher::new([7; 32])
        .unwrap()
        .hash_attempt_for(policy, b"user")
}

pub async fn admit(
    limiter: &PostgresAttemptLimiter,
    subject: AttemptSubject<'_>,
) -> PgAttemptReceipt {
    match limiter.admit(subject).await.unwrap() {
        AttemptAdmission::Admitted(receipt) => receipt,
        AttemptAdmission::Denied(denial) => panic!("unexpected denial {denial:?}"),
    }
}

#[track_caller]
fn invariant<'a>(error: &'a CheckError, detail: &str) -> &'a StorageInvariantError {
    assert_eq!(error.consumption(), ConsumptionStatus::NotConsumed);
    let CheckError::StorageInvariant(invariant) = error else {
        panic!("expected a storage invariant, got {error:?}")
    };
    assert_eq!(invariant.detail(), detail);
    invariant
}

#[track_caller]
pub fn assert_semantic_invariant(error: &CheckError, detail: &str) {
    assert!(invariant(error, detail).source().is_none());
}

#[track_caller]
pub fn assert_decode_invariant(error: &CheckError, detail: &str) {
    let source = invariant(error, detail)
        .source()
        .expect("missing decode error");
    assert!(source.is::<sqlx::Error>());
}

pub fn source_sqlstate(error: &(dyn StdError + 'static)) -> Option<String> {
    let mut current = error.source();
    while let Some(source) = current {
        if let Some(sqlx_error) = source.downcast_ref::<sqlx::Error>() {
            return sqlx_error
                .as_database_error()
                .and_then(DatabaseError::code)
                .map(Cow::into_owned);
        }
        current = source.source();
    }
    None
}

pub async fn backend_pid(pool: &PgPool) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pool)
        .await
        .expect("query backend pid")
}
