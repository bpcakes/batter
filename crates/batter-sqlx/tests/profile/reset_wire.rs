use batter_sqlx::{PgSessionProfile, PgSessionTimeouts, low_level};
use sqlx::{
    Connection, PgConnection,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::sync::{Arc, Mutex};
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

// The one statement a connection has prepared when it is first released.
fn statement_counts(out: &mut Vec<u8>) {
    let mut body = 2_i16.to_be_bytes().to_vec();
    for name in ["from_sql", "from_driver"] {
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
    data_row(out, &[Some(b"0".to_vec()), Some(b"1".to_vec())]);
    frame(out, b'C', b"SELECT 1\0");
}

type MockServer = (
    PgConnectOptions,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
);

async fn mock_server(
    startup_version: &'static str,
    observed_num: &'static str,
    observed_version: &'static str,
    extra_setting: Option<&'static str>,
) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&queries);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let len = socket.read_i32().await.unwrap();
        let mut startup = vec![0_u8; usize::try_from(len - 4).unwrap()];
        socket.read_exact(&mut startup).await.unwrap();

        let mut out = Vec::new();
        frame(&mut out, b'R', &0_i32.to_be_bytes());
        parameter_status(&mut out, "server_version", startup_version);
        parameter_status(&mut out, "client_encoding", "UTF8");
        frame(&mut out, b'Z', b"I");
        socket.write_all(&out).await.unwrap();

        loop {
            let mut tag = [0_u8; 1];
            if socket.read_exact(&mut tag).await.is_err() {
                break;
            }
            let len = socket.read_i32().await.unwrap();
            let mut body = vec![0_u8; usize::try_from(len - 4).unwrap()];
            socket.read_exact(&mut body).await.unwrap();
            out.clear();
            match tag[0] {
                b'Q' => {
                    let sql = String::from_utf8_lossy(body.strip_suffix(&[0]).unwrap_or(&body))
                        .into_owned();
                    let is_obs = sql.contains("session_user::pg_catalog.text AS login");
                    let counts = sql.contains("pg_prepared_statements");
                    recorded.lock().unwrap().push(sql);
                    if is_obs {
                        row_description(&mut out, 0);
                        observation_row_text(
                            &mut out,
                            extra_setting,
                            observed_num,
                            observed_version,
                        );
                        frame(&mut out, b'C', b"SELECT 1\0");
                    }
                    if counts {
                        statement_counts(&mut out);
                    }
                    if !is_obs && !counts {
                        frame(&mut out, b'C', b"OK\0");
                    }
                    frame(&mut out, b'Z', b"I");
                    socket.write_all(&out).await.unwrap();
                }
                b'P' => {
                    frame(&mut out, b'1', &[]);
                    socket.write_all(&out).await.unwrap();
                }
                b'D' => {
                    let mut params = 5_u16.to_be_bytes().to_vec();
                    for _ in 0..5 {
                        params.extend_from_slice(&TEXT_ARRAY.to_be_bytes());
                    }
                    frame(&mut out, b't', &params);
                    row_description(&mut out, 1);
                    socket.write_all(&out).await.unwrap();
                }
                b'B' => {
                    frame(&mut out, b'2', &[]);
                    socket.write_all(&out).await.unwrap();
                }
                b'E' => {
                    observation_row_binary(&mut out, extra_setting, observed_num, observed_version);
                    frame(&mut out, b'C', b"SELECT 1\0");
                    socket.write_all(&out).await.unwrap();
                }
                b'C' => {
                    frame(&mut out, b'3', &[]);
                    socket.write_all(&out).await.unwrap();
                }
                b'S' => {
                    frame(&mut out, b'Z', b"I");
                    socket.write_all(&out).await.unwrap();
                }
                b'X' => break,
                _ => {}
            }
        }
    });

    let options = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(port)
        .username(LOGIN)
        .database("db")
        .ssl_mode(PgSslMode::Disable);
    (options, queries, server)
}

async fn run_mock_reset(
    startup_version: &'static str,
    observed_num: &'static str,
    observed_version: &'static str,
    profile: PgSessionProfile,
    extra_setting: Option<&'static str>,
) -> Vec<String> {
    let (options, queries, server) = mock_server(
        startup_version,
        observed_num,
        observed_version,
        extra_setting,
    )
    .await;
    let mut connection = PgConnection::connect_with(&options).await.unwrap();
    profile.reset_and_apply(&mut connection).await.unwrap();
    connection.close().await.unwrap();
    server.await.unwrap();
    queries.lock().unwrap().clone()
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
            let (options, queries, server) =
                mock_server(startup, observed_num, observed_ver, extra).await;
            let database = low_level::connect_profiled_pool_lazy(
                options,
                profile,
                PgPoolOptions::new().max_connections(1),
            )
            .unwrap();
            let opened = database.pool().acquire().await.unwrap();
            queries.lock().unwrap().clear();
            drop(opened);
            // The only connection can be taken again once its reset has run.
            drop(database.pool().acquire().await.unwrap().detach());
            server.await.unwrap();
            let sent = queries.lock().unwrap().join("; ");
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
