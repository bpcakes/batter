use batter_sqlx::{FailureClass, PgSessionProfile, PgSessionTimeouts, SqlxFailure, low_level};
use sqlx::{
    Connection, PgConnection,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const BOOL: u32 = 16;
const INT8: u32 = 20;
const TEXT: u32 = 25;
const BOOL_ARRAY: u32 = 1000;
const TEXT_ARRAY: u32 = 1009;
const INT8_ARRAY: u32 = 1016;
const LOGIN: &str = "login";
const ROLE: &str = "serving";
const SEARCH_PATH: &str = "\"public\", pg_temp";

fn frame(out: &mut Vec<u8>, kind: u8, body: &[u8]) {
    out.push(kind);
    out.extend_from_slice(&i32::try_from(body.len() + 4).unwrap().to_be_bytes());
    out.extend_from_slice(body);
}

fn parameter_status(out: &mut Vec<u8>, name: &str, value: &str) {
    let mut body = Vec::new();
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend_from_slice(value.as_bytes());
    body.push(0);
    frame(out, b'S', &body);
}

fn row_description(out: &mut Vec<u8>, format: i16) {
    let columns: &[(&str, u32, i16)] = &[
        ("login", TEXT, -1),
        ("role", TEXT, -1),
        ("can_set_role", BOOL, 1),
        ("path", TEXT, -1),
        ("schemas", BOOL_ARRAY, -1),
        ("timeouts", INT8_ARRAY, -1),
        ("settings", TEXT_ARRAY, -1),
        ("xid", TEXT, -1),
        ("isolation", TEXT, -1),
        ("read_only", TEXT, -1),
        ("server_version_num", TEXT, -1),
        ("server_version", TEXT, -1),
    ];
    let mut body = i16::try_from(columns.len()).unwrap().to_be_bytes().to_vec();
    for (name, oid, size) in columns {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0_u32.to_be_bytes());
        body.extend_from_slice(&0_i16.to_be_bytes());
        body.extend_from_slice(&oid.to_be_bytes());
        body.extend_from_slice(&size.to_be_bytes());
        body.extend_from_slice(&(-1_i32).to_be_bytes());
        body.extend_from_slice(&format.to_be_bytes());
    }
    frame(out, b'T', &body);
}

fn data_row(out: &mut Vec<u8>, cols: &[Option<Vec<u8>>]) {
    let mut body = i16::try_from(cols.len()).unwrap().to_be_bytes().to_vec();
    for col in cols {
        match col {
            Some(bytes) => {
                body.extend_from_slice(&i32::try_from(bytes.len()).unwrap().to_be_bytes());
                body.extend_from_slice(bytes);
            }
            None => body.extend_from_slice(&(-1_i32).to_be_bytes()),
        }
    }
    frame(out, b'D', &body);
}

