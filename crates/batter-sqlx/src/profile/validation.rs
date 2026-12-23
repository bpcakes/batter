use super::{PgSessionProfile, PgSessionTimeouts, mismatch, quote};
use futures_util::TryStreamExt;
use sqlx::{Either, PgConnection, Row, postgres::PgRow};
use std::{collections::BTreeMap, pin::pin, sync::Arc};

// Pure-ASCII single-round-trip reset in exact PostgreSQL DiscardAll() order,
// optionally omitting DISCARD PLANS, or that and DEALLOCATE ALL. Ending the first explicit transaction
// right after RESET ALL clears inherited dirty default_transaction_* and active
// transaction_timeout timers before any snapshot-taking statement runs.
macro_rules! reset_statements {
    ($statements:literal, $unlock:literal, $plans:literal) => {
        concat!(
            "ROLLBACK; ",
            "BEGIN ISOLATION LEVEL READ COMMITTED NOT DEFERRABLE; ",
            "SET LOCAL transaction_timeout = 0; ",
            "CLOSE ALL; ",
            "SET SESSION AUTHORIZATION DEFAULT; ",
            "RESET ALL; ",
            "COMMIT; ",
            "BEGIN ISOLATION LEVEL READ COMMITTED NOT DEFERRABLE; ",
            "SET LOCAL transaction_timeout = 0; ",
            $statements,
            "UNLISTEN *; ",
            "WITH _u AS MATERIALIZED (SELECT pg_catalog.pg_advisory_unlock_all()) ",
            $unlock,
            $plans,
            "DISCARD TEMP; ",
            "DISCARD SEQUENCES"
        )
    };
}

pub(crate) const RESET_STATEMENTS_DISCARD: &str = reset_statements!(
    "DEALLOCATE ALL; ",
    "SELECT 1 FROM (SELECT pg_catalog.count(*) AS n FROM _u) AS _c \
     WHERE _c.n OPERATOR(pg_catalog.<) 0; ",
    "DISCARD PLANS; "
);
pub(crate) const RESET_STATEMENTS_KEEP: &str = reset_statements!(
    "DEALLOCATE ALL; ",
    "SELECT 1 FROM (SELECT pg_catalog.count(*) AS n FROM _u) AS _c \
     WHERE _c.n OPERATOR(pg_catalog.<) 0; ",
    ""
);
// A prepared statement holds a plan, so this needs the servers that keep plans.
// Check for live objects in pg_my_temp_schema() right before DISCARD TEMP drops
// them (DISCARD TEMP leaves the schema OID itself allocated for the session).
pub(crate) const RESET_STATEMENTS_KEEP_PREPARED: &str = reset_statements!(
    "",
    "SELECT (pg_catalog.pg_my_temp_schema() OPERATOR(pg_catalog.<>) 0::pg_catalog.oid \
     AND EXISTS (SELECT 1 FROM pg_catalog.pg_depend AS _d \
     WHERE _d.refclassid OPERATOR(pg_catalog.=) 'pg_catalog.pg_namespace'::pg_catalog.regclass \
     AND _d.refobjid OPERATOR(pg_catalog.=) pg_catalog.pg_my_temp_schema())) AS had_temp \
     FROM (SELECT pg_catalog.count(*) AS n FROM _u) AS _c \
     WHERE _c.n OPERATOR(pg_catalog.>=) 0; ",
    ""
);
pub(crate) const RESET_COMMIT_DISCARD: &str = concat!(
    reset_statements!(
        "DEALLOCATE ALL; ",
        "SELECT 1 FROM (SELECT pg_catalog.count(*) AS n FROM _u) AS _c \
         WHERE _c.n OPERATOR(pg_catalog.<) 0; ",
        "DISCARD PLANS; "
    ),
    "; COMMIT"
);
pub(crate) const RESET_COMMIT_KEEP: &str = concat!(
    reset_statements!(
        "DEALLOCATE ALL; ",
        "SELECT 1 FROM (SELECT pg_catalog.count(*) AS n FROM _u) AS _c \
         WHERE _c.n OPERATOR(pg_catalog.<) 0; ",
        ""
    ),
    "; COMMIT"
);

