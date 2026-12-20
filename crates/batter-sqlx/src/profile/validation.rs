use super::{PgSessionProfile, PgSessionTimeouts, mismatch, quote};
use sqlx::{PgConnection, Row, postgres::PgRow};
use std::collections::BTreeMap;

pub(crate) const RESET_STATEMENTS: &str = "\
ROLLBACK; \
CLOSE ALL; \
SET SESSION AUTHORIZATION DEFAULT; \
RESET ALL; \
DEALLOCATE ALL; \
UNLISTEN *; \
DISCARD PLANS; \
DISCARD TEMP; \
DISCARD SEQUENCES";

const POLICY_DEFAULTS: [(&str, &str); 4] = [
    ("default_transaction_isolation", "read committed"),
    ("default_transaction_read_only", "off"),
    ("default_transaction_deferrable", "off"),
    ("row_security", "on"),
];

pub(crate) struct ProfileSql {
    pub(crate) verify_sql: String,
    pub(crate) verify_idle_sql: String,
    pub(crate) reset_role_sql: String,
    pub(crate) reset_apply_verify_sql: Option<String>,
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
        let custom_names: Vec<&str> = settings
            .keys()
            .map(String::as_str)
            .filter(|name| name.contains('.'))
            .collect();
        let verify_idle_sql = if custom_names.is_empty() {
            verify_sql.clone()
        } else {
            let revalidate_array = text_array_literal(custom_names);
            let select = select_observation(
                &schemas_array,
                &timeout_names_array,
                &setting_names_array,
                Some("_revalidated.n >= 0"),
            );
            format!(
                "WITH revalidated AS MATERIALIZED (\
                    SELECT pg_catalog.set_config(setting.name, pg_catalog.current_setting(setting.name), false) \
                    FROM pg_catalog.unnest({revalidate_array}) WITH ORDINALITY AS setting(name, position) \
                    ORDER BY setting.position\
                ) {select} FROM (SELECT count(*) AS n FROM revalidated) AS _revalidated"
            )
        };
        let role = quote(effective_role);
        let reset_role_sql = format!(
            "{RESET_STATEMENTS}; SET ROLE {role}; SELECT pg_catalog.pg_advisory_unlock_all()"
        );
        // Only timezone and custom dotted settings can carry sensitive values;
        // keep them out of SQL text via bound parameters in apply_and_verify.sql.
        let has_sensitive = settings.keys().any(|name| name != "application_name");
        let reset_apply_verify_sql = if has_sensitive {
            None
        } else {
            let (names, values) = assignment_pairs(search_path, timeouts, settings);
            let names_array = text_array_literal(names.iter().copied());
            let values_array = text_array_literal(values.iter().map(String::as_str));
            let select = select_observation(
                &schemas_array,
                &timeout_names_array,
                &setting_names_array,
                Some("_unlocked.n >= 0 AND _applied.n >= 0"),
            );
            Some(format!(
                "{RESET_STATEMENTS}; SET ROLE {role}; \
                WITH unlocked AS MATERIALIZED (SELECT pg_catalog.pg_advisory_unlock_all()), \
                applied AS MATERIALIZED (\
                    SELECT pg_catalog.set_config(setting.name, setting.value, false) \
                    FROM ROWS FROM (pg_catalog.unnest({names_array}), pg_catalog.unnest({values_array})) \
                         WITH ORDINALITY AS setting(name, value, position) \
                    ORDER BY setting.position\
                ) {select} \
                FROM (SELECT count(*) AS n FROM unlocked) AS _unlocked, \
                     (SELECT count(*) AS n FROM applied) AS _applied"
            ))
        };
        Self {
            verify_sql,
            verify_idle_sql,
            reset_role_sql,
            reset_apply_verify_sql,
        }
    }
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
         FROM pg_catalog.pg_namespace n WHERE n.nspname = declared.name), false) \
         FROM pg_catalog.unnest({schemas_array}) WITH ORDINALITY AS declared(name, position)\
         {where_guard} ORDER BY declared.position)"
    );
    let timeouts = format!(
        "ARRAY(SELECT (EXTRACT(EPOCH FROM pg_catalog.current_setting(declared.name, true)::interval) \
         * 1000)::bigint \
         FROM pg_catalog.unnest({timeout_names_array}) WITH ORDINALITY AS declared(name, position)\
         {where_guard} ORDER BY declared.position)"
    );
    let settings = format!(
        "ARRAY(SELECT pg_catalog.current_setting(declared.name) \
         FROM pg_catalog.unnest({setting_names_array}) WITH ORDINALITY AS declared(name, position)\
         {where_guard} ORDER BY declared.position)"
    );
    format!(
        "SELECT session_user::text AS login, current_user::text AS role, \
         pg_catalog.pg_has_role(session_user, current_user, 'SET') AS can_set_role, \
         {path} AS path, \
         {schemas} AS schemas, \
         {timeouts} AS timeouts, \
         {settings} AS settings, \
         pg_catalog.pg_current_xact_id_if_assigned()::text AS xid, \
         pg_catalog.current_setting('transaction_isolation') AS isolation, \
         pg_catalog.current_setting('transaction_read_only') AS read_only"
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
    rendered.push_str("]::text[]");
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
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum StatementPersistence {
    Ephemeral,
    Persistent,
}

impl PgSessionProfile {
    pub(crate) fn verify_sql(&self) -> &str {
        &self.sql.verify_sql
    }

    pub(crate) fn check_row(
        &self,
        row: &PgRow,
    ) -> Result<(Option<String>, String, String), sqlx::Error> {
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
        Ok((observed.xid, observed.isolation, observed.read_only))
    }

    pub(crate) async fn apply_and_verify_parameterized(
        &self,
        connection: &mut PgConnection,
        persistence: StatementPersistence,
    ) -> Result<(), sqlx::Error> {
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
    }

    async fn run_apply_and_verify(
        &self,
        connection: &mut PgConnection,
        names: Vec<&str>,
        values: Vec<String>,
        persistence: StatementPersistence,
    ) -> Result<(), sqlx::Error> {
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
        self.check_row(&row).map(|_| ())
    }
}
