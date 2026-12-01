use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::container_lifecycle::ProcessContainer;
use crate::container_start::start_postgres;
use crate::docker::{DockerContainer, PostgresImage};

const DEFAULT_POSTGRES_IMAGE: &str = "postgres:18";
pub(crate) const POSTGRES_USER: &str = "runledger";
pub(crate) const POSTGRES_PASSWORD: &str = "runledger";
pub(crate) const POSTGRES_DB: &str = "postgres";
const TEST_ADMIN_DATABASE_URL_ENV: &str = "RUNLEDGER_TEST_ADMIN_DATABASE_URL";
const TEST_PG_IMAGE_ENV: &str = "RUNLEDGER_TEST_PG_IMAGE";
const POSTGRES_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(30);
const POSTGRES_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const POSTGRES_RETRY_INTERVAL: Duration = Duration::from_millis(250);

static SHARED_POSTGRES: tokio::sync::OnceCell<SharedPostgres> = tokio::sync::OnceCell::const_new();

struct SharedPostgres {
    admin_url: String,
    owned: Option<OwnedPostgres>,
}

struct OwnedPostgres {
    _container: ProcessContainer,
    migrated_template: tokio::sync::OnceCell<String>,
}

/// The transport every fixture connection uses, owned or external, and the
/// only query a derived database URL carries: the native test proxies'
/// plaintext, even where the server and the SQLx build both support TLS.
/// External fixtures cannot use TLS yet (`batter-c5ci.16`). Every other
/// setting comes from the URL alone, since every fixture mode refuses client
/// `PG*` variables before provisioning.
pub(crate) const FIXTURE_TRANSPORT_QUERY: &str = "?sslmode=disable";

#[derive(Debug, Eq, PartialEq)]
enum PostgresSource {
    ExternalAdmin(String),
    Image(String),
}

pub async fn admin_database_url() -> &'static str {
    &shared_postgres().await.admin_url
}

pub(super) async fn migrated_template_cell() -> Option<&'static tokio::sync::OnceCell<String>> {
    shared_postgres()
        .await
        .owned
        .as_ref()
        .map(|owned| &owned.migrated_template)
}

async fn shared_postgres() -> &'static SharedPostgres {
    // Check admission even when the shared server is already running.
    reject_ambient_postgres_environment(&ambient_postgres_variables());
    SHARED_POSTGRES
        .get_or_init(initialize_shared_postgres)
        .await
}

/// Check immediately before SQLx reads client settings. Keep the resolved
/// options across waits and retries belonging to this acquisition.
pub(crate) fn fixture_options(url: &str) -> Result<PgConnectOptions, sqlx::Error> {
    reject_ambient_postgres_environment(&ambient_postgres_variables());
    url.parse()
}

async fn initialize_shared_postgres() -> SharedPostgres {
    initialize_postgres(configured_postgres_source()).await
}

/// The names of every `PG*` variable in the process environment that a
/// PostgreSQL client could read; see [`is_client_variable`].
pub(crate) fn ambient_postgres_variables() -> Vec<String> {
    let mut names: Vec<String> = std::env::vars_os()
        .map(|(key, _)| key.to_string_lossy().into_owned())
        .filter(|key| is_client_variable(key))
        .collect();
    names.sort();
    names
}

/// libpq documents only `PG` followed by a letter (`PGHOST`,
/// `PGCONNECT_TIMEOUT`, ...) and SQLx reads a subset of those. The server's
/// `PGDATA` and `PG_`-prefixed names such as the client tools' `PG_COLOR` are
/// read by no client and allowed; any other `PG` name is refused, including
/// one a later SQLx release starts reading.
fn is_client_variable(name: &str) -> bool {
    name.starts_with("PG") && name != "PGDATA" && !name.starts_with("PG_")
}

/// SQLx 0.9.1, like libpq, fills unset settings from `PG*` variables
/// (`PGHOSTADDR`, `PGPASSWORD`, `PGOPTIONS` and others), but the fixture's
/// clients are not all SQLx: native test proxies dial and forward to the URL
/// host themselves. Every fixture mode therefore refuses any client `PG*`
/// variable before provisioning, so every client reads only the URL. The
/// message names the variables, never their values.
pub(crate) fn reject_ambient_postgres_environment(names: &[String]) {
    assert!(
        names.is_empty(),
        "unset {} for Runledger PostgreSQL fixtures: put every connection setting in the URL",
        names.join(", ")
    );
}