// Require every server prepared statement to be an executed sqlx_s_<n>
// protocol statement: in sqlx-postgres 0.9.1, Parse orphans from cancelled or
// failed prepare() calls never reach Bind/Execute (0 generic and 0 custom
// plans), so filtering on execution closes equal-count orphan masking too.
const COUNT_STATEMENTS: &str = "\
SELECT pg_catalog.count(*) AS total, \
pg_catalog.count(*) FILTER (\
WHERE NOT s.from_sql \
AND s.name::pg_catalog.text OPERATOR(pg_catalog.~) '^sqlx_s_[0-9]+$' \
AND (s.generic_plans OPERATOR(pg_catalog.>) 0::pg_catalog.int8 \
OR s.custom_plans OPERATOR(pg_catalog.>) 0::pg_catalog.int8)\
) AS from_driver \
FROM pg_catalog.pg_prepared_statements AS s";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PlanCache {
    Discard,
    KeepIfSafe,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum PlanAction {
    Discard,
    Keep,
}

impl PlanCache {
    pub(crate) const fn resolve(self, server_version: Option<u32>) -> PlanAction {
        match self {
            Self::KeepIfSafe if startup_version_keeps_plans(server_version) => PlanAction::Keep,
            Self::Discard | Self::KeepIfSafe => PlanAction::Discard,
        }
    }
}

// Discarding plans makes every checkout analyze and plan again each statement
// inside the routines it calls. Before 18.6 PostgreSQL missed role membership,
// role attribute (e.g. BYPASSRLS), and database ownership changes in cached
// RLS plans (CVE-2026-14666), so older servers still discard. SQLx parses the
// startup version text: 19beta1 and 19.0 both read as 190000 and discard
// proactively, while three-part 18.0.6 (180006), 20devel (200000), and stale
// pooler banners are caught by authoritative_version_keeps_plans on the row.
pub(crate) const fn startup_version_keeps_plans(server_version: Option<u32>) -> bool {
    matches!(server_version, Some(180_006..=180_099 | 190_001..))
}

pub(crate) fn authoritative_version_keeps_plans(
    server_version_num: &str,
    server_version: &str,
) -> bool {
    let Ok(num) = server_version_num.parse::<u32>() else {
        return false;
    };
    match num {
        180_006..190_000 => true,
        190_001.. if num % 10_000 != 0 => true,
        190_000.. if num % 10_000 == 0 => is_release_zero(num / 10_000, server_version),
        _ => false,
    }
}

fn is_release_zero(major: u32, server_version: &str) -> bool {
    let prefix = format!("{major}.0");
    let Some(rest) = server_version.strip_prefix(&prefix) else {
        return false;
    };
    rest.as_bytes()
        .first()
        .is_none_or(|b| !b.is_ascii_alphanumeric())
}

const POLICY_DEFAULTS: [(&str, &str); 4] = [
    ("default_transaction_isolation", "read committed"),
    ("default_transaction_read_only", "off"),
    ("default_transaction_deferrable", "off"),
    ("row_security", "on"),
];

pub(crate) struct ResetSql {
    pub(crate) discard: Arc<str>,
    pub(crate) keep: Arc<str>,
    pub(crate) keep_prepared: Arc<str>,
}

impl ResetSql {
    fn from_suffix(suffix: &str) -> Self {
        Self {
            discard: format!("{RESET_STATEMENTS_DISCARD}{suffix}").into(),
            keep: format!("{RESET_STATEMENTS_KEEP}{suffix}").into(),
            keep_prepared: format!("{RESET_STATEMENTS_KEEP_PREPARED}{suffix}; {COUNT_STATEMENTS}")
                .into(),
        }
    }

    pub(crate) fn select(&self, action: PlanAction) -> Arc<str> {
        Arc::clone(match action {
            PlanAction::Keep => &self.keep,
            PlanAction::Discard => &self.discard,
        })
    }
}

pub(crate) struct ProfileSql {
    pub(crate) verify_sql: String,
    pub(crate) verify_idle_sql: Arc<str>,
    pub(crate) set_role_sql: Arc<str>,
    pub(crate) reset_role_sql: Option<ResetSql>,
    pub(crate) reset_apply_verify_sql: Option<ResetSql>,
}

impl ProfileSql {
    pub(crate) fn build(
        effective_role: &str,
        schemas: &[String],
        search_path: &str,
        timeouts: PgSessionTimeouts,
        settings: &BTreeMap<String, String>,
    ) -> Self {
        let schemas_array = text_array_literal(schemas.iter().map(String::as_str));
        let timeout_names_array =
            text_array_literal(timeouts.as_pairs().into_iter().map(|(name, _)| name));
        let setting_names_array = text_array_literal(
            POLICY_DEFAULTS
                .into_iter()
                .map(|(name, _)| name)
                .chain(settings.keys().map(String::as_str)),
        );
        let verify_sql = select_observation(
            &schemas_array,
            &timeout_names_array,
            &setting_names_array,
            None,
        );
        let verify_idle_sql: Arc<str> = if settings.is_empty() {
            verify_sql.as_str().into()
        } else {
            let revalidate_array = text_array_literal(settings.keys().map(String::as_str));
            let select = select_observation(
                &schemas_array,
                &timeout_names_array,
                &setting_names_array,
                Some("_revalidated.n OPERATOR(pg_catalog.>=) 0"),
            );
            format!(
                "WITH revalidated AS MATERIALIZED (\
                    SELECT pg_catalog.set_config(setting.name, pg_catalog.current_setting(setting.name), false) \
                    FROM pg_catalog.unnest({revalidate_array}) WITH ORDINALITY AS setting(name, position) \
                    ORDER BY setting.position\
                ) {select} FROM (SELECT pg_catalog.count(*) AS n FROM revalidated) AS _revalidated"
            )
            .into()
        };
        let role = quote(effective_role);
        let set_role_sql: Arc<str> =
            format!("SET ROLE {role}; SET search_path = pg_catalog").into();
        // Keep the combined reset message pure ASCII so a dirty client_encoding
        // from a prior checkout cannot garble non-ASCII UTF-8 identifiers before
        // RESET ALL executes.
        let ascii_identifiers =
            effective_role.is_ascii() && schemas.iter().all(|schema| schema.is_ascii());
        let reset_role_sql =
            ascii_identifiers.then(|| ResetSql::from_suffix(&format!("; {set_role_sql}; COMMIT")));
        // Only timezone and custom dotted settings can carry sensitive values;
        // keep them out of SQL text via bound parameters in apply_and_verify.sql.
        let has_sensitive = settings.keys().any(|name| name != "application_name");
        let reset_apply_verify_sql = if has_sensitive || !ascii_identifiers {
            None
        } else {
            let (names, values) = assignment_pairs(search_path, timeouts, settings);
            let names_array = text_array_literal(names.iter().copied());
            let values_array = text_array_literal(values.iter().map(String::as_str));
            let select = select_observation(
                &schemas_array,
                &timeout_names_array,
                &setting_names_array,
                Some("_applied.n OPERATOR(pg_catalog.>=) 0"),
            );
            let suffix = format!(
                "; {set_role_sql}; \
                WITH applied AS MATERIALIZED (\
                    SELECT pg_catalog.set_config(setting.name, setting.value, false) \
                    FROM ROWS FROM (pg_catalog.unnest({names_array}), pg_catalog.unnest({values_array})) \
                         WITH ORDINALITY AS setting(name, value, position) \
                    ORDER BY setting.position\
                ) {select} \
                FROM (SELECT pg_catalog.count(*) AS n FROM applied) AS _applied; COMMIT"
            );
            Some(ResetSql::from_suffix(&suffix))
        };
        Self {
            verify_sql,
            verify_idle_sql,
            set_role_sql,
            reset_role_sql,
            reset_apply_verify_sql,
        }
    }
}

pub(crate) fn is_insufficient_privilege(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(database) if database.code().as_deref() == Some("42501")
    )
}

