use sqlx::{ConnectOptions, Database, Postgres, postgres::PgConnectOptions};
use url::Url;

pub const TEST_DATABASE_URL: &str = "RUNLIMIT_POSTGRES_TEST_DATABASE_URL";

/// Native Runlimit's live-test boundary, shared by integration and statement tests.
pub fn test_connect_options() -> PgConnectOptions {
    for name in ["PGHOSTADDR", "PGHOST", "PGPORT", "PGDATABASE"] {
        assert!(
            std::env::var_os(name).is_none(),
            "unset {name} when selecting a PostgreSQL target by {TEST_DATABASE_URL}"
        );
    }
    let input = std::env::var(TEST_DATABASE_URL)
        .unwrap_or_else(|_| panic!("live tests require a Unicode {TEST_DATABASE_URL}"));
    let url = Url::parse(&input).unwrap_or_else(|_| panic!("invalid {TEST_DATABASE_URL}"));
    assert!(
        url.has_authority() && Postgres::URL_SCHEMES.contains(&url.scheme()),
        "invalid {TEST_DATABASE_URL}"
    );
    let options = tracing::dispatcher::with_default(&tracing::Dispatch::none(), || {
        PgConnectOptions::from_url(&url)
    })
    .unwrap_or_else(|_| panic!("invalid {TEST_DATABASE_URL}"));
    // PostgreSQL uses the login as the database when the URL names none.
    if options.get_database().is_none_or(str::is_empty)
        && url.username().is_empty()
        && !url.query_pairs().any(|(key, _)| key == "user")
    {
        assert!(
            std::env::var_os("PGUSER").is_none(),
            "unset PGUSER or name the database or login in {TEST_DATABASE_URL}"
        );
    }
    options
}
