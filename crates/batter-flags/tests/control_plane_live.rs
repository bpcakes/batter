//! Control-plane registration and heartbeats on PostgreSQL 18.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

use std::time::Duration;

use batter_core::{
    cleanup::CleanupBudget,
    lifecycle::{ShutdownBudget, Supervisor},
    settings::SettingsSource,
};
use batter_flags::{
    control_plane::{
        ApplicationName, BuildId, ControlPlaneStore, FileProblem, Gate, HeartbeatCadence,
        LastGoodStatus, LatestRead, LoadPolicy, LoaderState, Presence, RefreshTiming,
        RegisteredFlags, Served, SnapshotDirectory, SnapshotFilePath, StartupFile, register_in,
    },
    core::{CatalogBuilder, CivilDate, SafeState, SettingsPrefix, StaleRule, Version},
    declared,
    grants::{FlagsGrant, FlagsOperation, FlagsRole, grant_fragment},
    postgres::{
        CREATE_FLAGS_SQL, INDEX_AUDIT_BY_FLAG_SQL, PUBLICATION_IDENTITY_SQL, PooledStore,
        StoreTiming,
    },
};
use batter_sqlx::{PgProfiledPool, PgSessionProfile, pool_in};
use postgres_test_harness::{DatabaseLease, HarnessConfig, PostgresHarness};
use sqlx::{
    Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::time::Instant;

const SECOND: Duration = Duration::from_secs(1);

async fn database() -> (PostgresHarness, DatabaseLease, sqlx::PgPool) {
    let url = std::env::var("BATTER_FLAGS_POSTGRES_TEST_DATABASE_URL")
        .expect("explicit disposable PostgreSQL 18 URL required");
    let harness = PostgresHarness::start(
        HarnessConfig::new("batter_flags_cp")
            .unwrap()
            .with_admin_database_url(url),
    )
    .await
    .unwrap();
    let lease = harness.empty_database().await.unwrap();
    let migrator = PgPoolOptions::new()
        .connect(lease.database_url())
        .await
        .unwrap();
    (harness, lease, migrator)
}

fn timing() -> StoreTiming {
    StoreTiming::new(SECOND, SECOND, SECOND, SECOND).unwrap()
}

fn defaults() -> LoadPolicy {
    LoadPolicy::start_on_defaults(RefreshTiming::new(SECOND * 5, SECOND * 20).unwrap())
}

fn register(
    supervisor: &mut Supervisor,
    lease: &DatabaseLease,
    login: &str,
    serving: &str,
    policy: LoadPolicy,
) -> (PgProfiledPool, RegisteredFlags) {
    let options: PgConnectOptions = lease.database_url().parse().unwrap();
    let profile = PgSessionProfile::new(
        login.to_owned(),
        serving.to_owned(),
        vec!["public".into()],
        batter_sqlx::PgSessionTimeouts::disabled(),
    )
    .unwrap();
    let pool = pool_in(
        supervisor.reserve_cleanup("database").unwrap(),
        PgPoolOptions::new().max_connections(4),
        options.username(login),
        profile,
    )
    .unwrap();
    let presence = Presence::new(
        ApplicationName::new("service").unwrap(),
        BuildId::new("1.0.0+live").unwrap(),
        HeartbeatCadence::new(SECOND * 5, SECOND * 60).unwrap(),
    );
    let flags = register_in(
        supervisor,
        ControlPlaneStore::new(&pool, timing()),
        resolved(),
        policy,
        presence,
    )
    .unwrap();
    (pool, flags)
}

async fn revision_one(db: &sqlx::PgPool) {
    sqlx::query("CREATE SCHEMA flags")
        .execute(db)
        .await
        .unwrap();
    sqlx::raw_sql(CREATE_FLAGS_SQL).execute(db).await.unwrap();
    sqlx::raw_sql(INDEX_AUDIT_BY_FLAG_SQL)
        .execute(db)
        .await
        .unwrap();
}

async fn grant_revision_one_reads(db: &sqlx::PgPool, serving: &str) {
    let prune = grants(
        serving,
        FlagsGrant::operations(FlagsOperation::PresencePrune, []),
    );
    // Let the loader judge revision 1 without granting a snapshot read on revision 2.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "{prune} GRANT SELECT (singleton, version, schema_revision) ON flags.flag_control TO {serving}"
    )))
    .execute(db)
    .await
    .unwrap();
}