fn configured_postgres_source() -> PostgresSource {
    configured_postgres_source_from(
        std::env::var(TEST_ADMIN_DATABASE_URL_ENV).ok(),
        std::env::var(TEST_PG_IMAGE_ENV).ok(),
    )
}

fn configured_postgres_source_from(
    admin_url: Option<String>,
    image_ref: Option<String>,
) -> PostgresSource {
    match admin_url {
        Some(admin_url) => PostgresSource::ExternalAdmin(admin_url),
        None => {
            PostgresSource::Image(image_ref.unwrap_or_else(|| DEFAULT_POSTGRES_IMAGE.to_owned()))
        }
    }
}

async fn initialize_postgres(source: PostgresSource) -> SharedPostgres {
    match source {
        PostgresSource::ExternalAdmin(admin_url) => initialize_external_postgres(admin_url).await,
        PostgresSource::Image(image_ref) => initialize_owned_postgres(&image_ref).await,
    }
}

async fn initialize_external_postgres(admin_url: String) -> SharedPostgres {
    crate::external_admin::reject_dropped_endpoint_parameters(&admin_url);
    // The native test proxies connect without TLS; pin every external
    // connection to that transport so all clients meet the same pg_hba rule,
    // instead of SQLx's default prefer negotiating TLS where they cannot.
    let admin_url = with_external_transport(&admin_url);
    wait_for_postgres(&admin_url).await;
    SharedPostgres {
        admin_url,
        owned: None,
    }
}

/// The external admin URL with [`FIXTURE_TRANSPORT_QUERY`] appended unless it
/// already selects it; its only other query can be a redundant `hostaddr` pin.
fn with_external_transport(admin_url: &str) -> String {
    let transport = &FIXTURE_TRANSPORT_QUERY[1..];
    let present = url::Url::parse(admin_url).is_ok_and(|url| {
        url.query_pairs()
            .any(|(key, value)| key == "sslmode" && value == "disable")
    });
    if present {
        return admin_url.to_owned();
    }
    let separator = if admin_url.contains('?') { '&' } else { '?' };
    format!("{admin_url}{separator}{transport}")
}

async fn initialize_owned_postgres(image_ref: &str) -> SharedPostgres {
    let (repository, tag) = parse_image_ref(image_ref);

    let image = PostgresImage::new(repository, tag);
    let container = start_postgres(image).await;
    let process_container = ProcessContainer::new(container).await;

    let port = resolve_host_port(process_container.container(), 5432).await;
    let admin_url = postgres_admin_url(port);

    wait_for_postgres(&admin_url).await;
    SharedPostgres {
        admin_url,
        owned: Some(OwnedPostgres {
            _container: process_container,
            migrated_template: tokio::sync::OnceCell::new(),
        }),
    }
}

async fn resolve_host_port(container: &DockerContainer, internal_port: u16) -> u16 {
    // Docker can report a started container before its published mapping is visible.
    tokio::time::timeout(POSTGRES_BOOTSTRAP_TIMEOUT, async {
        loop {
            if let Ok(port) = container.get_host_port_ipv4(internal_port).await {
                return port;
            }
            tokio::time::sleep(POSTGRES_RETRY_INTERVAL).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "container '{}' did not expose mapped port {internal_port} within {POSTGRES_BOOTSTRAP_TIMEOUT:?}",
            container.id()
        )
    })
}

pub(crate) fn parse_image_ref(image_ref: &str) -> (String, String) {
    let (name_and_tag, digest) = image_ref
        .split_once('@')
        .map_or((image_ref, None), |(name_and_tag, digest)| {
            (name_and_tag, Some(digest))
        });

    let last_slash = name_and_tag.rfind('/');
    let split_tag = name_and_tag
        .rfind(':')
        .filter(|index| last_slash.is_none_or(|slash| *index > slash));

    let (repository, mut tag) = split_tag.map_or_else(
        || (name_and_tag.to_owned(), String::from("latest")),
        |index| {
            (
                name_and_tag[..index].to_owned(),
                name_and_tag[index + 1..].to_owned(),
            )
        },
    );

    if let Some(digest) = digest {
        tag.push('@');
        tag.push_str(digest);
    }

    (repository, tag)
}

