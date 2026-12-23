#[cfg(test)]
mod tests;
pub(crate) mod validation;
use sqlx::{Connection, PgConnection};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, OnceLock},
    time::Duration,
};
use validation::{
    PlanAction, PlanCache, ProfileSql, RESET_COMMIT_DISCARD, RESET_COMMIT_KEEP,
    StatementPersistence, fetch_exact_rows, is_insufficient_privilege, kept_statements_clean,
};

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
    keeps_prepared_statements: bool,
    sql: Arc<OnceLock<ProfileSql>>,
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
        let settings = BTreeMap::new();
        Ok(Self {
            login_role,
            effective_role,
            schemas,
            search_path,
            timeouts,
            settings,
            keeps_prepared_statements: false,
            sql: Arc::new(OnceLock::new()),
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
    /// [`Self::with_setting`] with `"application_name"`, rejecting duplicates). Treated as
    /// non-sensitive metadata (may appear in SQL text/logs; use custom settings for sensitive data).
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
        self.sql = Arc::new(OnceLock::new());
        Ok(self)
    }

    /// Keep SQLx's prepared statements when [`crate::PgProfiledPool`] takes a connection back, so a
    /// repeated query costs one round trip instead of two. Needs a server that also keeps routine plans;
    /// others still clear them. Read "Prepared statements kept between checkouts" in the crate README first.
    #[must_use]
    pub const fn with_kept_prepared_statements(mut self) -> Self {
        self.keeps_prepared_statements = true;
        self
    }

    pub(crate) fn sql(&self) -> &ProfileSql {
        self.sql.get_or_init(|| {
            ProfileSql::build(
                &self.effective_role,
                &self.schemas,
                &self.search_path,
                self.timeouts,
                &self.settings,
            )
        })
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
    /// cancellation. Keeps routine plans on verified PostgreSQL 18.6–18.x/19.1+ servers and
    /// discards them otherwise; failures return [`sqlx::Error::Configuration`] wrapping [`crate::SqlxFailure`].
    pub async fn reset_and_apply(&self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        self.reset_and_apply_inner(
            connection,
            StatementPersistence::Ephemeral,
            PlanCache::KeepIfSafe,
        )
        .await
        .map_err(|error| sqlx::Error::Configuration(Box::new(crate::SqlxFailure::from(error))))
    }

    pub(crate) const fn keeps_prepared_statements(&self) -> bool {
        self.keeps_prepared_statements
    }

    pub(crate) async fn reset_for_reuse(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), sqlx::Error> {
        if self.keeps_prepared_statements {
            match self.reset_keeping_statements(connection).await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) if is_insufficient_privilege(&error) => {
                    return self
                        .reset_with_discard_all_and_apply(
                            connection,
                            StatementPersistence::Ephemeral,
                        )
                        .await
                        .map_err(|error| {
                            sqlx::Error::Configuration(Box::new(crate::SqlxFailure::from(error)))
                        });
                }
                Err(error) => {
                    return Err(sqlx::Error::Configuration(Box::new(
                        crate::SqlxFailure::from(error),
                    )));
                }
            }
        }
        self.reset_and_apply(connection).await
    }

    // Returns false when statements and type-OID caches must be cleared: when
    // nothing is cached, on a server that must discard plans, when pg_temp was
    // touched, or when server statements do not match SQLx's cache.
    async fn reset_keeping_statements(
        &self,
        connection: &mut PgConnection,
    ) -> Result<bool, sqlx::Error> {
        let cached_size = connection.cached_statements_size();
        let Ok(cached) = i64::try_from(cached_size) else {
            return Ok(false);
        };
        if cached_size == 0
            || PlanCache::KeepIfSafe.resolve(connection.server_version_num()) == PlanAction::Discard
        {
            return Ok(false);
        }
        let sql = self.sql();
        if let Some(batch) = &sql.reset_apply_verify_sql {
            let [temp, observed, counts] =
                fetch_exact_rows::<3>(connection, Arc::clone(&batch.keep_prepared)).await?;
            let server_keeps_plans = self.check_row(&observed)?.server_keeps_plans;
            Ok(server_keeps_plans && kept_statements_clean(&temp, &counts, cached)?)
        } else if let Some(reset_role) = &sql.reset_role_sql {
            let [temp, counts] =
                fetch_exact_rows::<2>(connection, Arc::clone(&reset_role.keep_prepared)).await?;
            if !kept_statements_clean(&temp, &counts, cached)? {
                return Ok(false);
            }
            let server_keeps_plans = self
                .apply_and_verify_parameterized(connection, StatementPersistence::Ephemeral)
                .await?;
            // A 26000 retry on an equal-count orphan evicts the missing entry.
            Ok(server_keeps_plans && connection.cached_statements_size() == cached_size)
        } else {
            Ok(false)
        }
    }

    pub(crate) async fn reset_and_apply_discarding(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), sqlx::Error> {
        self.reset_and_apply_retiring_raw(connection)
            .await
            .map_err(|error| sqlx::Error::Configuration(Box::new(crate::SqlxFailure::from(error))))
    }

    pub(crate) async fn reset_and_apply_retiring_raw(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), sqlx::Error> {
        self.reset_and_apply_inner(
            connection,
            StatementPersistence::Ephemeral,
            PlanCache::Discard,
        )
        .await
    }

    pub(crate) async fn reset_and_apply_for_connect(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), sqlx::Error> {
        // Prepare apply_and_verify persistently at connect so cached_statements_size()
        // proves an enabled cache for PgDecisionRead (and opted-in parameterized
        // releases can reuse it after provenance verification).
        self.reset_and_apply_inner(
            connection,
            StatementPersistence::Persistent,
            PlanCache::Discard,
        )
        .await
        .map_err(|error| sqlx::Error::Configuration(Box::new(crate::SqlxFailure::from(error))))
    }

    async fn reset_and_apply_inner(
        &self,
        connection: &mut PgConnection,
        persistence: StatementPersistence,
        plan_cache: PlanCache,
    ) -> Result<(), sqlx::Error> {
        let sql = self.sql();
        // Clear the driver's statement cache before server-side DEALLOCATE ALL.
        connection.clear_cached_statements().await?;
        let action = plan_cache.resolve(connection.server_version_num());
        if persistence == StatementPersistence::Ephemeral
            && let Some(batch) = &sql.reset_apply_verify_sql
        {
            match self
                .fetch_single_observation(connection, batch.select(action))
                .await
            {
                Ok(server_keeps_plans) => {
                    if action == PlanAction::Keep && !server_keeps_plans {
                        sqlx::raw_sql("DISCARD PLANS")
                            .execute(&mut *connection)
                            .await?;
                    }
                    return Ok(());
                }
                Err(error) if is_insufficient_privilege(&error) => {
                    return self
                        .reset_with_discard_all_and_apply(connection, persistence)
                        .await;
                }
                Err(error) => return Err(error),
            }
        }
        let reset = async {
            if let Some(reset_role) = &sql.reset_role_sql {
                sqlx::raw_sql(sqlx::AssertSqlSafe(reset_role.select(action)))
                    .execute(&mut *connection)
                    .await?;
            } else {
                let reset_sql = match action {
                    PlanAction::Keep => RESET_COMMIT_KEEP,
                    PlanAction::Discard => RESET_COMMIT_DISCARD,
                };
                sqlx::raw_sql(reset_sql).execute(&mut *connection).await?;
                sqlx::raw_sql(sqlx::AssertSqlSafe(Arc::clone(&sql.set_role_sql)))
                    .execute(&mut *connection)
                    .await?;
            }
            Ok::<_, sqlx::Error>(())
        }
        .await;
        match reset {
            Ok(()) => {
                let server_keeps_plans = self
                    .apply_and_verify_parameterized(connection, persistence)
                    .await?;
                if action == PlanAction::Keep && !server_keeps_plans {
                    sqlx::raw_sql("DISCARD PLANS")
                        .execute(&mut *connection)
                        .await?;
                }
                Ok(())
            }
            Err(error) if is_insufficient_privilege(&error) => {
                self.reset_with_discard_all_and_apply(connection, persistence)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    async fn reset_with_discard_all_and_apply(
        &self,
        connection: &mut PgConnection,
        persistence: StatementPersistence,
    ) -> Result<(), sqlx::Error> {
        // Hardened databases may revoke EXECUTE on pg_advisory_unlock_all();
        // native DISCARD ALL releases advisory locks internally without SQL EXECUTE.
        let sql = self.sql();
        sqlx::raw_sql("ROLLBACK").execute(&mut *connection).await?;
        connection.clear_cached_statements().await?;
        sqlx::raw_sql("DISCARD ALL")
            .execute(&mut *connection)
            .await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(Arc::clone(&sql.set_role_sql)))
            .execute(&mut *connection)
            .await?;
        self.apply_and_verify_parameterized(connection, persistence)
            .await
            .map(|_| ())
    }

    pub(crate) async fn verify_idle(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), sqlx::Error> {
        self.fetch_single_observation(connection, Arc::clone(&self.sql().verify_idle_sql))
            .await
            .map(|_| ())
            .map_err(|error| sqlx::Error::Configuration(Box::new(crate::SqlxFailure::from(error))))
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