fn bin_array(element: u32, items: &[Option<Vec<u8>>]) -> Vec<u8> {
    let mut body = 1_i32.to_be_bytes().to_vec();
    body.extend_from_slice(&0_i32.to_be_bytes());
    body.extend_from_slice(&element.to_be_bytes());
    body.extend_from_slice(&i32::try_from(items.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&1_i32.to_be_bytes());
    for item in items {
        let bytes = item.as_deref().unwrap();
        body.extend_from_slice(&i32::try_from(bytes.len()).unwrap().to_be_bytes());
        body.extend_from_slice(bytes);
    }
    body
}

fn observation_row_text(
    out: &mut Vec<u8>,
    extra_setting: Option<&str>,
    observed_num: &str,
    observed_version: &str,
) {
    let text = |s: &str| Some(s.as_bytes().to_vec());
    let extra = extra_setting.map_or_else(String::new, |value| format!(",{value}"));
    data_row(
        out,
        &[
            text(LOGIN),
            text(ROLE),
            text("t"),
            text(SEARCH_PATH),
            text("{t}"),
            text("{0,0,0,0}"),
            text(&format!("{{\"read committed\",off,off,on{extra}}}")),
            None,
            text("read committed"),
            text("off"),
            text(observed_num),
            text(observed_version),
        ],
    );
}

fn observation_row_binary(
    out: &mut Vec<u8>,
    extra_setting: Option<&str>,
    observed_num: &str,
    observed_version: &str,
) {
    let text = |s: &str| Some(s.as_bytes().to_vec());
    let zero = || Some(0_i64.to_be_bytes().to_vec());
    let mut settings = vec![text("read committed"), text("off"), text("off"), text("on")];
    if let Some(value) = extra_setting {
        settings.push(text(value));
    }
    data_row(
        out,
        &[
            text(LOGIN),
            text(ROLE),
            Some(vec![1]),
            text(SEARCH_PATH),
            Some(bin_array(BOOL, &[Some(vec![1])])),
            Some(bin_array(INT8, &[zero(), zero(), zero(), zero()])),
            Some(bin_array(TEXT, &settings)),
            None,
            text("read committed"),
            text("off"),
            text(observed_num),
            text(observed_version),
        ],
    );
}

fn had_temp_row(out: &mut Vec<u8>, config: &MockConfig) {
    let mut body = 1_i16.to_be_bytes().to_vec();
    body.extend_from_slice(b"had_temp\0");
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&0_i16.to_be_bytes());
    body.extend_from_slice(&BOOL.to_be_bytes());
    body.extend_from_slice(&1_i16.to_be_bytes());
    body.extend_from_slice(&(-1_i32).to_be_bytes());
    body.extend_from_slice(&0_i16.to_be_bytes());
    frame(out, b'T', &body);
    data_row(
        out,
        &[Some(if config.had_temp { b"t" } else { b"f" }.to_vec())],
    );
    frame(out, b'C', b"SELECT 1\0");
}

fn statement_counts(out: &mut Vec<u8>, total: i64, from_driver: i64) {
    let mut body = 2_i16.to_be_bytes().to_vec();
    for name in ["total", "from_driver"] {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0_u32.to_be_bytes());
        body.extend_from_slice(&0_i16.to_be_bytes());
        body.extend_from_slice(&INT8.to_be_bytes());
        body.extend_from_slice(&8_i16.to_be_bytes());
        body.extend_from_slice(&(-1_i32).to_be_bytes());
        body.extend_from_slice(&0_i16.to_be_bytes());
    }
    frame(out, b'T', &body);
    data_row(
        out,
        &[
            Some(total.to_string().into_bytes()),
            Some(from_driver.to_string().into_bytes()),
        ],
    );
    frame(out, b'C', b"SELECT 1\0");
}

fn error_response(out: &mut Vec<u8>, code: &str, message: &str) {
    let mut body = Vec::new();
    body.push(b'S');
    body.extend_from_slice(b"ERROR\0");
    body.push(b'V');
    body.extend_from_slice(b"ERROR\0");
    body.push(b'C');
    body.extend_from_slice(code.as_bytes());
    body.push(0);
    body.push(b'M');
    body.extend_from_slice(message.as_bytes());
    body.push(0);
    body.push(0);
    frame(out, b'E', &body);
}

#[derive(Clone, Copy)]
struct MockConfig {
    startup_version: &'static str,
    observed_num: &'static str,
    observed_version: &'static str,
    extra_setting: Option<&'static str>,
    had_temp: bool,
    total: i64,
    from_driver: i64,
    fail_advisory_unlock: bool,
    stale_bind_once: bool,
    extra_row_on_obs: bool,
    extra_row_on_keep: bool,
}

impl MockConfig {
    fn new(
        startup_version: &'static str,
        observed_num: &'static str,
        observed_version: &'static str,
        extra_setting: Option<&'static str>,
    ) -> Self {
        Self {
            startup_version,
            observed_num,
            observed_version,
            extra_setting,
            had_temp: false,
            total: 1,
            from_driver: 1,
            fail_advisory_unlock: false,
            stale_bind_once: false,
            extra_row_on_obs: false,
            extra_row_on_keep: false,
        }
    }
}

