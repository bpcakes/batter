//! One parse of the harness endpoint, shared by every fixture client.
//!
//! The harness provisions with tokio-postgres, which reads its admin URL
//! without consulting the process environment, while SQLx 0.9.1 fills unset
//! settings from `PG*` variables (as libpq does) and parses some URL text
//! differently. Fixture endpoints therefore refuse every `PG*` variable a
//! PostgreSQL client could read and take all settings from the admin URL.
//! Rather than check that two parsers agree on arbitrary text, fixture pools
//! take their endpoint from the harness's own parse of its admin URL, set every
//! field explicitly, and take the database from the name the harness recorded.

use std::{path::PathBuf, str::FromStr, sync::Arc};

use postgres_test_harness::{AdminDatabaseUrl, DatabaseLease, PostgresHarness};
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use tokio_postgres::config::{
    ChannelBinding, Host, LoadBalanceHosts, SslMode, SslNegotiation, TargetSessionAttrs,
};

const DEFAULT_PORT: u16 = 5432;

/// Native options for this lease's exact provisioner-issued database name.
/// The supplied harness must be the issuer or a clone of it. SQLx resolves
/// hostnames when it connects, so the endpoint must serve a single cluster
/// throughout the run. Callers own the settings they change and pools they open.
///
/// Migration: `LeaseDatabaseMismatch` and URL comparisons are superseded by
/// [`HarnessEndpointReason::ForeignLease`]. Passing a lease from an independent
/// harness at the same address now fails before connection construction.
///
/// Migration: `test_support::harness_connect_options` moved to
/// `test_support::low_level::harness_connect_options`.
///
/// ```no_run
/// # fn example(
/// #     harness: &postgres_test_harness::PostgresHarness,
/// #     lease: &postgres_test_harness::DatabaseLease,
/// # ) -> Result<(), sqlx::Error> {
/// let options = batter_sqlx::test_support::low_level::harness_connect_options(harness, lease)?;
/// let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy_with(options);
/// # drop(pool);
/// # Ok(())
/// # }
/// ```
pub fn harness_connect_options(
    harness: &PostgresHarness,
    lease: &DatabaseLease,
) -> Result<PgConnectOptions, sqlx::Error> {
    let issued = lease.target();
    if !issued.is_issued_by(harness) {
        return Err(refusal(HarnessEndpointReason::ForeignLease));
    }
    let endpoint =
        HarnessEndpoint::from_admin_url(harness.admin_database_url(), Environment::process())?;
    endpoint.fixture_options(issued.database_name())
}

/// Native options for the harness's own administrative database.
///
/// The same per-call parse and stable single-cluster endpoint obligation as
/// [`harness_connect_options`], for the database the admin URL itself selects,
/// with the same refusals: a client `PG*` variable, or an admin URL these
/// options cannot carry (including a `dbname` parameter, which would retarget
/// every lease; see [`HarnessEndpointReason::DatabaseParameter`]). Use it for
/// observer pools that inspect the catalog beside a fixture.
///
/// Migration: `test_support::harness_admin_connect_options` moved to
/// `test_support::low_level::harness_admin_connect_options`.
///
/// ```no_run
/// # async fn example(
/// #     harness: &postgres_test_harness::PostgresHarness,
/// # ) -> Result<(), sqlx::Error> {
/// let options = batter_sqlx::test_support::low_level::harness_admin_connect_options(harness)?;
/// let observer = sqlx::postgres::PgPoolOptions::new()
///     .max_connections(1)
///     .connect_with(options)
///     .await?;
/// let databases: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_database")
///     .fetch_one(&observer)
///     .await?;
/// # let _ = databases;
/// observer.close().await;
/// # Ok(())
/// # }
/// ```
pub fn harness_admin_connect_options(
    harness: &PostgresHarness,
) -> Result<PgConnectOptions, sqlx::Error> {
    let endpoint =
        HarnessEndpoint::from_admin_url(harness.admin_database_url(), Environment::process())?;
    endpoint.options(&endpoint.admin_database)
}

/// A suite's harness endpoint, parsed once when the suite adopts its harness.
///
/// Every acquisition and template call reports this parse's refusal, if any,
/// then checks the process environment again, before the harness provisions
/// anything. The environment is checked once more after provisioning, before pools are built
/// or a template initializer runs, since provisioning can take a while.
#[derive(Clone)]
pub(super) struct SuiteEndpoint(Result<Arc<HarnessEndpoint>, UnsupportedHarnessEndpoint>);

/// An explicit external endpoint shared by the provisioner and fixture clients.
/// Supply a URL naming one cluster for the entire run. Both clients use
/// plaintext and a single declared login. DNS failover between connections
/// is outside this contract. Debug output omits the URL and password.
pub struct FixtureEndpoint {
    url: AdminDatabaseUrl,
    endpoint: Arc<HarnessEndpoint>,
}