pub(crate) fn assignment_pairs<'a>(
    search_path: &str,
    timeouts: PgSessionTimeouts,
    settings: &'a BTreeMap<String, String>,
) -> (Vec<&'a str>, Vec<String>) {
    let mut names = Vec::with_capacity(9 + settings.len());
    let mut values = Vec::with_capacity(9 + settings.len());
    names.push("search_path");
    values.push(search_path.to_owned());
    for (key, value) in timeouts.as_pairs() {
        names.push(key);
        values.push(format!("{value}ms"));
    }
    for (key, value) in POLICY_DEFAULTS {
        names.push(key);
        values.push(value.to_owned());
    }
    for (key, value) in settings {
        names.push(key.as_str());
        values.push(value.clone());
    }
    (names, values)
}

fn select_observation(
    schemas_array: &str,
    timeout_names_array: &str,
    setting_names_array: &str,
    guard: Option<&str>,
) -> String {
    // Correlate array subqueries on the CTE aggregate guard so PostgreSQL keeps
    // them as SubPlans evaluated after CTE side effects instead of InitPlans.
    let (path, where_guard) = match guard {
        Some(condition) => (
            format!("CASE WHEN {condition} THEN pg_catalog.current_setting('search_path') END"),
            format!(" WHERE {condition}"),
        ),
        None => (
            "pg_catalog.current_setting('search_path')".to_owned(),
            String::new(),
        ),
    };
    let schemas = format!(
        "ARRAY(SELECT COALESCE((SELECT pg_catalog.has_schema_privilege(n.oid, 'USAGE') \
         FROM pg_catalog.pg_namespace n WHERE n.nspname OPERATOR(pg_catalog.=) declared.name), false) \
         FROM pg_catalog.unnest({schemas_array}) WITH ORDINALITY AS declared(name, position)\
         {where_guard} ORDER BY declared.position)"
    );
    let timeouts = format!(
        "ARRAY(SELECT (EXTRACT(EPOCH FROM pg_catalog.current_setting(declared.name, true)::pg_catalog.interval) \
         OPERATOR(pg_catalog.*) 1000::pg_catalog.numeric)::pg_catalog.int8 \
         FROM pg_catalog.unnest({timeout_names_array}) WITH ORDINALITY AS declared(name, position)\
         {where_guard} ORDER BY declared.position)"
    );
    let settings = format!(
        "ARRAY(SELECT pg_catalog.current_setting(declared.name) \
         FROM pg_catalog.unnest({setting_names_array}) WITH ORDINALITY AS declared(name, position)\
         {where_guard} ORDER BY declared.position)"
    );
    format!(
        "SELECT session_user::pg_catalog.text AS login, current_user::pg_catalog.text AS role, \
         pg_catalog.pg_has_role(session_user, current_user, 'SET') AS can_set_role, \
         {path} AS path, \
         {schemas} AS schemas, \
         {timeouts} AS timeouts, \
         {settings} AS settings, \
         pg_catalog.pg_current_xact_id_if_assigned()::pg_catalog.text AS xid, \
         pg_catalog.current_setting('transaction_isolation') AS isolation, \
         pg_catalog.current_setting('transaction_read_only') AS read_only, \
         pg_catalog.current_setting('server_version_num') AS server_version_num, \
         pg_catalog.current_setting('server_version') AS server_version"
    )
}