struct MockHandle {
    options: PgConnectOptions,
    queries: Arc<Mutex<Vec<String>>>,
    binds: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

fn handle_simple_query(
    out: &mut Vec<u8>,
    sql: String,
    config: &MockConfig,
    recorded: &Mutex<Vec<String>>,
    in_aborted_tx: &mut bool,
) {
    let is_obs = sql.contains("session_user::pg_catalog.text AS login");
    let has_temp = sql.contains("pg_my_temp_schema()");
    let counts = sql.contains("pg_prepared_statements");
    let has_unlock = sql.contains("pg_advisory_unlock_all()");
    let is_rollback = sql == "ROLLBACK";
    recorded.lock().unwrap().push(sql);
    if config.fail_advisory_unlock && has_unlock {
        *in_aborted_tx = true;
        error_response(
            out,
            "42501",
            "permission denied for function pg_advisory_unlock_all",
        );
        frame(out, b'Z', b"E");
        return;
    }
    if is_rollback {
        *in_aborted_tx = false;
    }
    if has_temp {
        had_temp_row(out, config);
    }
    if is_obs {
        row_description(out, 0);
        observation_row_text(
            out,
            config.extra_setting,
            config.observed_num,
            config.observed_version,
        );
        if config.extra_row_on_obs {
            observation_row_text(
                out,
                config.extra_setting,
                config.observed_num,
                config.observed_version,
            );
        }
        frame(out, b'C', b"SELECT 1\0");
    }
    if counts {
        statement_counts(out, config.total, config.from_driver);
        if config.extra_row_on_keep {
            statement_counts(out, config.total, config.from_driver);
        }
    }
    if !has_temp && !is_obs && !counts {
        frame(out, b'C', b"OK\0");
    }
    frame(out, b'Z', if *in_aborted_tx { b"E" } else { b"I" });
}

struct MockState {
    in_aborted_tx: bool,
    failed_bind_once: bool,
    skip_until_sync: bool,
}

fn handle_extended(
    tag: u8,
    out: &mut Vec<u8>,
    config: &MockConfig,
    recorded_binds: &AtomicUsize,
    state: &mut MockState,
) {
    match tag {
        b'P' => frame(out, b'1', &[]),
        b'D' => {
            let mut params = 5_u16.to_be_bytes().to_vec();
            for _ in 0..5 {
                params.extend_from_slice(&TEXT_ARRAY.to_be_bytes());
            }
            frame(out, b't', &params);
            row_description(out, 1);
        }
        b'B' => {
            let count = recorded_binds.fetch_add(1, Ordering::SeqCst);
            if config.stale_bind_once && count > 0 && !state.failed_bind_once {
                state.failed_bind_once = true;
                state.skip_until_sync = true;
                error_response(
                    out,
                    "26000",
                    "prepared statement \"sqlx_s_1\" does not exist",
                );
            } else {
                frame(out, b'2', &[]);
            }
        }
        b'E' => {
            observation_row_binary(
                out,
                config.extra_setting,
                config.observed_num,
                config.observed_version,
            );
            frame(out, b'C', b"SELECT 1\0");
        }
        b'C' => frame(out, b'3', &[]),
        b'S' => {
            state.skip_until_sync = false;
            frame(out, b'Z', if state.in_aborted_tx { b"E" } else { b"I" });
        }
        _ => {}
    }
}

async fn mock_server(config: MockConfig) -> MockHandle {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&queries);
    let binds = Arc::new(AtomicUsize::new(0));
    let recorded_binds = Arc::clone(&binds);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let len = socket.read_i32().await.unwrap();
        let mut startup = vec![0_u8; usize::try_from(len - 4).unwrap()];
        socket.read_exact(&mut startup).await.unwrap();

        let mut out = Vec::new();
        frame(&mut out, b'R', &0_i32.to_be_bytes());
        parameter_status(&mut out, "server_version", config.startup_version);
        parameter_status(&mut out, "client_encoding", "UTF8");
        frame(&mut out, b'Z', b"I");
        socket.write_all(&out).await.unwrap();