impl FixtureEndpoint {
    /// Validate the same normalized URL representation that the native harness
    /// will receive. See [`super::FixtureSuite::provision`] for a full example.
    pub fn parse(input: &str) -> Result<Self, UnsupportedHarnessEndpoint> {
        let url = AdminDatabaseUrl::parse(input).map_err(|_| UnsupportedHarnessEndpoint {
            reason: HarnessEndpointReason::InvalidAdminUrl,
        })?;
        let endpoint = Arc::new(HarnessEndpoint::parse(url.as_str())?);
        Ok(Self { url, endpoint })
    }

    pub(super) fn admit(self) -> Result<(String, SuiteEndpoint), super::FixtureError> {
        Environment::process()
            .check()
            .map_err(super::FixtureError::Endpoint)?;
        Ok((
            self.url.as_str().to_owned(),
            SuiteEndpoint(Ok(self.endpoint)),
        ))
    }
}

impl std::fmt::Debug for FixtureEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.endpoint.fmt(f)
    }
}

impl SuiteEndpoint {
    pub(super) fn new(harness: &PostgresHarness) -> Self {
        Self(HarnessEndpoint::parse(harness.admin_database_url()).map(Arc::new))
    }

    /// The parsed endpoint, or why fixture clients cannot use it. A refused
    /// admin URL is reported before the environment, since unsetting a
    /// variable would not make it usable.
    pub(super) fn checked(&self) -> Result<Arc<HarnessEndpoint>, super::FixtureError> {
        let endpoint = self.0.clone().map_err(super::FixtureError::Endpoint)?;
        Environment::process()
            .check()
            .map_err(super::FixtureError::Endpoint)?;
        Ok(endpoint)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Address {
    Tcp(String),
    Unix(PathBuf),
}

/// The harness's endpoint as tokio-postgres read it. `Debug` omits the
/// password.
#[derive(Clone)]
pub(super) struct HarnessEndpoint {
    address: Address,
    port: u16,
    user: String,
    /// Empty when the URL gives none. Where the server asks for a password,
    /// SQLx then sends an empty one and tokio-postgres refuses locally; both
    /// fail, since PostgreSQL does not store an empty password.
    password: String,
    application_name: Option<String>,
    /// tokio-postgres's raw `options` as `-c key=value` pairs, from which
    /// SQLx's setter rebuilds the raw text byte for byte (checked at parse).
    options: Option<Vec<(String, String)>>,
    admin_database: String,
}

impl std::fmt::Debug for HarnessEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarnessEndpoint")
            .field("address", &self.address)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("admin_database", &self.admin_database)
            .finish_non_exhaustive()
    }
}

/// Whether the process environment holds a `PG*` variable a PostgreSQL client
/// could read. SQLx fills unset settings from several (`PGHOSTADDR`,
/// `PGOPTIONS`, `PGAPPNAME`, `PGPASSWORD` and others) while the harness reads
/// none, so fixture endpoints refuse every one rather than translate between
/// the two. See [`is_client_variable`] for the names that are not refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Environment {
    pg_variables: bool,
}

/// SQLx's constructors and URL parser read `PG*` variables in-process, and
/// tests may not change the process environment, so offline endpoint tests
/// require a shell without them. One clear failure replaces many confusing
/// assertion failures.
#[cfg(test)]
pub(super) fn require_clean_environment() {
    assert_eq!(
        Environment::process(),
        Environment::CLEAN,
        "unset every PG* client environment variable to run the fixture endpoint tests: SQLx reads them"
    );
}

/// Whether a `PG*` environment variable name is one a PostgreSQL client may
/// read. libpq documents only `PG` followed by a letter (`PGHOST`,
/// `PGCONNECT_TIMEOUT`, ...) and SQLx reads a subset of those. Two shapes no
/// client reads are allowed: the server's `PGDATA` and `PG_`-prefixed names
/// such as the client tools' `PG_COLOR`. Any other `PG` name is refused, so a
/// variable a later SQLx release starts reading is refused already.
pub(super) fn is_client_variable(name: &[u8]) -> bool {
    name.starts_with(b"PG") && name != b"PGDATA" && !name.starts_with(b"PG_")
}

impl Environment {
    /// An environment without client `PG*` variables, for tests.
    #[cfg(test)]
    pub(super) const CLEAN: Self = Self {
        pg_variables: false,
    };

    /// An environment holding a client `PG*` variable, for refusal tests.
    #[cfg(test)]
    pub(super) const AMBIENT: Self = Self { pg_variables: true };

