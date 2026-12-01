//! Why a harness endpoint is refused, and how refusals travel inside SQLx errors.

use std::fmt;

pub(super) fn refusal(reason: HarnessEndpointReason) -> sqlx::Error {
    configuration(UnsupportedHarnessEndpoint { reason })
}

pub(super) fn configuration(refusal: UnsupportedHarnessEndpoint) -> sqlx::Error {
    sqlx::Error::Configuration(Box::new(refusal))
}

/// The harness endpoint cannot be carried faithfully into SQLx options.
///
/// Returned as [`crate::test_support::FixtureError::Endpoint`] when a fixture suite or scope
/// refuses its endpoint before provisioning a database or looking up a
/// template, and carried inside `sqlx::Error::Configuration` by later checks:
/// pool resolution, the target handed to a template initializer,
/// [`crate::test_support::low_level::harness_connect_options`] and
/// [`crate::test_support::low_level::harness_admin_connect_options`]. Every
/// refusal happens before any pool or caller code exists. Formatting names no
/// URL part.
///
/// ```
/// # fn example(error: &sqlx::Error) -> bool {
/// use batter_sqlx::test_support::{HarnessEndpointReason, UnsupportedHarnessEndpoint};
/// matches!(error, sqlx::Error::Configuration(source)
///     if source.downcast_ref::<UnsupportedHarnessEndpoint>().map(|e| e.reason())
///         == Some(HarnessEndpointReason::AmbientEnvironment))
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnsupportedHarnessEndpoint {
    pub(super) reason: HarnessEndpointReason,
}

impl UnsupportedHarnessEndpoint {
    /// Why the endpoint was refused.
    #[must_use]
    pub const fn reason(&self) -> HarnessEndpointReason {
        self.reason
    }
}

/// Why a harness endpoint was refused.
///
/// Non-exhaustive: later releases may refuse further endpoint shapes, so
/// matches need a wildcard arm.
///
/// ```
/// use batter_sqlx::test_support::{FixtureError, HarnessEndpointReason};
/// fn advice(error: &FixtureError) -> &'static str {
///     match error {
///         FixtureError::Endpoint(refusal) => match refusal.reason() {
///             HarnessEndpointReason::AmbientEnvironment => "unset client PG* variables",
///             HarnessEndpointReason::DatabaseParameter => "drop dbname from the admin URL",
///             _ => "fix the harness admin URL",
///         },
///         _ => "not an endpoint refusal",
///     }
/// }
/// # let _ = advice;
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HarnessEndpointReason {
    /// A `PG*` environment variable a PostgreSQL client could read is set
    /// (every `PG` name except `PGDATA` and `PG_`-prefixed ones). SQLx fills
    /// unset settings from several, as libpq does, while the harness's
    /// tokio-postgres client reads none; put every setting in the harness
    /// admin URL instead.
    AmbientEnvironment,
    /// Native harness admission requires a PostgreSQL URL with an authority host
    /// and a non-empty administrative database path, such as `postgres://owner@localhost/postgres`.
    /// Without credentials in the authority, encode a literal `@` in the path
    /// or query as `%40`, as in `postgres://localhost/db%40name?user=owner`.
    InvalidAdminUrl,
    /// tokio-postgres could not parse the admin URL.
    Unparseable,
    /// The admin URL names several hosts.
    MultipleHosts,
    /// The admin URL names no host. tokio-postgres would not connect, and
    /// SQLx would substitute a default socket directory or `localhost`.
    MissingHost,
    /// The admin URL names one host but several ports, for example in its
    /// authority and again in a `port` parameter.
    MultiplePorts,
    /// The admin URL declares `hostaddr`, which SQLx can replace with a Unix
    /// socket.
    HostAddress,
    /// The admin URL sets a `dbname` query parameter. The harness keeps the
    /// query in every lease and template URL it derives, so the parameter
    /// would override each one's database; name the admin database in the
    /// URL path instead.
    ///
    /// Migration: replace a `LeaseDatabaseMismatch` downcast for an overriding
    /// `?dbname=other` with a `DatabaseParameter` reason check. Remove the
    /// parameter and keep the administrative database in the URL path.
    /// [`crate::test_support::FixtureEndpoint::parse`] returns the refusal
    /// directly. An adopted suite reports `FixtureError::Endpoint`, and the
    /// low-level native option helpers wrap the refusal in `sqlx::Error::Configuration`.
    ///
    /// ```
    /// use batter_sqlx::test_support::{FixtureEndpoint, HarnessEndpointReason};
    /// let refused = FixtureEndpoint::parse("postgres://owner@localhost/admin?dbname=other");
    /// assert_eq!(refused.unwrap_err().reason(), HarnessEndpointReason::DatabaseParameter);
    /// assert!(FixtureEndpoint::parse("postgres://owner@localhost/admin").is_ok());
    /// ```
    DatabaseParameter,
    /// The admin URL contains a literal fragment delimiter. Encode a literal
    /// number sign in a setting as `%23`.
    UrlFragment,
    /// The admin URL selects a setting SQLx options cannot carry faithfully:
    /// `options` other than `-c key=value` pairs, a non-default
    /// `target_session_attrs`, `sslnegotiation` or `load_balance_hosts`,
    /// required channel binding or TLS, or connection tuning
    /// (`tcp_user_timeout`, `keepalives*`).
    /// Startup options cannot override SQLx startup parameters such as
    /// `TimeZone`, `DateStyle`, `client_encoding` or `extra_float_digits`.
    UnsupportedSetting,
    /// The admin URL names no user. For peer authentication, change
    /// `postgres://%2Ftmp/postgres` to `postgres://owner@%2Ftmp/postgres`,
    /// replacing `owner` with the peer-authenticated OS user. The refusal
    /// reads `the fixture admin URL names no user`. An empty `?user=` overrides
    /// the authority login. Remove it or supply a nonempty `?user=owner`.
    /// In a password-only authority, change `://:password@` to `://owner:password@`.
    MissingUser,
    /// The admin URL's TCP host name contains a bracket. SQLx trims leading
    /// and trailing brackets before resolving, so it would look up a different
    /// name.
    UnsupportedHostName,
    /// The lease belongs to a separately started native harness.
    /// Migration: `LeaseEndpointMismatch` is replaced by issuer validation.
    ForeignLease,
    /// The lease names this harness's own administrative database, which a
    /// lease from another harness at the same endpoint could do.
    LeaseNamesAdminDatabase,
    /// The admin URL's password is not UTF-8.
    NonUtf8Password,
    /// The admin URL's Unix socket directory is not UTF-8, which SQLx would
    /// rewrite when it formats the socket path.
    NonUtf8SocketPath,
}