// Escape with E'...' doubling quotes and backslashes so parsing is identical
// regardless of standard_conforming_strings or backslash_quote session settings.
fn quote_literal(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 3);
    escaped.push_str("E'");
    for ch in value.chars() {
        match ch {
            '\'' => escaped.push_str("''"),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            _ => escaped.push(ch),
        }
    }
    escaped.push('\'');
    escaped
}

fn text_array_literal<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    let mut rendered = String::from("ARRAY[");
    for (index, value) in values.into_iter().enumerate() {
        if index > 0 {
            rendered.push_str(", ");
        }
        rendered.push_str(&quote_literal(value));
    }
    rendered.push_str("]::pg_catalog.text[]");
    rendered
}

struct Observation {
    login: String,
    role: String,
    can_set_role: bool,
    path: String,
    schemas: Vec<bool>,
    timeouts: Vec<Option<i64>>,
    settings: Vec<String>,
    xid: Option<String>,
    isolation: String,
    read_only: String,
    server_version_num: String,
    server_version: String,
}

pub(crate) struct VerifiedRow {
    pub(crate) xid: Option<String>,
    pub(crate) isolation: String,
    pub(crate) read_only: String,
    pub(crate) server_keeps_plans: bool,
}

impl sqlx::FromRow<'_, PgRow> for Observation {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            login: row.try_get("login")?,
            role: row.try_get("role")?,
            can_set_role: row.try_get("can_set_role")?,
            path: row.try_get("path")?,
            schemas: row.try_get("schemas")?,
            timeouts: row.try_get("timeouts")?,
            settings: row.try_get("settings")?,
            xid: row.try_get("xid")?,
            isolation: row.try_get("isolation")?,
            read_only: row.try_get("read_only")?,
            server_version_num: row.try_get("server_version_num")?,
            server_version: row.try_get("server_version")?,
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum StatementPersistence {
    Ephemeral,
    Persistent,
}