    pub(super) fn validate(self) -> Result<(), sqlx::Error> {
        self.check().map_err(configuration)
    }

    fn check(self) -> Result<(), UnsupportedHarnessEndpoint> {
        if self.pg_variables {
            return Err(UnsupportedHarnessEndpoint {
                reason: HarnessEndpointReason::AmbientEnvironment,
            });
        }
        Ok(())
    }

    /// The current process environment: variable names only, never values.
    /// Use the same process read boundary as standalone URL admission.
    pub(super) fn process() -> Self {
        Self {
            pg_variables: crate::environment::first_variable(is_client_variable).is_some(),
        }
    }
}

impl HarnessEndpoint {
    pub(super) fn from_admin_url(
        admin_url: &str,
        environment: Environment,
    ) -> Result<Self, sqlx::Error> {
        // As for suites: a refused admin URL is reported first, since
        // unsetting a variable would not make it usable.
        let endpoint = Self::parse(admin_url).map_err(configuration)?;
        environment.validate()?;
        Ok(endpoint)
    }

    /// Parse `admin_url` alone; the caller checks the environment.
    fn parse(admin_url: &str) -> Result<Self, UnsupportedHarnessEndpoint> {
        let config = tokio_postgres::Config::from_str(admin_url).map_err(|_| {
            UnsupportedHarnessEndpoint {
                reason: HarnessEndpointReason::Unparseable,
            }
        })?;
        Self::from_config(admin_url, &config)
    }

    fn from_config(
        url: &str,
        config: &tokio_postgres::Config,
    ) -> Result<Self, UnsupportedHarnessEndpoint> {
        use HarnessEndpointReason::*;
        let refusal = |reason| UnsupportedHarnessEndpoint { reason };
        // The native client can read a literal '#' as query data while the harness
        // strips the fragment when deriving a URL. An encoded %23 is ordinary data.
        if url.contains('#') {
            return Err(refusal(UrlFragment));
        }
        if !config.get_hostaddrs().is_empty() {
            return Err(refusal(HostAddress));
        }
        // The harness derives every lease and template URL by replacing
        // the path of this URL as `url::Url` reads it, keeping the query, so a
        // `dbname` key there would override every derived database. Reading
        // the query with the harness's own derivation parser, not checking two
        // parsers agree, refuses it before anything is provisioned.
        if url::Url::parse(url).is_ok_and(|url| url.query_pairs().any(|(key, _)| key == "dbname")) {
            return Err(refusal(DatabaseParameter));
        }
        let (address, port) = match (config.get_hosts(), config.get_ports()) {
            ([host], [] | [_]) => {
                let address = match host {
                    // SQLx trims edge brackets before resolving, even unmatched
                    // ones, and its URL rendering panics on an interior one;
                    // tokio-postgres already removed an IPv6 literal's.
                    Host::Tcp(name) if name.contains(['[', ']']) => {
                        return Err(refusal(UnsupportedHostName));
                    }
                    Host::Tcp(name) => Address::Tcp(name.clone()),
                    // SQLx formats the socket path as text, replacing bytes that
                    // are not UTF-8, so it could open a different directory.
                    Host::Unix(path) if path.to_str().is_some() => Address::Unix(path.clone()),
                    Host::Unix(_) => return Err(refusal(NonUtf8SocketPath)),
                };
                (
                    address,
                    config.get_ports().first().copied().unwrap_or(DEFAULT_PORT),
                )
            }
            ([], _) => return Err(refusal(MissingHost)),
            ([_], _) => return Err(refusal(MultiplePorts)),
            _ => return Err(refusal(MultipleHosts)),
        };
        // tokio-postgres can shuffle the addresses one host name resolves to;
        // SQLx takes them in order, so the two could reach different servers.
        if config.get_target_session_attrs() != TargetSessionAttrs::Any
            || config.get_ssl_negotiation() != SslNegotiation::Postgres
            || config.get_channel_binding() == ChannelBinding::Require
            || config.get_load_balance_hosts() != LoadBalanceHosts::Disable
            // Connection tuning SQLx options do not carry.
            || config.get_tcp_user_timeout().is_some()
            || !config.get_keepalives()
            || config.get_keepalives_idle() != tokio_postgres::Config::new().get_keepalives_idle()
            || config.get_keepalives_interval().is_some()
            || config.get_keepalives_retries().is_some()
        {
            return Err(refusal(UnsupportedSetting));
        }
        let options = match config.get_options() {
            None => None,
            Some(raw) => {
                let pairs = option_pairs(raw).ok_or_else(|| refusal(UnsupportedSetting))?;
                if raw_options(&pairs).as_deref() != Some(raw) {
                    return Err(refusal(UnsupportedSetting));
                }
                Some(pairs)
            }
        };
        // postgres-test-harness connects with NoTls. Disable and Prefer both
        // use plaintext; a TLS requirement cannot be honored by provisioning.
        if !matches!(config.get_ssl_mode(), SslMode::Disable | SslMode::Prefer) {
            return Err(refusal(UnsupportedSetting));
        }
        let user = config
            .get_user()
            .filter(|user| !user.is_empty())
            .ok_or_else(|| refusal(MissingUser))?
            .to_owned();
        let password = match config.get_password() {
            None => String::new(),
            Some(bytes) => {
                String::from_utf8(bytes.to_vec()).map_err(|_| refusal(NonUtf8Password))?
            }
        };
        let admin_database = config.get_dbname().unwrap_or(&user).to_owned();
        Ok(Self {
            address,
            port,
            user,
            password,
            application_name: config.get_application_name().map(str::to_owned),
            options,
            admin_database,
        })
    }

