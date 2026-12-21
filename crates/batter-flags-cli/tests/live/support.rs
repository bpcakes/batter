#![allow(
    dead_code,
    reason = "shared by the live test targets; each uses part of it"
)]

use std::{
    io::Read,
    process::{Child, Command, Stdio},
    time::Duration,
};

use batter_flags_core::{
    CatalogBuilder, CivilDate, Expiry, SafeState, SettingsPrefix, StaleRule, Toggle, Version,
    low_level::BaseBuilder,
};
use batter_flags_postgres::{
    Actor, Cadence, Change, ChangeReason, KeySample, PooledStore, Precondition, PresenceReport,
    ProcessLabel, ProcessLabels, ProcessPresence, PruneLimit, SnapshotReport, StoreTiming, Variant,
    Write, WriteOutcome,
};
use postgres_test_harness::{DatabaseLease, HarnessConfig, PostgresHarness};
use serde_json::Value;
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::time::Instant;

#[derive(Debug)]
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    pub fn json(&self) -> Value {
        serde_json::from_str(self.stdout.trim()).expect("one JSON document")
    }
}

pub fn run_cli(env: &[(&str, &str)], args: &[&str]) -> Run {
    let output = Command::new(env!("CARGO_BIN_EXE_batter-flags"))
        .env_clear()
        .envs(env.iter().copied())
        .args(args)
        .output()
        .unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub fn signal(child: &Child, name: &str) {
    let status = Command::new("kill")
        .args([name, &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

pub fn finish(mut child: Child) -> Run {
    let mut stdout = String::new();
    let mut stderr = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    Run {
        code: status.code().unwrap_or(-1),
        stdout,
        stderr,
    }
}

pub struct Database {
    pub pool: PgPool,
    expiries: Expiries,
    lease: DatabaseLease,
    harness: PostgresHarness,
    url: String,
}

pub fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[derive(Clone, Copy)]
struct Expiries {
    past: Expiry,
    future: Expiry,
}

impl Expiries {
    async fn from_database(pool: &PgPool) -> Self {
        let (past, future): (String, String) = sqlx::query_as(
            "SELECT to_char(current_date - 365, 'YYYY-MM-DD'), to_char(current_date + 365, 'YYYY-MM-DD')"
        ).fetch_one(pool).await.unwrap();
        Self {
            past: Expiry::on(past.parse::<CivilDate>().unwrap()),
            future: Expiry::on(future.parse::<CivilDate>().unwrap()),
        }
    }
}

fn process(
    expiries: Expiries,
    store: &PooledStore,
    catalog_keys: &[&str],
    build: &str,
    liveness: u64,
) -> ProcessPresence {
    let (mut catalog, serving, _) =
        CatalogBuilder::new(SettingsPrefix::new("FLAG_").unwrap(), "serving", "hosted").unwrap();
    for key in catalog_keys {
        match *key {
            "halt" | "pause" => {
                catalog
                    .kill_switch(key, SafeState::Released, StaleRule::HoldLastKnown)
                    .declare()
                    .unwrap();
            }
            "governors" => {
                for (index, name) in GOVERNORS.iter().enumerate() {
                    let switch = catalog
                        .kill_switch(name, SafeState::Released, StaleRule::HoldLastKnown)
                        .declare()
                        .unwrap();
                    catalog
                        .release_flag(&format!("governed_{index}"), Toggle::Off, expiries.future)
                        .governed_by(&switch)
                        .declare()
                        .unwrap();
                }
            }
            "governed_by_pause" => {
                let governor = catalog
                    .kill_switch("pause", SafeState::Released, StaleRule::HoldLastKnown)
                    .declare()
                    .unwrap();
                let governed = catalog
                    .release_flag("governed", Toggle::Off, expiries.future)
                    .governed_by(&governor)
                    .declare()
                    .unwrap();
                let summary = catalog.mode_flag("summary", Toggle::Off).declare().unwrap();
                catalog
                    .requires(&summary, Toggle::On, &governed, Toggle::On)
                    .unwrap();
            }
            "rollout" => {
                catalog
                    .release_flag("rollout", Toggle::Off, expiries.future)
                    .coordinated()
                    .declare()
                    .unwrap();
            }
            "old_path" => {
                catalog
                    .release_flag("old_path", Toggle::Off, expiries.past)
                    .declare()
                    .unwrap();
            }
            "ledger" => {
                let v2 = catalog
                    .mode_flag("ledger_v2", Toggle::Off)
                    .declare()
                    .unwrap();
                let audit = catalog
                    .mode_flag("ledger_audit", Toggle::Off)
                    .declare()
                    .unwrap();
                let stage = catalog
                    .mode_flag("stage_three", Toggle::Off)
                    .declare()
                    .unwrap();
                catalog
                    .requires(&v2, Toggle::On, &audit, Toggle::On)
                    .unwrap();
                catalog
                    .requires(&stage, Toggle::On, &v2, Toggle::On)
                    .unwrap();
            }
            other => {
                catalog
                    .release_flag(other, Toggle::Off, expiries.future)
                    .declare()
                    .unwrap();
            }
        }
    }
    let base = BaseBuilder::new(catalog.build(), serving).unwrap().finish();
    let labels = ProcessLabels {
        application: ProcessLabel::new("service").unwrap(),
        environment: ProcessLabel::new("hosted").unwrap(),
        build: ProcessLabel::new(build).unwrap(),
    };
    let cadence = Cadence::new(Duration::from_secs(liveness), Duration::from_secs(3_600)).unwrap();
    ProcessPresence::new(store, labels, &base, cadence)
}

const GOVERNORS: [&str; 5] = ["halt_a", "halt_b", "halt_c", "halt_d", "halt_e"];

fn report(floor: &[&str]) -> PresenceReport {
    PresenceReport {
        snapshot: SnapshotReport::ControlPlane(Version::new(0)),
        held: KeySample::default(),
        floor_engaged: KeySample::of(
            floor
                .iter()
                .map(|key| batter_flags_core::FlagKey::new(key).unwrap()),
        ),
    }
}

impl Database {
    pub async fn seeded() -> Self {
        let admin = std::env::var("BATTER_FLAGS_POSTGRES_TEST_DATABASE_URL")
            .expect("explicit disposable PostgreSQL 18 URL required");
        let harness = PostgresHarness::start(
            HarnessConfig::new("batter_flags_cli")
                .unwrap()
                .with_admin_database_url(admin),
        )
        .await
        .unwrap();
        let lease = harness.empty_database().await.unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(lease.database_url())
            .await
            .unwrap();
        let second = Duration::from_secs(1);
        let store = PooledStore::new(
            pool.clone(),
            StoreTiming::new(second * 3, second * 3, second * 3, second * 3).unwrap(),
        );
        store
            .migrate(Instant::now() + Duration::from_secs(30))
            .await
            .unwrap();
        let expiries = Expiries::from_database(&pool).await;
        let keys = ["fast_path", "halt", "rollout", "old_path"];
        let mut first = process(expiries, &store, &keys, "build-a", 3_600);
        let mut second_live = process(expiries, &store, &keys, "build-a", 3_600);
        let mut stopped = process(expiries, &store, &keys, "build-a", 3_600);
        first
            .heartbeat(&report(&["halt"]), deadline())
            .await
            .unwrap();
        second_live
            .heartbeat(&report(&[]), deadline())
            .await
            .unwrap();
        stopped.heartbeat(&report(&[]), deadline()).await.unwrap();
        stopped.stop(deadline()).await.unwrap();
        let mut orphan = process(expiries, &store, &["orphan_path"], "build-b", 3_600);
        orphan.heartbeat(&report(&[]), deadline()).await.unwrap();
        sqlx::query("DELETE FROM flags.flag_processes WHERE build = 'build-b'")
            .execute(&pool)
            .await
            .unwrap();
        let base = lease.database_url().split('?').next().unwrap();
        let url = format!("{base}?sslmode=disable");
        Self {
            pool,
            expiries,
            lease,
            harness,
            url,
        }
    }

    pub fn url_with_password(&self, password: &str) -> String {
        let (scheme, rest) = self.url.split_once("://").unwrap();
        let (userinfo, host) = rest.split_once('@').unwrap();
        let user = userinfo.split(':').next().unwrap();
        format!("{scheme}://{user}:{password}@{host}")
    }

    pub fn cli(&self, args: &[String]) -> Run {
        let mut full = vec!["--output".to_owned(), "json".to_owned()];
        full.extend(args.iter().cloned());
        run_cli(
            &[("BATTER_FLAGS_DATABASE_URL", &self.url)],
            &full.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    }

    pub fn cli_args(&self, args: &[&str]) -> Run {
        self.cli(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    pub fn spawn(&self, args: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_batter-flags"))
            .env_clear()
            .env("BATTER_FLAGS_DATABASE_URL", &self.url)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    pub async fn head(&self) -> i64 {
        sqlx::query_scalar("SELECT version FROM flags.flag_control")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn audits(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM flags.flag_audit")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn wait_for(&self, sql: &'static str) {
        for _ in 0..200 {
            let found: bool = sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap();
            if found {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the awaited session state never appeared");
    }

    pub async fn wait_for_lock_wait(&self) {
        self.wait_for("SELECT EXISTS (SELECT FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND datname = current_database())").await;
    }

    pub async fn wait_for_sleep(&self) {
        self.wait_for("SELECT EXISTS (SELECT FROM pg_stat_activity WHERE wait_event = 'PgSleep' AND datname = current_database())").await;
    }

    pub async fn slow_commit(&self, seconds: u32) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE FUNCTION flags.slow_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep({seconds}); RETURN NULL; END $$; \
             CREATE CONSTRAINT TRIGGER slow_commit AFTER INSERT ON flags.flag_audit DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION flags.slow_commit();"
        )))
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub async fn failing_commit(&self) {
        sqlx::raw_sql("CREATE FUNCTION flags.refuse_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused at commit'; END $$; \
             CREATE CONSTRAINT TRIGGER refuse_commit AFTER INSERT ON flags.flag_audit DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION flags.refuse_commit();")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub async fn lost_commit(&self) {
        sqlx::raw_sql("CREATE FUNCTION flags.lose_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL; END $$; \
             CREATE CONSTRAINT TRIGGER lose_commit AFTER INSERT ON flags.flag_audit DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION flags.lose_commit();")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    fn store(&self) -> PooledStore {
        let second = Duration::from_secs(1);
        PooledStore::new(
            self.pool.clone(),
            StoreTiming::new(second * 3, second * 3, second * 3, second * 3).unwrap(),
        )
    }

    pub async fn prune_seeded_declarations(&self) {
        sqlx::raw_sql(
            "UPDATE flags.flag_processes SET last_seen_at = last_seen_at - interval '31 days',
                 expires_at = expires_at - interval '31 days';
             UPDATE flags.flag_catalogs SET last_referenced_at = last_referenced_at - interval '31 days'",
        ).execute(&self.pool).await.unwrap();
        let pruned = self
            .store()
            .prune(PruneLimit::new(100).unwrap(), deadline())
            .await
            .unwrap();
        assert_eq!((pruned.processes, pruned.catalogs), (3, 2));
    }

    pub async fn audited_writes(&self, key: &str, count: usize) {
        let store = self.store();
        let key = batter_flags_core::FlagKey::new(key).unwrap();
        for n in 0..count {
            let variant = Variant::new(if n % 2 == 0 { "on" } else { "off" }).unwrap();
            let change = Change::new(
                Actor::new("ops").unwrap(),
                ChangeReason::new("page").unwrap(),
                Precondition::Unconditional,
            );
            let outcome = store
                .write(Write::set(key.clone(), variant, change), deadline())
                .await
                .unwrap();
            assert!(
                matches!(outcome, WriteOutcome::Written { .. }),
                "{outcome:?}"
            );
        }
    }

    pub async fn live(&self, keys: &[&str], build: &str) {
        let mut live = process(self.expiries, &self.store(), keys, build, 3_600);
        live.heartbeat(&report(&[]), deadline()).await.unwrap();
    }

    pub async fn seed_unjudged_catalogs(&self) {
        self.live(&["governors"], "worker").await;
        self.live(&["governed_0"], "incomplete").await;
        sqlx::query(
            "UPDATE flags.flag_catalogs SET manifest = '{}' WHERE manifest_digest =
            (SELECT manifest_digest FROM flags.flag_processes WHERE build = 'incomplete')",
        )
        .execute(&self.pool)
        .await
        .unwrap();
        // Both processes reported an empty store before the malformed encoding-1 rows appeared.
        for name in GOVERNORS {
            let mut tx = self.pool.begin().await.unwrap();
            sqlx::raw_sql(
                "SELECT set_config('batter_flags.actor','fixture',true),
                        set_config('batter_flags.reason','malformed state',true),
                        set_config('batter_flags.guard','unconditional',true);
                 UPDATE flags.flag_control SET version = version + 1;",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO flags.flag_state(name,kind,value_type,state,created_version,updated_version)
                   SELECT $1,'switch','switch','{"encoding":1,"switch":"unknown"}',version,version
                   FROM flags.flag_control"#,
            ).bind(name).execute(&mut *tx).await.unwrap();
            tx.commit().await.unwrap();
        }
    }

    pub async fn silent(&self, build: &str) -> ProcessPresence {
        let mut silent = process(self.expiries, &self.store(), &["fast_path"], build, 1);
        silent.heartbeat(&report(&[]), deadline()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        silent
    }

    pub async fn close(self) {
        self.pool.close().await;
        self.lease.cleanup().await.unwrap();
        self.harness.shutdown().await.unwrap();
    }
}