async fn upgrade_with_presence(db: &sqlx::PgPool, serving: &str) {
    let presence = grants(
        serving,
        FlagsGrant::operations(FlagsOperation::Presence, []),
    );
    let mut upgrade = db.begin().await.unwrap();
    sqlx::raw_sql(PUBLICATION_IDENTITY_SQL)
        .execute(&mut *upgrade)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(presence))
        .execute(&mut *upgrade)
        .await
        .unwrap();
    upgrade.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn the_first_heartbeat_checks_the_schema_without_a_loader_verdict() {
    let (harness, lease, db) = database().await;
    revision_one(&db).await;
    let (login, serving) = roles(&db).await;
    // Deny the loader its version column so scheduler order cannot supply a schema verdict.
    let prune = grants(
        &serving,
        FlagsGrant::operations(FlagsOperation::PresencePrune, []),
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "{prune} GRANT SELECT (singleton, schema_revision) ON flags.flag_control TO {serving}"
    )))
    .execute(&db)
    .await
    .unwrap();
    let mut supervisor = supervisor();
    let (_pool, flags) = register(&mut supervisor, &lease, &login, &serving, defaults());
    let running = supervisor.start();
    running.status().wait_ready().await.unwrap();
    wait_until(|| flags.presence().skipped > 0 || flags.presence().has_failures()).await;
    assert_eq!(flags.status().latest_read, LatestRead::NoRead);
    assert!(!flags.presence().has_failures(), "{:?}", flags.presence());
    assert_eq!(flags.presence().succeeded, 0);
    let catalogs: i64 = sqlx::query_scalar("SELECT count(*) FROM flags.flag_catalogs")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(catalogs, 0);

    upgrade_with_presence(&db, &serving).await;
    wait_until(|| flags.presence().succeeded > 0 || flags.presence().has_failures()).await;
    assert!(!flags.presence().has_failures(), "{:?}", flags.presence());
    assert_eq!(flags.status().latest_read, LatestRead::NoRead);
    let source: String = sqlx::query_scalar(
        "SELECT snapshot_source FROM flags.flag_processes WHERE process_id = $1",
    )
    .bind(flags.process().as_uuid())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(source, "not_loaded");

    sqlx::raw_sql(sqlx::AssertSqlSafe(grants(
        &serving,
        FlagsRole::ServingProcess.into(),
    )))
    .execute(&db)
    .await
    .unwrap();
    wait_until(|| flags.status().satisfies(Gate::Fresh)).await;
    assert_heartbeat_row(&db, flags.process().as_uuid()).await;
    running.shutdown_checked().await.unwrap();
    drop_roles(&db, &login, &serving).await;
    db.close().await;
    lease.cleanup().await.unwrap();
    harness.shutdown().await.unwrap();
}

