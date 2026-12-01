mod render;

pub(crate) use render::ProfileGate;

use super::{PgProfileError, PgSessionProfile, mismatch};
use render::DelimiterCollision;
use sqlx::{PgConnection, Row, postgres::PgRow};

// All declared profile facts and atomic continuity come from one statement.
// Arrays preserve declaration order and missing timeout rows remain explicit;
// an empty custom-setting or schema result cannot make a partial check pass.
// The continuity row holds no profile fact and is decoded on its own; profile
// facts are evaluated and sent only while the gate is open, and decoded inside
// the profile verdict, so a value the session can no longer decode is drift.
struct ProfileFacts {
    login: String,
    role: String,
    can_set_role: bool,
    path: String,
    schemas: Vec<bool>,
    timeouts: Vec<Option<i64>>,
    // One value per setting row, in declaration order.
    settings: Vec<String>,
}

impl ProfileFacts {
    // The facts row carries the session facts and no setting; each setting row
    // carries one declared setting, at its declared position, and no facts.
    fn from_rows(facts: &PgRow, details: &[PgRow]) -> Result<Self, sqlx::Error> {
        part(facts, 1)?;
        let mut settings = Vec::with_capacity(details.len());
        for (index, row) in details.iter().enumerate() {
            part(row, 2)?;
            let position: i64 = row.try_get("setting_position")?;
            if usize::try_from(position).ok() != Some(index + 1) {
                return Err(sqlx::Error::Protocol(
                    "profile observation rows out of declaration order".into(),
                ));
            }
            settings.push(row.try_get("setting")?);
        }
        Ok(Self {
            login: facts.try_get("login")?,
            role: facts.try_get("role")?,
            can_set_role: facts.try_get("can_set_role")?,
            path: facts.try_get("path")?,
            schemas: facts.try_get("schemas")?,
            timeouts: facts.try_get("timeouts")?,
            settings,
        })
    }
}

// Each row says which part of the observation it carries.
fn part(row: &PgRow, expected: i64) -> Result<(), sqlx::Error> {
    if row.try_get::<i64, _>("part")? == expected {
        Ok(())
    } else {
        Err(sqlx::Error::Protocol(
            "profile observation rows out of order".into(),
        ))
    }
}

/// The declared profile's part of one observation.
pub(crate) enum ProfileReading {
    /// No profile row followed the continuity row: the server evaluated and
    /// sent no profile fact. Under [`ProfileGate::Continuity`] that is the
    /// answer for a changed transaction; under [`ProfileGate::Unconditional`]
    /// the facts were required.
    Withheld,
    /// The facts were sent, and this is the declared profile's verdict on
    /// them: drift and a value the session can no longer decode included.
    Evaluated(Result<(), sqlx::Error>),
}

/// One validation statement's facts: the transaction's continuity, plus the
/// declared profile's part. A caller inside a transaction decides both in one
/// match, so a profile mismatch can never hide a replaced transaction.
pub(crate) struct ProfiledContinuity {
    pub(crate) xid: Option<String>,
    pub(crate) isolation: String,
    pub(crate) read_only: String,
    pub(crate) profile: ProfileReading,
}

impl PgSessionProfile {
    pub(crate) async fn verify(&self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        match self
            .observe(connection, ProfileGate::Unconditional)
            .await?
            .profile
        {
            ProfileReading::Evaluated(verdict) => verdict,
            // The unconditional gate is always open: the facts were required.
            ProfileReading::Withheld => Err(sqlx::Error::RowNotFound),
        }
    }

    pub(crate) async fn observe(
        &self,
        connection: &mut PgConnection,
        gate: ProfileGate<'_>,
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
        let statement = render::observation(gate, &self.schemas, &timeout_names, &setting_names)
            .map_err(|DelimiterCollision| {
                sqlx::Error::Configuration(Box::new(PgProfileError(
                    "profile name holds the observation's delimiter",
                )))
            })?;
        let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .fetch_all(connection)
            .await?;
        let (continuity, rest) = rows.split_first().ok_or(sqlx::Error::RowNotFound)?;
        part(continuity, 0)?;
        let xid = continuity.try_get("xid")?;
        let isolation = continuity.try_get("isolation")?;
        let read_only = continuity.try_get("read_only")?;
        let profile = match rest.split_first() {
            Some((facts, details)) => ProfileReading::Evaluated(
                ProfileFacts::from_rows(facts, details)
                    .and_then(|observed| self.check(&observed, &timeout_values, &setting_values)),
            ),
            None => ProfileReading::Withheld,
        };
        Ok(ProfiledContinuity {
            xid,
            isolation,
            read_only,
            profile,
        })
    }

    fn check(
        &self,
        observed: &ProfileFacts,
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

#[cfg(test)]
mod tests;