pub(crate) async fn fetch_exact_rows<const N: usize>(
    connection: &mut PgConnection,
    sql: Arc<str>,
) -> Result<[PgRow; N], sqlx::Error> {
    let mut rows = Vec::with_capacity(N);
    let mut stream = pin!(sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).fetch_many(connection));
    while let Some(item) = stream.try_next().await? {
        if let Either::Right(row) = item {
            if rows.len() == N {
                return Err(sqlx::Error::Protocol(
                    "PostgreSQL session profile observation returned unexpected rows".into(),
                ));
            }
            rows.push(row);
        }
    }
    rows.try_into().map_err(|_| sqlx::Error::RowNotFound)
}

pub(crate) fn kept_statements_clean(
    temp: &PgRow,
    counts: &PgRow,
    cached: i64,
) -> Result<bool, sqlx::Error> {
    Ok(!temp.try_get::<bool, _>("had_temp")?
        && counts.try_get::<i64, _>("total")? == cached
        && counts.try_get::<i64, _>("from_driver")? == cached)
}

impl PgSessionProfile {
    pub(crate) fn verify_sql(&self) -> &str {
        &self.sql().verify_sql
    }

    pub(crate) fn verify_idle_sql(&self) -> &str {
        &self.sql().verify_idle_sql
    }

    pub(crate) async fn fetch_single_observation(
        &self,
        connection: &mut PgConnection,
        sql: Arc<str>,
    ) -> Result<bool, sqlx::Error> {
        let [row] = fetch_exact_rows::<1>(connection, sql).await?;
        self.check_row(&row).map(|row| row.server_keeps_plans)
    }

    pub(crate) fn check_row(&self, row: &PgRow) -> Result<VerifiedRow, sqlx::Error> {
        let observed = <Observation as sqlx::FromRow<'_, PgRow>>::from_row(row)?;
        let timeout_values = self.timeouts.as_pairs().map(|(_, value)| value);
        let expected_settings: Vec<&str> = POLICY_DEFAULTS
            .into_iter()
            .map(|(_, value)| value)
            .chain(self.settings.values().map(String::as_str))
            .collect();
        if observed.login != self.login_role
            || observed.role != self.effective_role
            || !observed.can_set_role
            || observed.path != self.search_path
            || observed.schemas.len() != self.schemas.len()
            || observed.schemas.iter().any(|usable| !usable)
        {
            return Err(mismatch());
        }
        if observed.timeouts.iter().any(Option::is_none) {
            return Err(sqlx::Error::RowNotFound);
        }
        if observed.timeouts.len() != timeout_values.len()
            || observed
                .timeouts
                .iter()
                .zip(timeout_values)
                .any(|(actual, expected)| *actual != Some(i64::from(expected)))
            || observed.settings.len() != expected_settings.len()
            || observed
                .settings
                .iter()
                .zip(expected_settings)
                .any(|(actual, expected)| actual != expected)
        {
            return Err(mismatch());
        }
        let server_keeps_plans = authoritative_version_keeps_plans(
            &observed.server_version_num,
            &observed.server_version,
        );
        Ok(VerifiedRow {
            xid: observed.xid,
            isolation: observed.isolation,
            read_only: observed.read_only,
            server_keeps_plans,
        })
    }

    pub(crate) async fn apply_and_verify_parameterized(
        &self,
        connection: &mut PgConnection,
        persistence: StatementPersistence,
    ) -> Result<bool, sqlx::Error> {
        let (names, values) = assignment_pairs(&self.search_path, self.timeouts, &self.settings);
        self.run_apply_and_verify(connection, names, values, persistence)
            .await
    }

    pub(crate) async fn verify_persistent(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), sqlx::Error> {
        self.run_apply_and_verify(
            connection,
            Vec::new(),
            Vec::new(),
            StatementPersistence::Persistent,
        )
        .await
        .map(|_| ())
    }

    async fn run_apply_and_verify(
        &self,
        connection: &mut PgConnection,
        names: Vec<&str>,
        values: Vec<String>,
        persistence: StatementPersistence,
    ) -> Result<bool, sqlx::Error> {
        let timeout_names: Vec<&str> = self
            .timeouts
            .as_pairs()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let setting_names: Vec<&str> = POLICY_DEFAULTS
            .into_iter()
            .map(|(name, _)| name)
            .chain(self.settings.keys().map(String::as_str))
            .collect();
        let row = sqlx::query(include_str!("apply_and_verify.sql"))
            .persistent(persistence == StatementPersistence::Persistent)
            .bind(names)
            .bind(values)
            .bind(&self.schemas)
            .bind(timeout_names)
            .bind(setting_names)
            .fetch_one(connection)
            .await?;
        self.check_row(&row).map(|row| row.server_keeps_plans)
    }
}