async fn wait_until(done: impl Fn() -> bool) {
    tokio::time::timeout(SECOND * 15, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
}

struct SavedSnapshot(std::path::PathBuf);

impl SavedSnapshot {
    fn set_version(&self, version: u64) {
        use sha2::{Digest, Sha256};
        let path = self.0.join("last-good.bfsn");
        let mut bytes = std::fs::read(&path).unwrap();
        let scope_len = usize::from(u16::from_be_bytes([bytes[5], bytes[6]]));
        // The version follows the scope and two SHA-256 digests in format v1.
        let start = 7 + scope_len + 2 * 32;
        bytes[start..start + 8].copy_from_slice(&version.to_be_bytes());
        let end = bytes.len() - 32;
        let sum = Sha256::digest(&bytes[..end]);
        bytes[end..].copy_from_slice(&sum);
        std::fs::write(path, bytes).unwrap();
    }

    fn policy(&self) -> LoadPolicy {
        let path = SnapshotFilePath::new(&self.0, "last-good.bfsn").unwrap();
        defaults().with_last_good(SnapshotDirectory::open(path).unwrap())
    }

    async fn save() -> Self {
        let path = std::env::temp_dir().join(format!("flags-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        let file = Self(path);
        let (harness, lease, db) = database().await;
        PooledStore::new(db.clone(), timing())
            .migrate(Instant::now() + SECOND * 30)
            .await
            .unwrap();
        let (login, serving) = roles(&db).await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(grants(
            &serving,
            FlagsRole::ServingProcess.into(),
        )))
        .execute(&db)
        .await
        .unwrap();
        let mut supervisor = supervisor();
        let (_pool, flags) = register(&mut supervisor, &lease, &login, &serving, file.policy());
        let running = supervisor.start();
        running.status().wait_ready().await.unwrap();
        wait_until(|| {
            flags.last_good()
                == LastGoodStatus::UpToDate {
                    written: Some(Version::new(0)),
                }
        })
        .await;
        running.shutdown_checked().await.unwrap();
        drop_roles(&db, &login, &serving).await;
        db.close().await;
        lease.cleanup().await.unwrap();
        harness.shutdown().await.unwrap();
        file
    }
}

impl Drop for SavedSnapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn an_oversized_file_version_never_suppresses_presence_while_the_loader_is_denied() {
    let file = SavedSnapshot::save().await;
    let (harness, lease, db) = database().await;
    revision_one(&db).await;
    let (login, serving) = roles(&db).await;
    upgrade_with_presence(&db, &serving).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(grants(
        &serving,
        FlagsGrant::operations(FlagsOperation::PresencePrune, []),
    )))
    .execute(&db)
    .await
    .unwrap();

    let max = i64::MAX as u64;
    for (version, startup, source, reported) in [
        (
            max,
            StartupFile::Published {
                version: Version::new(max),
            },
            "persisted_file",
            Some(i64::MAX),
        ),
        (
            max + 1,
            StartupFile::Unusable(FileProblem::Malformed),
            "not_loaded",
            None,
        ),
    ] {
        file.set_version(version);
        let mut supervisor = supervisor();
        let (_pool, flags) = register(&mut supervisor, &lease, &login, &serving, file.policy());
        assert_eq!(flags.startup_file(), startup);
        let running = supervisor.start();
        running.status().wait_ready().await.unwrap();
        wait_until(|| flags.presence().succeeded > 0 || flags.presence().has_failures()).await;
        assert!(!flags.presence().has_failures(), "{:?}", flags.presence());
        assert_eq!(flags.status().latest_read, LatestRead::NoRead);
        let row: (String, Option<i64>) = sqlx::query_as(
            "SELECT snapshot_source, snapshot_version FROM flags.flag_processes WHERE process_id = $1",
        )
        .bind(flags.process().as_uuid())
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row, (source.to_owned(), reported));
        running.shutdown_checked().await.unwrap();
    }
    drop_roles(&db, &login, &serving).await;
    db.close().await;
    lease.cleanup().await.unwrap();
    harness.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn presence_recovers_after_migration_before_the_next_refresh() {
    let (harness, lease, db) = database().await;
    revision_one(&db).await;
    let (login, serving) = roles(&db).await;
    grant_revision_one_reads(&db, &serving).await;
    let mut supervisor = supervisor();
    let policy =
        LoadPolicy::start_on_defaults(RefreshTiming::new(SECOND * 600, SECOND * 900).unwrap());
    let (_pool, flags) = register(&mut supervisor, &lease, &login, &serving, policy);
    let running = supervisor.start();
    running.status().wait_ready().await.unwrap();
    let lag = LatestRead::SchemaBehind {
        found: 1,
        required: 2,
    };
    wait_until(|| flags.presence().skipped > 0 || flags.presence().has_failures()).await;
    assert_eq!(flags.status().latest_read, lag);
    assert_eq!(flags.presence().succeeded, 0);
    assert!(!flags.presence().has_failures(), "{:?}", flags.presence());

    upgrade_with_presence(&db, &serving).await;
    wait_until(|| flags.presence().succeeded > 0 || flags.presence().has_failures()).await;
    assert!(!flags.presence().has_failures(), "{:?}", flags.presence());
    assert_eq!(flags.refresh().invocations, 1);
    let status = flags.status();
    assert_eq!(status.latest_read, lag);
    assert!(!status.satisfies(Gate::Published));
    assert!(matches!(status.served, Served::DeclaredBase { .. }));
    let source: String = sqlx::query_scalar(
        "SELECT snapshot_source FROM flags.flag_processes WHERE process_id = $1 AND stopped_at IS NULL",
    )
    .bind(flags.process().as_uuid())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(source, "not_loaded");
    running.shutdown_checked().await.unwrap();
    drop_roles(&db, &login, &serving).await;
    db.close().await;
    lease.cleanup().await.unwrap();
    harness.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_failed_refresh_after_schema_lag_allows_a_persisted_file_heartbeat() {
    let file = SavedSnapshot::save().await;
    let (harness, lease, db) = database().await;
    revision_one(&db).await;
    let (login, serving) = roles(&db).await;
    grant_revision_one_reads(&db, &serving).await;
    let mut supervisor = supervisor();
    let (_pool, flags) = register(&mut supervisor, &lease, &login, &serving, file.policy());
    let version = Version::new(0);
    assert_eq!(flags.startup_file(), StartupFile::Published { version });
    let running = supervisor.start();
    running.status().wait_ready().await.unwrap();
    let lag = LatestRead::SchemaBehind {
        found: 1,
        required: 2,
    };
    wait_until(|| flags.status().latest_read == lag && flags.presence().skipped > 0).await;
    assert_eq!(flags.presence().succeeded, 0);
    assert!(!flags.presence().has_failures(), "{:?}", flags.presence());

    upgrade_with_presence(&db, &serving).await;
    wait_until(|| {
        let refresh = flags.refresh();
        refresh
            .last_failure
            .or(refresh.first_failure)
            .is_some_and(|failure| refresh_sqlstate(&failure).as_deref() == Some("42501"))
    })
    .await;
    wait_until(|| flags.presence().succeeded > 0 || flags.presence().has_failures()).await;
    assert!(!flags.presence().has_failures(), "{:?}", flags.presence());
    assert_eq!(flags.status().latest_read, lag);
    assert_eq!(flags.status().served, Served::PersistedFile { version });
    assert!(!flags.status().satisfies(Gate::Published));
    let row: (String, Option<i64>, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT snapshot_source, snapshot_version, publication_id FROM flags.flag_processes WHERE process_id = $1",
    )
    .bind(flags.process().as_uuid())
    .fetch_one(&db).await.unwrap();
    assert_eq!(row, ("persisted_file".to_owned(), Some(0), None));

    sqlx::raw_sql(sqlx::AssertSqlSafe(grants(
        &serving,
        FlagsRole::ServingProcess.into(),
    )))
    .execute(&db)
    .await
    .unwrap();
    wait_until(|| flags.status().satisfies(Gate::Fresh)).await;
    assert_heartbeat_row(&db, flags.process().as_uuid()).await;
    running.shutdown_checked().await.unwrap();
    drop_roles(&db, &login, &serving).await;
    db.close().await;
    lease.cleanup().await.unwrap();
    harness.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn a_registered_process_heartbeats_loads_and_records_its_stop_before_the_pool_closes() {
    let (harness, lease, migrator) = database().await;
    PooledStore::new(migrator.clone(), timing())
        .migrate(Instant::now() + SECOND * 30)
        .await
        .unwrap();

    let (login, serving) = roles(&migrator).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(grants(
        &serving,
        FlagsRole::ServingProcess.into(),
    )))
    .execute(&migrator)
    .await
    .unwrap();
    let mut supervisor = supervisor();
    let (pool, flags) = register(&mut supervisor, &lease, &login, &serving, defaults());
    let running = supervisor.start();
    running.status().wait_ready().await.unwrap();
    for _ in 0..50 {
        if flags.status().satisfies(Gate::Fresh) && flags.presence().succeeded > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        flags.status().satisfies(Gate::Fresh),
        "{:?}",
        flags.status()
    );
    assert!(flags.presence().succeeded > 0, "{:?}", flags.presence());

    assert_heartbeat_row(&migrator, flags.process().as_uuid()).await;

    assert!(flags.prune().succeeded > 0, "pruning as the serving role");

    deny_refresh(&migrator, &serving, &flags).await;
    let shutdown = running.shutdown_checked().await.unwrap();
    assert_denied_refresh(shutdown.report());
    assert!(pool.pool().is_closed());
    let stopped: bool = sqlx::query_scalar(
        "SELECT stopped_at IS NOT NULL FROM flags.flag_processes WHERE process_id = $1",
    )
    .bind(flags.process().as_uuid())
    .fetch_one(&migrator)
    .await
    .unwrap();
    assert!(stopped, "the stop marker ran before the pool closed");
    assert_eq!(flags.status().loader, LoaderState::Stopped);
    drop_roles(&migrator, &login, &serving).await;
    migrator.close().await;
    lease.cleanup().await.unwrap();
    harness.shutdown().await.unwrap();
}

async fn drop_roles(migrator: &sqlx::PgPool, login: &str, serving: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP OWNED BY {serving}; DROP ROLE {login}, {serving}"
    )))
    .execute(migrator)
    .await
    .unwrap();
}

