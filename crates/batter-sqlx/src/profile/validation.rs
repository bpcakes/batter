use super::{PgSessionProfile, mismatch};
use sqlx::{PgConnection, Row, postgres::PgRow};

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
        let observed: Observation = sqlx::query_as(include_str!("validation.sql"))
            .bind(&self.schemas)
            .bind(timeout_names)
            .bind(setting_names)
            .fetch_one(connection)
            .await?;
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
            || observed.settings != setting_values
        {
            return Err(mismatch());
        }
        Ok(())
    }
}
