#[cfg(test)]
mod tests;
mod validation;
use sqlx::{Connection, PgConnection};
use std::{collections::BTreeMap, fmt, time::Duration};

/// Validated PostgreSQL session timeouts (`0..=i32::MAX` whole milliseconds; `0` explicitly
/// disables). Construct via [`Self::new`] or [`Self::disabled`] (no `Default`;
/// `transaction_timeout` supersedes equal/longer statement and idle timeouts).
///
/// ```compile_fail,E0599
/// use batter_sqlx::PgSessionTimeouts;
///
/// let _ = PgSessionTimeouts::default();
/// ```
///
/// ```compile_fail,E0451
/// use batter_sqlx::PgSessionTimeouts;
///
/// let _ = PgSessionTimeouts {
///     statement_ms: 0,
///     lock_ms: 0,
///     idle_in_transaction_ms: 0,
///     transaction_ms: 0,
/// };
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PgSessionTimeouts {
    statement_ms: u32,
    lock_ms: u32,
    idle_in_transaction_ms: u32,
    transaction_ms: u32,
}

impl PgSessionTimeouts {
    /// Declare all four PostgreSQL server timeouts in exact whole milliseconds within
    /// `0..=i32::MAX`. Zero explicitly disables that timeout over any nonzero default.
    pub const fn new(
        statement: Duration,
        lock: Duration,
        idle_in_transaction: Duration,
        transaction: Duration,
    ) -> Result<Self, PgProfileError> {
        let statement_ms = match timeout_ms(statement) {
            Ok(ms) => ms,
            Err(error) => return Err(error),
        };
        let lock_ms = match timeout_ms(lock) {
            Ok(ms) => ms,
            Err(error) => return Err(error),
        };
        let idle_in_transaction_ms = match timeout_ms(idle_in_transaction) {
            Ok(ms) => ms,
            Err(error) => return Err(error),
        };
        let transaction_ms = match timeout_ms(transaction) {
            Ok(ms) => ms,
            Err(error) => return Err(error),
        };
        Ok(Self {
            statement_ms,
            lock_ms,
            idle_in_transaction_ms,
            transaction_ms,
        })
    }

    /// Explicitly disable all four PostgreSQL server timeouts (`0ms`), overriding any
    /// nonzero startup or role defaults.
    #[must_use = "pass the declared timeouts to PgSessionProfile::new"]
    pub const fn disabled() -> Self {
        Self {
            statement_ms: 0,
            lock_ms: 0,
            idle_in_transaction_ms: 0,
            transaction_ms: 0,
        }
    }

    /// Declared `statement_timeout`.
    pub const fn statement(self) -> Duration {
        Duration::from_millis(self.statement_ms as u64)
    }

    /// Declared `lock_timeout`.
    pub const fn lock(self) -> Duration {
        Duration::from_millis(self.lock_ms as u64)
    }

    /// Declared `idle_in_transaction_session_timeout`.
    pub const fn idle_in_transaction(self) -> Duration {
        Duration::from_millis(self.idle_in_transaction_ms as u64)
    }

    /// Declared `transaction_timeout`.
    pub const fn transaction(self) -> Duration {
        Duration::from_millis(self.transaction_ms as u64)
    }

    pub(crate) const fn as_pairs(self) -> [(&'static str, u32); 4] {
        [
            ("statement_timeout", self.statement_ms),
            ("lock_timeout", self.lock_ms),
            (
                "idle_in_transaction_session_timeout",
                self.idle_in_transaction_ms,
            ),
            ("transaction_timeout", self.transaction_ms),
        ]
    }
}

/// PostgreSQL 18+ session policy re-established and verified after session reset.
/// Only include trusted schemas in `search_path`; `pg_catalog` is first and `pg_temp` last.
///
/// ```no_run
/// # async fn example(pool: &sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
/// use batter_sqlx::{PgSessionProfile, PgSessionTimeouts, run_atomic_profiled};
/// use std::time::Duration;
/// let timeouts = PgSessionTimeouts::new(
///     Duration::from_secs(30),
///     Duration::from_secs(5),
///     Duration::from_secs(10),
///     Duration::from_secs(60),
/// )?;
/// let profile = PgSessionProfile::new(
///     "login",
///     "serving",
///     vec!["application".into()],
///     timeouts,
/// )?
/// .with_setting("app.tenant", "tenant-one")?;
/// let value = run_atomic_profiled(pool, &profile, async |scope| {
///     scope.application(async |sql| {
///         sqlx::query_scalar::<_, i64>("SELECT 1::bigint").fetch_one(sql.executor()).await
///     }).await
/// }).await?;
/// # let _ = value; Ok(()) }
/// ```
#[derive(Clone)]
pub struct PgSessionProfile {
    login_role: String,
    effective_role: String,
    schemas: Vec<String>,
    search_path: String,
    timeouts: PgSessionTimeouts,
    settings: BTreeMap<String, String>,
}

/// Redacted invalid declaration or effective-session mismatch.
#[derive(Debug)]
pub struct PgProfileError(&'static str);

impl PgProfileError {
    pub(crate) fn message(&self) -> &'static str {
        self.0
    }
}

impl fmt::Display for PgProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for PgProfileError {}

impl fmt::Debug for PgSessionProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgSessionProfile")
    }
}

