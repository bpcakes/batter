use super::{PgSessionProfile, mismatch};
use sqlx::{PgConnection, Row, postgres::PgRow};

// All declared profile facts and atomic continuity come from one statement.
// Arrays preserve declaration order and missing timeout rows remain explicit;
// an empty custom-setting or schema result cannot make a partial check pass.
// Only continuity is decoded as the statement's result: the profile facts are
// decoded inside the profile verdict, so a value the session can no longer
// decode (after a body changed `client_encoding`, say) is profile drift and
// never hides a continuity change the same header shows.
struct ProfileFacts {
    login: String,
    role: String,
    can_set_role: bool,
    path: String,
    schemas: Vec<bool>,
    timeouts: Vec<Option<i64>>,
    // One value per detail row, in declaration order.
    settings: Vec<String>,
}

impl ProfileFacts {
    // The header row carries the session facts and no setting; each detail row
    // carries one declared setting, at its declared position, and no facts.
    fn from_rows(header: &PgRow, details: &[PgRow]) -> Result<Self, sqlx::Error> {
        let mut settings = Vec::with_capacity(details.len());
        for (index, row) in details.iter().enumerate() {
            let position: i64 = row.try_get("setting_position")?;
            if usize::try_from(position).ok() != Some(index + 1) {
                return Err(sqlx::Error::Protocol(
                    "profile observation rows out of declaration order".into(),
                ));
            }
            settings.push(row.try_get("setting")?);
        }
        Ok(Self {
            login: header.try_get("login")?,
            role: header.try_get("role")?,
            can_set_role: header.try_get("can_set_role")?,
            path: header.try_get("path")?,
            schemas: header.try_get("schemas")?,
            timeouts: header.try_get("timeouts")?,
            settings,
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
        let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .fetch_all(connection)
            .await?;
        let (header, details) = rows.split_first().ok_or(sqlx::Error::RowNotFound)?;
        // Continuity first: these three columns are ASCII in every client
        // encoding, and nothing a profile value does can fail their decoding.
        let xid = header.try_get("xid")?;
        let isolation = header.try_get("isolation")?;
        let read_only = header.try_get("read_only")?;
        let profile = ProfileFacts::from_rows(header, details)
            .and_then(|observed| self.check(&observed, &timeout_values, &setting_values));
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

// The observation runs while body SQL controls the session, so it must not
// depend on session state the body can change. The simple-query protocol
// parses it afresh on every call, so no prepared statement the body could
// deallocate and re-create under the same name answers for it; every type,
// function and operator is `pg_catalog`-qualified, so neither `search_path`
// nor `pg_temp` can redirect it; and declared names are inlined as escape-string
// literals, which no `standard_conforming_strings` setting can reinterpret.
// The session facts come back once, in a header row, and each declared setting
// as a scalar text column of its own detail row: text-format arrays could not
// keep a value spelled `NULL` apart from SQL NULL, one column per setting would
// meet the server's target-list limit, and repeating the facts on every row
// would multiply the result. It calls only the functions the bound statement it
// replaces called, so no role needs a new grant.
const OBSERVATION: &str = include_str!("validation.sql");

// The template's bind placeholders, in the order they appear in it.
const PLACEHOLDERS: [&str; 3] = [
    "$1::pg_catalog.text[]",
    "$2::pg_catalog.text[]",
    "$3::pg_catalog.text[]",
];

// One pass over the template: each placeholder is searched for only in the
// text after the previous one, never inside a literal already inlined, because
// a declared name may itself spell a later placeholder.
fn observation(schemas: &[String], timeouts: &[&str], settings: &[&str]) -> String {
    let arrays = [
        text_array(schemas.iter().map(String::as_str)),
        text_array(timeouts.iter().copied()),
        text_array(settings.iter().copied()),
    ];
    let mut rendered =
        String::with_capacity(OBSERVATION.len() + arrays.iter().map(String::len).sum::<usize>());
    let mut rest = OBSERVATION;
    for (placeholder, array) in PLACEHOLDERS.into_iter().zip(&arrays) {
        let (before, after) = rest
            .split_once(placeholder)
            .expect("validation.sql holds each placeholder once, in order");
        rendered.push_str(before);
        rendered.push_str(array);
        rest = after;
    }
    rendered.push_str(rest);
    rendered
}

fn text_array<'a>(values: impl Iterator<Item = &'a str>) -> String {
    let elements: Vec<String> = values.map(literal).collect();
    format!("ARRAY[{}]::pg_catalog.text[]", elements.join(", "))
}

// An escape-string literal: PostgreSQL always reads backslash escapes in `E''`
// strings, whatever `standard_conforming_strings` says, so doubling every
// backslash and quote keeps the value exact. It calls no function.
fn literal(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 3);
    quoted.push_str("E'");
    for character in value.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '\'' => quoted.push_str("''"),
            other => quoted.push(other),
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests;