fn assert_denied_refresh(report: &batter_core::lifecycle::ShutdownReport) {
    let refresh = report
        .periodic
        .iter()
        .find(|p| p.name == "flags.refresh")
        .unwrap();
    let failure = refresh.summary.first_failure.as_ref().unwrap();
    assert_eq!(refresh_sqlstate(failure).as_deref(), Some("42501"));
}

fn refresh_sqlstate(failure: &batter_core::periodic::PeriodicFailureSample) -> Option<String> {
    failure
        .error
        .source()?
        .downcast_ref::<batter_flags::postgres::StoreError>()?
        .sqlstate()
}

async fn deny_refresh(
    db: &sqlx::PgPool,
    serving: &str,
    flags: &batter_flags::control_plane::RegisteredFlags,
) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REVOKE SELECT(state) ON flags.flag_state FROM {serving}"
    )))
    .execute(db)
    .await
    .unwrap();
    wait_until(|| flags.refresh().first_failure.is_some()).await;
}

async fn roles(migrator: &sqlx::PgPool) -> (String, String) {
    let suffix = uuid::Uuid::new_v4().simple();
    let login = format!("flags_login_{suffix}");
    let serving = format!("flags_serving_{suffix}");
    // The login can assume the serving role but inherits none of its grants.
    // Every snapshot, presence operation and cleanup must reapply that role.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE ROLE {login} LOGIN NOINHERIT; CREATE ROLE {serving}; GRANT {serving} TO {login} WITH INHERIT FALSE, SET TRUE")))
        .execute(migrator).await.unwrap();
    (login, serving)
}