impl PgSessionProfile {
    /// Declare `login_role` (`session_user`), `effective_role` (`current_user`), trusted schemas,
    /// and [`PgSessionTimeouts`] for PostgreSQL 18+. Use [`Self::for_connect_options`] to derive
    /// `login_role` from finalized options (or pass it here to pin it) and [`crate::PgProfiledPool::run_atomic_in`] for budgets.
    ///
    /// ```compile_fail,E0061
    /// use batter_sqlx::PgSessionProfile;
    /// use std::time::Duration;
    ///
    /// let _ = PgSessionProfile::new(
    ///     "login",
    ///     "serving",
    ///     vec!["application".into()],
    ///     Duration::from_secs(30),
    ///     Duration::from_secs(5),
    /// );
    /// ```
    ///
    /// ```compile_fail,E0599
    /// use batter_sqlx::PgSessionProfile;
    /// use std::time::Duration;
    ///
    /// let _ = PgSessionProfile::with_timeouts(
    ///     "login",
    ///     "serving",
    ///     vec!["application".into()],
    ///     Duration::from_secs(30),
    ///     Duration::from_secs(5),
    ///     Duration::from_secs(10),
    ///     Duration::from_secs(60),
    /// );
    /// ```
    pub fn new(
        login_role: impl Into<String>,
        effective_role: impl Into<String>,
        schemas: Vec<String>,
        timeouts: PgSessionTimeouts,
    ) -> Result<Self, PgProfileError> {
        let login_role = login_role.into();
        let effective_role = effective_role.into();
        for name in [&login_role, &effective_role]
            .into_iter()
            .chain(schemas.iter())
        {
            if name.is_empty() || name.len() > 63 || name.contains('\0') {
                return Err(PgProfileError("invalid PostgreSQL profile identifier"));
            }
        }
        if schemas.is_empty()
            || schemas
                .iter()
                .any(|s| s.starts_with("pg_") || s == "information_schema" || s == "$user")
        {
            return Err(PgProfileError("profile requires ordinary trusted schemas"));
        }
        let search_path = schemas
            .iter()
            .map(|s| quote(s))
            .chain(std::iter::once("pg_temp".into()))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(Self {
            login_role,
            effective_role,
            schemas,
            search_path,
            timeouts,
            settings: BTreeMap::new(),
        })
    }

    /// Construct a session profile by snapshotting `options.get_username()` as `login_role`.
    /// Finalize `options` with an explicit username first (`PgConnectOptions` otherwise falls back
    /// to `PGUSER` or the OS user); use [`Self::new`] to pin `session_user` independently.
    pub fn for_connect_options(
        options: &sqlx::postgres::PgConnectOptions,
        effective_role: impl Into<String>,
        schemas: Vec<String>,
        timeouts: PgSessionTimeouts,
    ) -> Result<Self, PgProfileError> {
        Self::new(options.get_username(), effective_role, schemas, timeouts)
    }

    /// Declare PostgreSQL `application_name` (printable ASCII, up to 63 bytes; shorthand for
    /// [`Self::with_setting`] with `"application_name"`, rejecting duplicates).
    pub fn with_application_name(self, name: impl Into<String>) -> Result<Self, PgProfileError> {
        self.with_setting("application_name", name)
    }

