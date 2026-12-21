use sqlx::PgPool;

/// Logs the server version for a test and returns PostgreSQL's numeric version.
///
/// # Panics
/// Panics if the database cannot report its version.
pub async fn record_postgres_server_version(pool: &PgPool, diagnostic: &str) -> i32 {
    let (server_version, server_version_num) = sqlx::query_as::<_, (String, i32)>(
        "SELECT current_setting('server_version'), current_setting('server_version_num')::int",
    )
    .fetch_one(pool)
    .await
    .expect("read PostgreSQL server version");
    eprintln!(
        "{diagnostic} PostgreSQL server_version={server_version}, server_version_num={server_version_num}"
    );
    server_version_num
}

/// Records the server version for a test pinned to PostgreSQL 18.
///
/// # Panics
/// Panics if the server version is unavailable or the major version differs from 18.
pub async fn assert_postgres_18(pool: &PgPool, diagnostic: &str) {
    let version = record_postgres_server_version(pool, diagnostic).await;
    assert_eq!(
        version / 10_000,
        18,
        "{diagnostic} must run on PostgreSQL 18"
    );
}
