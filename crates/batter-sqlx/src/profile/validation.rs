use super::{PgSessionProfile, mismatch};
use sqlx::{FromRow, PgConnection, Row, postgres::PgRow};

// All declared profile facts and atomic continuity come from one statement.
// Arrays preserve declaration order and missing timeout rows remain explicit;
// an empty custom-setting or schema result cannot make a partial check pass.
struct Observation {
    login: String,
    role: String,
    can_set_role: bool,
    path: String,
    schemas: Vec<bool>,
    timeouts: Vec<Option<i64>>,
    // Hex-encoded values; see `OBSERVATION`.
    settings: Vec<String>,
    xid: Option<String>,
    isolation: String,
    read_only: String,
}

impl FromRow<'_, PgRow> for Observation {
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

/// One validation statement's facts: the transaction's continuity, plus the
/// declared profile's verdict. Callers inside a transaction check continuity
/// first, so a profile mismatch can never hide a replaced transaction.
pub(crate) struct ProfiledContinuity {
    pub(crate) xid: Option<String>,
    pub(crate) isolation: String,
    pub(crate) read_only: String,
    pub(crate) profile: Result<(), sqlx::Error>,
}

impl PgSessionProfile {
    pub(crate) async fn verify(&self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        self.observe_transaction(connection).await?.profile
    }

    pub(crate) async fn observe_transaction(
        &self,
        connection: &mut PgConnection,
    ) -> Result<ProfiledContinuity, sqlx::Error> {
        let (timeout_names, timeout_values): (Vec<_>, Vec<_>) =
            self.timeouts.as_pairs().into_iter().unzip();
        let (setting_names, setting_values): (Vec<_>, Vec<_>) = [
            ("default_transaction_isolation", "read committed"),
            ("default_transaction_read_only", "off"),
            ("default_transaction_deferrable", "off"),
            ("row_security", "on"),
        ]
        .into_iter()
        .chain(
            self.settings
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .unzip();
        let statement = observation(&self.schemas, &timeout_names, &setting_names);
        let row = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .fetch_one(connection)
            .await?;
        let observed = Observation::from_row(&row)?;
        let profile = self.check(&observed, &timeout_values, &setting_values);
        Ok(ProfiledContinuity {
            xid: observed.xid,
            isolation: observed.isolation,
            read_only: observed.read_only,
            profile,
        })
    }

    fn check(
        &self,
        observed: &Observation,
        timeout_values: &[u32],
        setting_values: &[&str],
    ) -> Result<(), sqlx::Error> {
        if observed.login != self.login_role
            || observed.role != self.effective_role
            || !observed.can_set_role
            || observed.path != self.search_path
            || observed.schemas.len() != self.schemas.len()
            || observed.schemas.iter().any(|usable| !usable)
        {
            return Err(mismatch());
        }
        // Match the old fetch_one failure for an absent declared timeout, rather
        // than silently omitting the setting through an inner join.
        if observed.timeouts.iter().any(Option::is_none) {
            return Err(sqlx::Error::RowNotFound);
        }
        if observed.timeouts.len() != timeout_values.len()
            || observed
                .timeouts
                .iter()
                .zip(timeout_values)
                .any(|(actual, expected)| *actual != Some(i64::from(*expected)))
            || observed.settings.len() != setting_values.len()
            || observed
                .settings
                .iter()
                .zip(setting_values)
                .any(|(actual, expected)| *actual != hex(expected))
        {
            return Err(mismatch());
        }
        Ok(())
    }
}

// The observation runs while body SQL controls the session, so it must not
// depend on session state the body can change. The simple-query protocol
// parses it afresh on every call, so no prepared statement the body could
// deallocate and re-create under the same name answers for it; every type,
// function and operator is `pg_catalog`-qualified, so neither `search_path`
// nor `pg_temp` can redirect it; and the declared names are inlined as
// hex-decoded literals, which no `standard_conforming_strings` setting can
// reinterpret. Setting values come back hex-encoded for the same reason: a
// value spelled like `NULL` must not read as a missing array element.
const OBSERVATION: &str = include_str!("validation.sql");

fn observation(schemas: &[String], timeouts: &[&str], settings: &[&str]) -> String {
    OBSERVATION
        .replacen(
            "$1::pg_catalog.text[]",
            &text_array(schemas.iter().map(String::as_str)),
            1,
        )
        .replacen(
            "$2::pg_catalog.text[]",
            &text_array(timeouts.iter().copied()),
            1,
        )
        .replacen(
            "$3::pg_catalog.text[]",
            &text_array(settings.iter().copied()),
            1,
        )
}

fn text_array<'a>(values: impl Iterator<Item = &'a str>) -> String {
    let elements: Vec<String> = values
        .map(|value| {
            format!(
                "pg_catalog.convert_from(pg_catalog.decode('{}', 'hex'), 'UTF8')",
                hex(value)
            )
        })
        .collect();
    format!("ARRAY[{}]::pg_catalog.text[]", elements.join(", "))
}

// Lower-case hex, as PostgreSQL's `encode(..., 'hex')` writes it.
fn hex(value: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(value.len() * 2);
    for byte in value.bytes() {
        encoded.push(char::from(DIGITS[usize::from(byte >> 4)]));
        encoded.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    encoded
}

#[cfg(test)]
mod tests;