    /// Declare a custom dotted GUC, `application_name` (printable ASCII, up to 63 bytes), or
    /// `timezone` (ASCII-lowercased; duplicates and policy-managed settings are rejected). Values
    /// must round-trip verbatim through `current_setting` (see [`Self::reset_and_apply`]).
    pub fn with_setting(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, PgProfileError> {
        let name = name.into().to_ascii_lowercase();
        let value = value.into();
        let custom = name.contains('.')
            && name.split('.').all(|part| {
                !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            });
        if !(custom || matches!(name.as_str(), "application_name" | "timezone")) {
            return Err(PgProfileError("unsupported PostgreSQL profile setting"));
        }
        if name == "application_name"
            && (value.len() > 63 || !value.bytes().all(|b| matches!(b, 0x20..=0x7E)))
        {
            return Err(PgProfileError(
                "PostgreSQL application_name must be printable ASCII up to 63 bytes",
            ));
        }
        if value.contains('\0') {
            return Err(PgProfileError("unsupported PostgreSQL profile setting"));
        }
        if self.settings.insert(name, value).is_some() {
            return Err(PgProfileError("duplicate PostgreSQL profile setting"));
        }
        Ok(self)
    }

    /// Derive an operation profile with bounded statement, lock and idle waits.
    /// Each cap is a positive whole number of milliseconds. A shorter declared
    /// limit wins and the total transaction timeout retains its original policy.
    ///
    /// ```
    /// # use batter_sqlx::PgSessionProfile;
    /// # use std::time::Duration;
    /// # fn example(profile: &PgSessionProfile) -> Result<(), batter_sqlx::PgProfileError> {
    /// let cap = Duration::from_secs(1);
    /// let scoped = profile.with_timeout_caps(cap, cap, cap)?;
    /// assert_eq!(scoped.trusted_schemas(), profile.trusted_schemas());
    /// # Ok(()) }
    /// ```
    pub fn with_timeout_caps(
        &self,
        statement: Duration,
        lock: Duration,
        idle: Duration,
    ) -> Result<Self, PgProfileError> {
        fn capped(current: u32, cap: Duration) -> Result<u32, PgProfileError> {
            let cap = timeout_ms(cap)?;
            if cap == 0 {
                return Err(PgProfileError("timeout cap must be positive"));
            }
            Ok(if current == 0 { cap } else { current.min(cap) })
        }
        let mut profile = self.clone();
        let timeouts = &mut profile.timeouts;
        timeouts.statement_ms = capped(timeouts.statement_ms, statement)?;
        timeouts.lock_ms = capped(timeouts.lock_ms, lock)?;
        timeouts.idle_in_transaction_ms = capped(timeouts.idle_in_transaction_ms, idle)?;
        Ok(profile)
    }

    /// First trusted schema, used for unqualified DDL placement.
    pub fn schema(&self) -> &str {
        &self.schemas[0]
    }

    /// Ordered trusted schemas, excluding the implicit catalog and final temp schema.
    pub fn trusted_schemas(&self) -> &[String] {
        &self.schemas
    }

    /// Declared PostgreSQL server timeouts.
    pub const fn timeouts(&self) -> PgSessionTimeouts {
        self.timeouts
    }

    /// Reset an idle session and apply/verify this profile; retire the connection on failure or
    /// cancellation. Failures return [`sqlx::Error::Configuration`] wrapping a redacted
    /// [`crate::SqlxFailure`] (`SqlxFailure::native()` exposes the underlying cause).
    pub async fn reset_and_apply(&self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        async {
            sqlx::raw_sql("ROLLBACK").execute(&mut *connection).await?;
            connection.clear_cached_statements().await?;
            sqlx::raw_sql("DISCARD ALL")
                .execute(&mut *connection)
                .await?;
            self.apply(connection).await
        }
        .await
        .map_err(|error| sqlx::Error::Configuration(Box::new(crate::SqlxFailure::from(error))))
    }

    pub(crate) async fn verify_idle(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), sqlx::Error> {
        async {
            if !self.settings.is_empty() {
                // Reads alone cannot prove assignment authority for privileged
                // extension settings. Reassign current values using native
                // permission/check hooks; using declared values could hide drift.
                // Complete the batch before verifying every policy value, since
                // extension assignment hooks can affect other session settings.
                sqlx::query(include_str!("profile/revalidate_settings.sql"))
                    .bind(self.settings.keys().collect::<Vec<_>>())
                    .execute(&mut *connection)
                    .await?;
            }
            self.verify(connection).await
        }
        .await
        .map_err(|error| sqlx::Error::Configuration(Box::new(crate::SqlxFailure::from(error))))
    }

    pub(crate) async fn apply(&self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        // Function EXECUTE permissions are checked before a SELECT evaluates
        // any rows. Switch natively first so both set_config execution and GUC
        // assignment permissions belong to the effective role, even when the
        // login can SET that role without inheriting its privileges.
        let role = format!("SET ROLE {}", quote(&self.effective_role));
        sqlx::raw_sql(sqlx::AssertSqlSafe(role))
            .execute(&mut *connection)
            .await?;
        let mut assignments: Vec<(&str, String)> = Vec::with_capacity(9 + self.settings.len());
        assignments.push(("search_path", self.search_path.clone()));
        for (key, value) in self.timeouts.as_pairs() {
            assignments.push((key, format!("{value}ms")));
        }
        for (key, value) in [
            ("default_transaction_isolation", "read committed"),
            ("default_transaction_read_only", "off"),
            ("default_transaction_deferrable", "off"),
            ("row_security", "on"),
        ] {
            assignments.push((key, value.to_owned()));
        }
        for (key, value) in &self.settings {
            assignments.push((key.as_str(), value.clone()));
        }
        let (names, values): (Vec<_>, Vec<_>) = assignments.into_iter().unzip();
        sqlx::query(include_str!("profile/apply.sql"))
            .bind(names)
            .bind(values)
            .execute(&mut *connection)
            .await?;
        self.verify(connection).await
    }
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
fn mismatch() -> sqlx::Error {
    sqlx::Error::Configuration(Box::new(PgProfileError(
        "PostgreSQL session does not match declared profile",
    )))
}
const fn timeout_ms(value: Duration) -> Result<u32, PgProfileError> {
    let ms = value.as_millis();
    if ms > i32::MAX as u128 || value.as_nanos() != ms * 1_000_000 {
        return Err(PgProfileError(
            "profile timeout must be whole milliseconds within PostgreSQL range",
        ));
    }
    Ok(ms as u32)
}