pub(crate) fn postgres_admin_url(port: u16) -> String {
    format!(
        "postgres://{POSTGRES_USER}:{POSTGRES_PASSWORD}@127.0.0.1:{port}/{POSTGRES_DB}{FIXTURE_TRANSPORT_QUERY}"
    )
}

async fn connect_postgres(
    options: &PgConnectOptions,
    timeout: Duration,
) -> Result<sqlx::PgPool, sqlx::Error> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(remaining.min(POSTGRES_CONNECT_TIMEOUT))
            .connect_with(options.clone())
            .await
        {
            Ok(pool) => return Ok(pool),
            Err(error) => {
                // Fast connection resets must not exhaust readiness while
                // initdb is still running. Bound slow handshakes and backoff
                // by the same overall deadline.
                let next_attempt = tokio::time::Instant::now() + POSTGRES_RETRY_INTERVAL;
                tokio::time::sleep_until(next_attempt.min(deadline)).await;
                if tokio::time::Instant::now() >= deadline {
                    return Err(error);
                }
            }
        }
    }
}

async fn wait_for_postgres(admin_url: &str) {
    let options = fixture_options(admin_url).expect("parse fixture admin URL");
    let pool = connect_postgres(&options, POSTGRES_BOOTSTRAP_TIMEOUT)
        .await
        .unwrap_or_else(|error| {
            panic!(
                "failed to connect to PostgreSQL within {POSTGRES_BOOTSTRAP_TIMEOUT:?}; last connection error: {error}"
            )
        });
    let server_version_num =
        sqlx::query_scalar::<_, i32>("SELECT current_setting('server_version_num')::int")
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|error| {
                panic!("failed to read PostgreSQL server_version_num: {error}")
            });
    assert!(
        server_version_num >= 180_000,
        "Runledger requires PostgreSQL 18 or later; connected server_version_num was {server_version_num}"
    );
    let uuidv7_check = sqlx::query_scalar::<_, String>("SELECT uuidv7()::text")
        .fetch_one(&pool)
        .await;
    pool.close().await;

    if let Err(err) = uuidv7_check {
        panic!(
            "postgres is reachable but `uuidv7()` failed ({err}). Runledger requires PostgreSQL 18 or later; ensure RUNLEDGER_TEST_PG_IMAGE or RUNLEDGER_TEST_ADMIN_DATABASE_URL points to PostgreSQL 18+."
        );
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::{Barrier, OnceCell, oneshot};

    use super::*;
    const CONCURRENT_CALLERS: usize = 8;

    #[test]
    fn absent_postgres_environment_permits_fixture_startup() {
        reject_ambient_postgres_environment(&[]);
    }

    #[test]
    #[should_panic(expected = "unset PGHOSTADDR, PGSERVICE for Runledger PostgreSQL fixtures")]
    fn any_client_postgres_variable_refuses_fixture_startup() {
        reject_ambient_postgres_environment(&["PGHOSTADDR".to_owned(), "PGSERVICE".to_owned()]);
    }

    #[test]
    fn only_client_postgres_variables_are_refused() {
        // Shared with batter-sqlx and the metadata refresh, which implement
        // the same rule.
        let vector = include_str!("client_variables.txt");
        let mut checked = 0;
        for line in vector.lines().filter(|line| !line.starts_with('#')) {
            let (verdict, name) = line.split_once(' ').expect("verdict and name");
            assert_eq!(is_client_variable(name), verdict == "refuse", "{line}");
            checked += 1;
        }
        assert!(checked > 0, "empty client-variable vector");
    }

    #[tokio::test]
    async fn bootstrap_deadline_bounds_a_stalled_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalled PostgreSQL listener");
        let address = listener.local_addr().expect("listener address");
        let options = postgres_admin_url(address.port())
            .parse::<PgConnectOptions>()
            .expect("parse listener URL")
            .hostaddr(address.ip());
        let (result, accepted) = tokio::time::timeout(Duration::from_secs(2), async {
            // Keep the accepted socket open without replying to SQLx. A
            // connection attempt must respect the shorter bootstrap budget,
            // rather than SQLx's default 30-second acquisition timeout.
            tokio::join!(
                connect_postgres(&options, Duration::from_millis(100)),
                listener.accept(),
            )
        })
        .await
        .expect("bootstrap must finish within its deadline despite a stalled handshake");
        accepted.expect("accept PostgreSQL connection");
        assert!(matches!(result, Err(sqlx::Error::PoolTimedOut)));
    }

    #[tokio::test]
    async fn bootstrap_waits_for_delayed_postgres_18_startup() {
        if std::env::var_os(TEST_ADMIN_DATABASE_URL_ENV).is_some() {
            eprintln!(
                "skipping Docker-only delayed startup test: external PostgreSQL is configured"
            );
            return;
        }
        // Exceed the former 40 x 250 ms retry window without depending on
        // host load or Docker's image cache to make initialization slow.
        let (repository, tag) = parse_image_ref(
            &std::env::var(TEST_PG_IMAGE_ENV).unwrap_or_else(|_| DEFAULT_POSTGRES_IMAGE.to_owned()),
        );
        let mut image = PostgresImage::new(repository, tag);
        image.command = Some(
            ["sh", "-c", "sleep 12; exec docker-entrypoint.sh postgres"]
                .map(str::to_owned)
                .to_vec(),
        );
        let container = start_postgres(image).await;
        let port = resolve_host_port(&container, 5432).await;
        let admin_url = postgres_admin_url(port);

        wait_for_postgres(&admin_url).await;

        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .expect("connect after delayed PostgreSQL startup");
        let server_version = sqlx::query_scalar::<_, String>("SHOW server_version")
            .fetch_one(&pool)
            .await
            .expect("read delayed PostgreSQL server version");
        eprintln!("delayed startup: PostgreSQL server_version={server_version}");
        pool.close().await;
        container
            .rm()
            .await
            .expect("remove delayed startup container");
    }

    #[tokio::test]
    async fn owned_postgres_leaves_an_existing_host_listener_untouched() {
        if std::env::var_os(TEST_ADMIN_DATABASE_URL_ENV).is_some() {
            return;
        }
        let occupied = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("bind unrelated host listener");
        occupied
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let image_ref =
            std::env::var(TEST_PG_IMAGE_ENV).unwrap_or_else(|_| DEFAULT_POSTGRES_IMAGE.to_owned());
        // Initialization proves PostgreSQL 18 and uuidv7 at the selected endpoint.
        let postgres = initialize_owned_postgres(&image_ref).await;
        let container = &postgres
            .owned
            .as_ref()
            .expect("owned PostgreSQL container")
            ._container;
        let port = resolve_host_port(container.container(), 5432).await;
        let inspection = container
            .container()
            .docker()
            .inspect_container(container.container().id(), None)
            .await
            .expect("inspect actual published mapping");
        let ports = inspection
            .network_settings
            .and_then(|network| network.ports)
            .expect("published ports");
        let bindings = ports
            .get("5432/tcp")
            .and_then(Option::as_ref)
            .expect("PostgreSQL bindings");
        assert!(!bindings.is_empty());
        assert!(bindings.iter().all(|binding| {
            binding.host_ip.as_deref() == Some("127.0.0.1")
                && binding.host_port.as_deref() == Some(port.to_string().as_str())
        }));
        assert_ne!(
            port,
            occupied.local_addr().expect("occupied host address").port()
        );
        assert_eq!(
            occupied
                .accept()
                .expect_err("unrelated listener received no connection")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    async fn postgres_18_admin_url(test_name: &str) -> String {
        let admin_url = admin_database_url().await.to_owned();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .expect("connect to shared PostgreSQL for initializer test");
        let server_version = sqlx::query_scalar::<_, String>("SHOW server_version")
            .fetch_one(&pool)
            .await
            .expect("read PostgreSQL server_version");
        let server_version_num =
            sqlx::query_scalar::<_, i32>("SELECT current_setting('server_version_num')::int")
                .fetch_one(&pool)
                .await
                .expect("read PostgreSQL server_version_num");
        pool.close().await;

        eprintln!(
            "{test_name}: PostgreSQL server_version={server_version}, server_version_num={server_version_num}"
        );
        assert!(
            server_version_num >= 180_000,
            "initializer test requires PostgreSQL 18+, got {server_version} ({server_version_num})"
        );
        // The shared URL is already normalized (pinned query appended), which
        // the external check refuses as caller input; pass its raw form.
        admin_url
            .split_once('?')
            .map_or(admin_url.clone(), |(raw, _)| raw.to_owned())
    }

    #[tokio::test]
    async fn concurrent_first_access_initializes_once_on_postgres_18() {
        let admin_url = postgres_18_admin_url("concurrent first access").await;
        let cell = Arc::new(OnceCell::<SharedPostgres>::new());
        let barrier = Arc::new(Barrier::new(CONCURRENT_CALLERS));
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut callers = Vec::with_capacity(CONCURRENT_CALLERS);

        for _ in 0..CONCURRENT_CALLERS {
            let cell = Arc::clone(&cell);
            let barrier = Arc::clone(&barrier);
            let attempts = Arc::clone(&attempts);
            let admin_url = admin_url.clone();
            callers.push(tokio::spawn(async move {
                barrier.wait().await;
                cell.get_or_init(|| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    initialize_external_postgres(admin_url)
                })
                .await
                .admin_url
                .clone()
            }));
        }

        for caller in callers {
            assert_eq!(
                caller.await.expect("concurrent initializer caller joins"),
                with_external_transport(&admin_url)
            );
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_initialization_can_retry_on_postgres_18() {
        let admin_url = postgres_18_admin_url("failed initialization retry").await;
        let cell = Arc::new(OnceCell::<SharedPostgres>::new());
        let failed_cell = Arc::clone(&cell);
        // A direct connection uses the pinned form; the raw URL is only the
        // external configuration input.
        let failed_url = with_external_transport(&admin_url);
        let failure = tokio::spawn(async move {
            failed_cell
                .get_or_init(|| async move {
                    wait_for_postgres(&failed_url).await;
                    panic!("intentional shared PostgreSQL initialization failure");
                })
                .await;
        })
        .await
        .expect_err("failed initializer task must panic");

        assert!(failure.is_panic());
        assert!(cell.get().is_none());
        let initialized = cell
            .get_or_init(|| initialize_external_postgres(admin_url.clone()))
            .await;
        assert_eq!(initialized.admin_url, with_external_transport(&admin_url));
    }

    #[tokio::test]
    async fn cancelled_initialization_can_retry_on_postgres_18() {
        let admin_url = postgres_18_admin_url("cancelled initialization retry").await;
        let cell = Arc::new(OnceCell::<SharedPostgres>::new());
        let cancelled_cell = Arc::clone(&cell);
        let cancelled_url = with_external_transport(&admin_url);
        let (started_tx, started_rx) = oneshot::channel();
        let initializer = tokio::spawn(async move {
            cancelled_cell
                .get_or_init(|| async move {
                    wait_for_postgres(&cancelled_url).await;
                    started_tx
                        .send(())
                        .expect("cancellation test receiver remains alive");
                    std::future::pending().await
                })
                .await;
        });

        started_rx
            .await
            .expect("initializer reaches cancellable point");
        initializer.abort();
        let cancellation = initializer
            .await
            .expect_err("aborted initializer task must be cancelled");
        assert!(cancellation.is_cancelled());
        assert!(cell.get().is_none());

        let initialized = cell
            .get_or_init(|| initialize_external_postgres(admin_url.clone()))
            .await;
        assert_eq!(initialized.admin_url, with_external_transport(&admin_url));
    }

    #[tokio::test]
    async fn external_admin_url_mode_uses_postgres_18_without_owning_a_container() {
        let admin_url = postgres_18_admin_url("external admin URL mode").await;
        let source = configured_postgres_source_from(
            Some(admin_url.clone()),
            Some("unused.invalid/postgres:0".to_owned()),
        );
        assert_eq!(source, PostgresSource::ExternalAdmin(admin_url.clone()));

        let cell = OnceCell::<SharedPostgres>::new();
        let initialized = cell.get_or_init(|| initialize_postgres(source)).await;
        assert_eq!(initialized.admin_url, with_external_transport(&admin_url));
        assert!(initialized.owned.is_none());
    }
}