        let mut state = MockState {
            in_aborted_tx: false,
            failed_bind_once: false,
            skip_until_sync: false,
        };
        loop {
            let mut tag = [0_u8; 1];
            if socket.read_exact(&mut tag).await.is_err() {
                break;
            }
            let len = socket.read_i32().await.unwrap();
            let mut body = vec![0_u8; usize::try_from(len - 4).unwrap()];
            socket.read_exact(&mut body).await.unwrap();
            out.clear();
            if tag[0] == b'X' {
                break;
            }
            if state.skip_until_sync && tag[0] != b'S' {
                continue;
            }
            if tag[0] == b'Q' {
                let sql =
                    String::from_utf8_lossy(body.strip_suffix(&[0]).unwrap_or(&body)).into_owned();
                handle_simple_query(&mut out, sql, &config, &recorded, &mut state.in_aborted_tx);
            } else {
                handle_extended(tag[0], &mut out, &config, &recorded_binds, &mut state);
            }
            if !out.is_empty() {
                socket.write_all(&out).await.unwrap();
            }
        }
    });

    let options = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(port)
        .username(LOGIN)
        .database("db")
        .ssl_mode(PgSslMode::Disable);
    MockHandle {
        options,
        queries,
        binds,
        server,
    }
}

async fn run_mock_reset(
    startup_version: &'static str,
    observed_num: &'static str,
    observed_version: &'static str,
    profile: PgSessionProfile,
    extra_setting: Option<&'static str>,
) -> Vec<String> {
    let mock = mock_server(MockConfig::new(
        startup_version,
        observed_num,
        observed_version,
        extra_setting,
    ))
    .await;
    let mut connection = PgConnection::connect_with(&mock.options).await.unwrap();
    profile.reset_and_apply(&mut connection).await.unwrap();
    connection.close().await.unwrap();
    mock.server.await.unwrap();
    mock.queries.lock().unwrap().clone()
}