    /// The caller obtained this name from its own lease or template initializer.
    pub(super) fn fixture_options(&self, name: &str) -> Result<PgConnectOptions, sqlx::Error> {
        if name == self.admin_database {
            return Err(refusal(HarnessEndpointReason::LeaseNamesAdminDatabase));
        }
        self.options(name)
    }

    /// The only place fixture code runs SQLx's option constructor, which
    /// fills unset settings from `PG*` variables. A fresh process scan runs
    /// immediately before it, whatever environment the caller injected, so a
    /// variable set since an earlier check is refused rather than read; only
    /// a concurrent change in the instant between the scan and the
    /// constructor can still be read. Nothing built here is cached. The
    /// constructor's socket-directory probe and user lookup run per call,
    /// as they did when fixture pools parsed lease URLs with SQLx.
    fn options(&self, database: &str) -> Result<PgConnectOptions, sqlx::Error> {
        Environment::process().validate()?;
        let options = PgConnectOptions::new_without_pgpass();
        let options = match &self.address {
            Address::Tcp(name) => options.host(name),
            Address::Unix(path) => options.socket(path),
        };
        let mut options = options
            .port(self.port)
            .username(&self.user)
            .password(&self.password)
            .database(database)
            .ssl_mode(PgSslMode::Disable);
        if let Some(name) = &self.application_name {
            options = options.application_name(name);
        }
        if let Some(pairs) = &self.options {
            options = options.options(pairs.iter().cloned());
        }
        Ok(options)
    }
}

/// The raw startup `options` text SQLx 0.9.1's `PgConnectOptions::options`
/// setter writes for `pairs` (`-c key=value`, space-separated, with spaces
/// and backslashes backslash-escaped), rendered without a SQLx constructor:
/// those prepend an ambient `PGOPTIONS`, and a suite parses its admin URL
/// before any environment check, so the cached parse must depend only on the
/// URL. A unit test pins this rendering to the setter's.
fn raw_options(pairs: &[(String, String)]) -> Option<String> {
    if pairs.is_empty() {
        return None;
    }
    let mut raw = String::new();
    for (key, value) in pairs {
        if !raw.is_empty() {
            raw.push(' ');
        }
        raw.push_str("-c ");
        for character in format!("{key}={value}").chars() {
            if matches!(character, ' ' | '\\') {
                raw.push('\\');
            }
            raw.push(character);
        }
    }
    Some(raw)
}

/// Split a raw startup `options` string of the form `-c key=value ...`, with
/// backslash-escaped spaces and backslashes, into its pairs. Anything else is
/// not a form SQLx's setter can express.
fn option_pairs(raw: &str) -> Option<Vec<(String, String)>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.push(chars.next()?),
            ' ' if !word.is_empty() => words.push(std::mem::take(&mut word)),
            ' ' => {}
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    if words.is_empty() || words.len() % 2 != 0 {
        return None;
    }
    words
        .chunks(2)
        .map(|pair| match pair {
            [flag, setting] if flag == "-c" => {
                let (key, value) = setting.split_once('=')?;
                // PostgreSQL maps hyphens in command-line setting names to underscores.
                // SQLx sends these settings separately in its startup packet.
                let name = key.to_ascii_lowercase().replace('-', "_");
                if key.is_empty()
                    || matches!(
                        name.as_str(),
                        "timezone"
                            | "datestyle"
                            | "client_encoding"
                            | "extra_float_digits"
                            | "application_name"
                    )
                    || setting.chars().any(|c| c.is_control())
                {
                    return None;
                }
                Some((key.to_owned(), value.to_owned()))
            }
            _ => None,
        })
        .collect()
}

mod refusal;
#[cfg(test)]
mod tests;

pub use refusal::{HarnessEndpointReason, UnsupportedHarnessEndpoint};
use refusal::{configuration, refusal};
