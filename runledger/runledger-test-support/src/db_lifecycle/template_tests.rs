use super::*;

#[tokio::test]
async fn versioned_databases_are_independent_and_match_the_bundled_history() {
    let _guard = LIFECYCLE_TEST_LOCK.lock().await;
    let migrator = sqlx::migrate::Migrator::new(runledger_migrations_dir())
        .await
        .expect("load bundled history");
    let versions = [202605180001, 202608240002, 202605180001];
    for version in versions {
        let (pool, database) = setup_ephemeral_pool_through("history", 1, version).await;
        let expected: Vec<_> = migrator
            .iter()
            .filter(|m| m.migration_type.is_up_migration() && m.version <= version)
            .map(|m| (m.version, m.checksum.to_vec()))
            .collect();
        let history = sqlx::query_as::<_, (i64, Vec<u8>)>(
            "SELECT version, checksum FROM _sqlx_migrations WHERE success ORDER BY version",
        )
        .fetch_all(&pool)
        .await
        .expect("read migration history");
        assert_eq!(history, expected);
        sqlx::raw_sql("CREATE TABLE fixture_private(id int); DELETE FROM _sqlx_migrations")
            .execute(&pool)
            .await
            .expect("data and history are private to this lease");
        teardown_ephemeral_pool(pool, database).await;
    }
}