#[tokio::test]
async fn reset_and_apply_discards_plans_when_observed_server_version_is_ineligible() {
    let inline = PgSessionProfile::new(
        LOGIN,
        ROLE,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .unwrap();
    let parameterized = inline.clone().with_setting("app.tenant", "alpha").unwrap();

    for (startup, observed_num, observed_ver, batch_discards, followup_discard) in [
        ("18.7", "180007", "18.7 (Homebrew)", false, false),
        ("18.0.6", "180000", "18.0.6", false, true),
        ("18.7", "180005", "18.5", false, true),
        ("20devel", "200000", "20devel", false, true),
        ("20.0", "200000", "20.0", false, false),
        ("18.5", "180005", "18.5", true, false),
        ("19.0", "190000", "19.0", true, false),
    ] {
        for (profile, extra, label) in [
            (inline.clone(), None, "inline"),
            (parameterized.clone(), Some("alpha"), "parameterized"),
        ] {
            let queries = run_mock_reset(startup, observed_num, observed_ver, profile, extra).await;
            assert_eq!(
                queries[0].contains("DISCARD PLANS; "),
                batch_discards,
                "{label} ({startup} -> {observed_num}/{observed_ver}): {queries:?}"
            );
            assert_eq!(
                queries.iter().any(|sql| sql == "DISCARD PLANS"),
                followup_discard,
                "{label} ({startup} -> {observed_num}/{observed_ver}): {queries:?}"
            );
        }
    }
}

// Fails when a release trusts the startup version alone: a kept statement
// holds a plan, which an ineligible server would go on using.
#[tokio::test]
async fn a_release_keeps_statements_only_when_the_observed_server_version_is_eligible() {
    let inline = PgSessionProfile::new(
        LOGIN,
        ROLE,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .unwrap()
    .with_kept_prepared_statements();
    let parameterized = inline.clone().with_setting("app.tenant", "alpha").unwrap();

    for (startup, observed_num, observed_ver, kept) in [
        ("18.7", "180007", "18.7 (Homebrew)", true),
        ("20.0", "200000", "20.0", true),
        ("18.0.6", "180000", "18.0.6", false),
        ("18.7", "180005", "18.5", false),
        ("20devel", "200000", "20devel", false),
        ("18.5", "180005", "18.5", false),
        ("19.0", "190000", "19.0", false),
    ] {
        for (profile, extra, label) in [
            (inline.clone(), None, "inline"),
            (parameterized.clone(), Some("alpha"), "parameterized"),
        ] {
            let mock =
                mock_server(MockConfig::new(startup, observed_num, observed_ver, extra)).await;
            let database = low_level::connect_profiled_pool_lazy(
                mock.options,
                profile,
                PgPoolOptions::new().max_connections(1),
            )
            .unwrap();
            let opened = database.pool().acquire().await.unwrap();
            mock.queries.lock().unwrap().clear();
            drop(opened);
            let reacquired = database.pool().acquire().await.unwrap();
            assert_eq!(
                reacquired.cached_statements_size(),
                usize::from(kept),
                "{label} ({startup} -> {observed_num}/{observed_ver}) cache size"
            );
            drop(reacquired.detach());
            mock.server.await.unwrap();
            let sent = mock.queries.lock().unwrap().join("; ");
            assert!(sent.contains("RESET ALL"), "{label} {startup}: {sent}");
            for clearing in ["DEALLOCATE ALL", "DISCARD PLANS"] {
                assert_eq!(
                    !sent.contains(clearing),
                    kept,
                    "{label} ({startup} -> {observed_num}/{observed_ver}) {clearing}: {sent}"
                );
            }
        }
    }
}

#[tokio::test]
async fn kept_release_clears_on_temp_objects_count_drift_and_orphan_26000() {
    let inline = PgSessionProfile::new(
        LOGIN,
        ROLE,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .unwrap()
    .with_kept_prepared_statements();
    let parameterized = inline.clone().with_setting("app.tenant", "alpha").unwrap();

    // Temp objects, SQL-prepared statements, missing driver statements, and
    // equal-count unexecuted Parse orphans (total == cached == 1, from_driver == 0)
    // all fall back to clearing before any parameterized Bind.
    for (name, had_temp, total, from_driver) in [
        ("had_temp", true, 1, 1),
        ("extra_sql_statement", false, 2, 1),
        ("equal_count_unexecuted_orphan", false, 1, 0),
        ("from_driver_missing", false, 0, 0),
    ] {
        for (profile, extra, label) in [
            (inline.clone(), None, "inline"),
            (parameterized.clone(), Some("alpha"), "parameterized"),
        ] {
            let mut config = MockConfig::new("18.7", "180007", "18.7", extra);
            config.had_temp = had_temp;
            config.total = total;
            config.from_driver = from_driver;
            let mock = mock_server(config).await;
            let options = if name == "equal_count_unexecuted_orphan" {
                mock.options.statement_cache_capacity(1)
            } else {
                mock.options
            };
            let database = low_level::connect_profiled_pool_lazy(
                options,
                profile,
                PgPoolOptions::new().max_connections(1),
            )
            .unwrap();
            let opened = database.pool().acquire().await.unwrap();
            mock.queries.lock().unwrap().clear();
            let binds_before_release = mock.binds.load(Ordering::SeqCst);
            drop(opened);
            let reacquired = database.pool().acquire().await.unwrap();
            assert_eq!(
                reacquired.cached_statements_size(),
                0,
                "{name}/{label}: cache must clear"
            );
            drop(reacquired.detach());
            mock.server.await.unwrap();
            let queries = mock.queries.lock().unwrap();
            assert!(
                queries.iter().any(|sql| sql.contains("DEALLOCATE ALL")),
                "{name}/{label}: fallback must deallocate: {queries:?}"
            );
            if extra.is_some() {
                // Exactly one Bind on release: from reset_and_apply fallback only,
                // never from reset_keeping_statements before provenance matched.
                assert_eq!(
                    mock.binds.load(Ordering::SeqCst) - binds_before_release,
                    1,
                    "{name}/{label}: parameterized apply must not run before drift check"
                );
            }
        }
    }

    // Equal-count orphan + DEALLOCATE sqlx_s_1 shrinks cache on 26000 retry and clears.
    let mut config = MockConfig::new("18.7", "180007", "18.7", Some("alpha"));
    config.stale_bind_once = true;
    let mock = mock_server(config).await;
    let database = low_level::connect_profiled_pool_lazy(
        mock.options,
        parameterized,
        PgPoolOptions::new().max_connections(1),
    )
    .unwrap();
    let opened = database.pool().acquire().await.unwrap();
    mock.queries.lock().unwrap().clear();
    drop(opened);
    let reacquired = database.pool().acquire().await.unwrap();
    assert_eq!(reacquired.cached_statements_size(), 0);
    drop(reacquired.detach());
    mock.server.await.unwrap();
    assert!(
        mock.queries
            .lock()
            .unwrap()
            .iter()
            .any(|sql| sql.contains("DEALLOCATE ALL"))
    );
}

#[tokio::test]
async fn kept_release_handles_42501_zero_cache_and_extra_rows() {
    let inline = PgSessionProfile::new(
        LOGIN,
        ROLE,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .unwrap()
    .with_kept_prepared_statements();
    let parameterized = inline.clone().with_setting("app.tenant", "alpha").unwrap();

    // Revoked pg_advisory_unlock_all() falls straight to DISCARD ALL in one attempt.
    for (profile, extra, label) in [
        (inline.clone(), None, "inline"),
        (parameterized, Some("alpha"), "parameterized"),
    ] {
        let mut config = MockConfig::new("18.7", "180007", "18.7", extra);
        config.fail_advisory_unlock = true;
        let mock = mock_server(config).await;
        let database = low_level::connect_profiled_pool_lazy(
            mock.options,
            profile,
            PgPoolOptions::new().max_connections(1),
        )
        .unwrap();
        let opened = database.pool().acquire().await.unwrap();
        mock.queries.lock().unwrap().clear();
        drop(opened);
        let reacquired = database.pool().acquire().await.unwrap();
        assert_eq!(reacquired.cached_statements_size(), 0, "{label}");
        drop(reacquired.detach());
        mock.server.await.unwrap();
        let queries = mock.queries.lock().unwrap();
        let unlock_attempts = queries
            .iter()
            .filter(|sql| sql.contains("pg_advisory_unlock_all()"))
            .count();
        assert_eq!(
            unlock_attempts, 1,
            "{label}: 42501 must not retry pg_advisory_unlock_all(): {queries:?}"
        );
        assert!(queries.iter().any(|sql| sql == "DISCARD ALL"), "{label}");
    }

    // statement_cache_capacity(0) skips keep_prepared and runs reset_and_apply directly.
    let mock = mock_server(MockConfig::new("18.7", "180007", "18.7", None)).await;
    let database = low_level::connect_profiled_pool_lazy(
        mock.options.statement_cache_capacity(0),
        inline.clone(),
        PgPoolOptions::new().max_connections(1),
    )
    .unwrap();
    let opened = database.pool().acquire().await.unwrap();
    mock.queries.lock().unwrap().clear();
    drop(opened);
    let reacquired = database.pool().acquire().await.unwrap();
    assert_eq!(reacquired.cached_statements_size(), 0);
    drop(reacquired.detach());
    mock.server.await.unwrap();
    let queries = mock.queries.lock().unwrap().clone();
    assert!(
        queries
            .iter()
            .all(|sql| !sql.contains("pg_prepared_statements"))
    );
    assert!(queries.iter().any(|sql| sql.contains("DEALLOCATE ALL")));

    // Extra rows fail closed as a Transport/Protocol error and retire the backend.
    let mut config = MockConfig::new("18.7", "180007", "18.7", None);
    config.extra_row_on_obs = true;
    let mock = mock_server(config).await;
    let mut connection = PgConnection::connect_with(&mock.options).await.unwrap();
    let err = inline.reset_and_apply(&mut connection).await.unwrap_err();
    let sqlx::Error::Configuration(inner) = err else {
        panic!("expected Configuration error, got {err:?}");
    };
    let failure = inner.downcast_ref::<SqlxFailure>().unwrap();
    assert_eq!(failure.class(), FailureClass::Transport);
    connection.close().await.unwrap();
    mock.server.await.unwrap();

    let mut config = MockConfig::new("18.7", "180007", "18.7", None);
    config.extra_row_on_keep = true;
    let mock = mock_server(config).await;
    let database = low_level::connect_profiled_pool_lazy(
        mock.options,
        inline,
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_millis(200)),
    )
    .unwrap();
    let opened = database.pool().acquire().await.unwrap();
    drop(opened);
    mock.server.await.unwrap();
    assert_eq!(database.pool().num_idle(), 0);
}