fn grants(serving: &str, grant: FlagsGrant) -> String {
    use batter_sqlx::verification::{
        DiscoveryScope, ExactRoleManifest, FragmentObjectPolicy, Identifier,
    };
    let schema = Identifier::new("flags").unwrap();
    let fragment = grant_fragment(&FragmentObjectPolicy::new(schema.clone()), &grant).unwrap();
    ExactRoleManifest::new(schema, DiscoveryScope::Declared)
        .unwrap()
        .with_fragment(fragment)
        .unwrap()
        .compile()
        .unwrap()
        .grant_plan()
        .render(&Identifier::new(serving).unwrap(), None)
        .unwrap()
}

fn resolved() -> declared::Resolved {
    let (mut catalog, serving, hosted) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    catalog
        .kill_switch("halt", SafeState::Released, StaleRule::HoldLastKnown)
        .declare()
        .unwrap();
    let halt_handle_catalog = catalog.build();
    let source = SettingsSource::from_pairs([("FLAG_HALT".into(), "engaged".into())]).unwrap();
    declared::resolve(
        halt_handle_catalog,
        &source,
        serving,
        hosted,
        CivilDate::new(2026, 11, 8).unwrap(),
    )
    .unwrap()
}

fn supervisor() -> Supervisor {
    Supervisor::new(
        ShutdownBudget::new(
            SECOND * 5,
            SECOND * 5,
            SECOND * 5,
            CleanupBudget::new(SECOND * 5, SECOND * 5, SECOND * 5).unwrap(),
        )
        .unwrap(),
    )
}

async fn assert_heartbeat_row(migrator: &sqlx::PgPool, process: uuid::Uuid) {
    // The first heartbeat can race the first load and still report the declared base.
    for _ in 0..80 {
        let source: Option<String> = sqlx::query_scalar(
            "SELECT snapshot_source FROM flags.flag_processes WHERE process_id = $1",
        )
        .bind(process)
        .fetch_optional(migrator)
        .await
        .unwrap();
        if source.as_deref() == Some("control_plane") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = sqlx::query("SELECT application, environment, build, snapshot_source, snapshot_version, publication_id, liveness_seconds, retention_seconds, floor_engaged_keys, stopped_at IS NULL AS running FROM flags.flag_processes WHERE process_id = $1")
        .bind(process)
        .fetch_one(migrator)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("application"), "service");
    assert_eq!(row.get::<String, _>("environment"), "hosted");
    assert_eq!(row.get::<String, _>("build"), "1.0.0+live");
    assert_eq!(row.get::<String, _>("snapshot_source"), "control_plane");
    assert_eq!(row.get::<Option<i64>, _>("snapshot_version"), Some(0));
    assert_eq!(
        row.get::<Option<uuid::Uuid>, _>("publication_id"),
        Some(uuid::Uuid::nil())
    );
    assert_eq!(row.get::<i32, _>("liveness_seconds"), 19);
    assert_eq!(row.get::<i32, _>("retention_seconds"), 60);
    assert_eq!(row.get::<Vec<String>, _>("floor_engaged_keys"), ["halt"]);
    assert!(row.get::<bool, _>("running"));
    let catalogs: i64 = sqlx::query_scalar("SELECT count(*) FROM flags.flag_catalogs")
        .fetch_one(migrator)
        .await
        .unwrap();
    assert_eq!(catalogs, 1, "the heartbeat published the catalog");
}
