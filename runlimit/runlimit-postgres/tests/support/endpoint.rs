use sqlx::postgres::PgConnectOptions;

pub const TEST_DATABASE_URL: &str = "RUNLIMIT_POSTGRES_TEST_DATABASE_URL";

/// Native Runlimit's live-test boundary, shared by integration and statement tests.
pub fn test_connect_options() -> PgConnectOptions {
    for name in ["PGHOSTADDR", "PGHOST", "PGPORT", "PGDATABASE"] {
        assert!(
            std::env::var_os(name).is_none(),
            "unset {name} when selecting a PostgreSQL target by {TEST_DATABASE_URL}"
        );
    }
    std::env::var(TEST_DATABASE_URL)
        .expect("live tests require RUNLIMIT_POSTGRES_TEST_DATABASE_URL")
        .parse()
        .unwrap_or_else(|_| panic!("invalid RUNLIMIT_POSTGRES_TEST_DATABASE_URL"))
}