impl fmt::Display for UnsupportedHarnessEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.reason {
            HarnessEndpointReason::AmbientEnvironment => {
                "a PG* client environment variable is set; put every fixture setting in the admin URL"
            }
            HarnessEndpointReason::InvalidAdminUrl => "the harness requires a PostgreSQL URL with a host and database path and unambiguous credentials",
            HarnessEndpointReason::Unparseable => "the fixture admin URL could not be parsed",
            HarnessEndpointReason::MultipleHosts => "the fixture admin URL names several hosts",
            HarnessEndpointReason::MissingHost => "the fixture admin URL names no host",
            HarnessEndpointReason::MultiplePorts => {
                "the fixture admin URL names several ports for its host"
            }
            HarnessEndpointReason::HostAddress => "the fixture admin URL declares hostaddr",
            HarnessEndpointReason::DatabaseParameter => {
                "the fixture admin URL sets dbname, which would override every lease database"
            }
            HarnessEndpointReason::UrlFragment => "the fixture admin URL contains a fragment",
            HarnessEndpointReason::UnsupportedSetting => {
                "the fixture admin URL selects a setting fixture pools cannot carry"
            }
            HarnessEndpointReason::MissingUser => "the fixture admin URL names no user",
            HarnessEndpointReason::UnsupportedHostName => {
                "the fixture admin URL host name contains a bracket"
            }
            HarnessEndpointReason::LeaseNamesAdminDatabase => {
                "the lease names this fixture harness's admin database"
            }
            HarnessEndpointReason::ForeignLease => {
                "the lease belongs to another fixture harness"
            }
            HarnessEndpointReason::NonUtf8Password => "the fixture admin URL password is not UTF-8",
            HarnessEndpointReason::NonUtf8SocketPath => {
                "the fixture admin URL socket directory is not UTF-8"
            }
        })
    }
}

impl std::error::Error for UnsupportedHarnessEndpoint {}
