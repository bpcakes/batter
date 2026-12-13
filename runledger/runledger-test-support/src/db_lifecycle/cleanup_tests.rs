use super::*;

const ADMITTED_URL: &str = "RUNLEDGER_CLEANUP_TEST_ADMITTED_URL";
const CHILD_TEST_NAME: &str = "db_lifecycle::cleanup_tests::acquired_cleanup_child";

#[test]
fn with_database_name_ignores_slashes_in_query_or_fragment() {
    assert_eq!(
        with_database_name("postgres://u:p@db.invalid:5432/postgres", "lease_1"),
        "postgres://u:p@db.invalid:5432/lease_1"
    );
    assert_eq!(
        with_database_name(
            "postgres://u:p@db.invalid:5432/postgres?sslrootcert=/etc/ssl/ca.pem#a/b",
            "lease_1",
        ),
        "postgres://u:p@db.invalid:5432/lease_1?sslrootcert=/etc/ssl/ca.pem"
    );
    assert_eq!(
        with_database_name(
            "postgres://u:p@db.invalid:5432/postgres#a/b?ignored=1",
            "lease_1",
        ),
        "postgres://u:p@db.invalid:5432/lease_1"
    );
}

#[tokio::test]
async fn acquired_cleanup_retains_admin_options_and_exact_names() {
    // Transfer the admitted endpoint to a child whose environment sets
    // read-only transactions. The test runner and concurrent fixtures keep
    // their original environment.
    let _guard = LIFECYCLE_TEST_LOCK.lock().await;
    let _budget = acquire_test_db_connection_budget(2).await;
    let url = admin_database_url().await;
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", CHILD_TEST_NAME, "--ignored"])
        .env(ADMITTED_URL, url)
        .env("PGOPTIONS", "-c default_transaction_read_only=on")
        .output()
        .expect("launch cleanup probe");
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "cleanup probe failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "helper entrypoint launched explicitly by acquired_cleanup_retains_admin_options_and_exact_names"]
async fn acquired_cleanup_child() {
    let url = std::env::var(ADMITTED_URL).expect("admitted URL transferred by parent test");

    // Enter with already-resolved read/write admin options. Reparsing the URL
    // during teardown would inherit PGOPTIONS and run DROP in a read-only
    // transaction.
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
        let DatabaseCleanup::Armed { admin, .. } = &db.cleanup else {
            panic!("new database has no cleanup");
        };
        let retained = admin.clone();
        assert_eq!(retained.size(), 1, "retain the CREATE connection");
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
        assert!(
            retained.is_closed(),
            "close admin before releasing its permit"
        );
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
    let _guard = LIFECYCLE_TEST_LOCK.lock().await;
    let _budget = acquire_test_db_connection_budget(2).await;
    let admin: PgConnectOptions = admin_database_url()
        .await
        .parse()
        .expect("resolve fixture admin");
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
    let still_exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM pg_catalog.pg_database WHERE datname::text = $1)",
    )
    .bind(&name)
    .fetch_one(&pool)
    .await;
    pool.close().await;
    cleanup.expect("remove the exact database");
    attempt.expect("nonexistent database is a no-op");
    assert!(retained.expect("observe the database at the identifier limit"));
    assert!(
        !still_exists.expect("observe database removal after exact cleanup"),
        "exact cleanup must remove the database"
    );
}

#[tokio::test]
async fn failed_teardown_releases_permit_without_spawning_duplicate_drop() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind local listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let address = listener.local_addr().expect("listener address");
    let connections = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let (counter, stop) = (Arc::clone(&connections), Arc::clone(&done));
    let server = std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    counter.fetch_add(1, Ordering::SeqCst);
                    drop(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let permits = Arc::new(Semaphore::new(1));
    let permit = permits.clone().acquire_owned().await.expect("permit");
    let admin = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .hostaddr(address.ip())
        .port(address.port())
        .username("runledger")
        .database("postgres")
        .ssl_mode(sqlx::postgres::PgSslMode::Disable);
    let database = EphemeralDatabase {
        name: DatabaseName::generate("failed_teardown"),
        url: format!("postgres://runledger@{address}/failed_teardown"),
        cleanup: DatabaseCleanup::Armed {
            admin: PgPoolOptions::new()
                .max_connections(1)
                .connect_lazy_with(admin),
            permit,
        },
    };

    assert!(database.teardown().await.is_err(), "teardown must fail");
    assert_eq!(permits.available_permits(), 1, "permit released on return");
    tokio::time::sleep(Duration::from_millis(50)).await;
    done.store(true, Ordering::Release);
    server.join().expect("join listener");
    assert_eq!(connections.load(Ordering::SeqCst), 1, "no duplicate drop");
}
