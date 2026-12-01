use super::*;

const ADMITTED_URL: &str = "RUNLEDGER_CLEANUP_TEST_ADMITTED_URL";

#[tokio::test]
async fn acquired_cleanup_survives_refused_environment() {
    // Transfer the admitted endpoint to a child configured for read-only transactions.
    // The test runner and other concurrent fixtures keep their original environment.
    let Ok(url) = std::env::var(ADMITTED_URL) else {
        let url = admin_database_url().await;
        let thread = std::thread::current();
        let name = thread.name().expect("libtest names the test thread");
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", name])
            .env(ADMITTED_URL, url)
            .env("PGOPTIONS", "-c default_transaction_read_only=on")
            .output()
            .expect("launch cleanup probe");
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "cleanup probe failed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    };

    let refusal = tokio::spawn(admin_database_url())
        .await
        .expect_err("new fixture work must be refused");
    let message = refusal
        .into_panic()
        .downcast::<String>()
        .expect("fixture admission diagnostic");
    assert!(message.contains("unset PGOPTIONS for Runledger PostgreSQL fixtures"));

    // Enter at the point where acquisition already has its resolved options.
    // Restore the admitted read/write profile while leaving native host
    // resolution intact. Reparsing the URL during teardown would make DROP
    // run in a read-only transaction.
    let admin = url
        .parse::<PgConnectOptions>()
        .expect("transferred fixture endpoint")
        .options([("default_transaction_read_only", "off")]);
    let catalog = connect_admin_pool(admin.clone())
        .await
        .expect("catalog connection");
    let permits = Arc::new(Semaphore::new(1));
    for explicit in [true, false] {
        let permit = permits
            .clone()
            .acquire_owned()
            .await
            .expect("cleanup permit");
        let db = create_database_at(
            &url,
            admin.clone(),
            "retained_cleanup_",
            permit,
            DEFAULT_TEMPLATE,
        )
        .await
        .expect("create on admitted endpoint");
        let name = db.name().to_owned();
        assert!(
            name.contains("__"),
            "exercise exact generated name preservation"
        );
        if explicit {
            db.teardown().await.expect("await teardown");
        } else {
            drop(db);
        }
        let _released = tokio::time::timeout(std::time::Duration::from_secs(10), permits.acquire())
            .await
            .expect("cleanup finished")
            .expect("permit released");
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_database WHERE datname = $1)")
                .bind(name)
                .fetch_one(&catalog)
                .await
                .expect("observe original database");
        assert!(
            !exists,
            "cleanup released its permit while the database still existed"
        );
    }
    catalog.close().await;
}

#[tokio::test]
async fn standalone_cleanup_ignores_a_longer_name_with_an_existing_prefix() {
    let admin = fixture_options(admin_database_url().await).expect("resolve fixture admin");
    let pool = connect_admin_pool(admin)
        .await
        .expect("connect fixture admin");
    let limit: i32 = sqlx::query_scalar("SELECT current_setting('max_identifier_length')::int")
        .fetch_one(&pool)
        .await
        .expect("server identifier length");
    let mut name = DatabaseName::generate("exact_cleanup_").as_str().to_owned();
    name.extend(std::iter::repeat_n('x', limit as usize - name.len()));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&pool)
        .await
        .expect("create the database at the identifier limit");

    let attempt = drop_database(&format!("{name}z")).await;
    let retained = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM pg_catalog.pg_database WHERE datname::text = $1)",
    )
    .bind(&name)
    .fetch_one(&pool)
    .await;
    let cleanup = drop_database(&name).await;
    pool.close().await;
    cleanup.expect("remove the exact database");
    attempt.expect("nonexistent database is a no-op");
    assert!(retained.expect("observe the database at the identifier limit"));
}
