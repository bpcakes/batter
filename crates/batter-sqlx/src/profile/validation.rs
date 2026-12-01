use super::{PgSessionProfile, mismatch};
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

/// When the observation evaluates and sends the declared profile's facts.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ProfileGate<'a> {
    /// Only while the session is still in the transaction with this XID, in
    /// read committed and read write: a continuity mismatch returns the
    /// continuity row alone, without evaluating or sending any profile fact.
    Continuity(&'a str),
    /// Always, for a check that compares no continuity (an idle session, or a
    /// snapshot whose own transaction is read-only).
    Unconditional,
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
        self.observe(connection, ProfileGate::Unconditional)
            .await?
            .profile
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
        let statement = observation(gate, &self.schemas, &timeout_names, &setting_names);
        let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .fetch_all(connection)
            .await?;
        let (continuity, rest) = rows.split_first().ok_or(sqlx::Error::RowNotFound)?;
        part(continuity, 0)?;
        let xid = continuity.try_get("xid")?;
        let isolation = continuity.try_get("isolation")?;
        let read_only = continuity.try_get("read_only")?;
        // The gate withholds the profile part exactly when continuity differs,
        // which callers compare first; reaching a withheld part means the two
        // disagree, and counts as drift.
        let profile = match rest.split_first() {
            Some((facts, details)) => ProfileFacts::from_rows(facts, details)
                .and_then(|observed| self.check(&observed, &timeout_values, &setting_values)),
            None => Err(sqlx::Error::RowNotFound),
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

// The observation runs while body SQL controls the session, so it must not
// depend on session state the body can change. The simple-query protocol
// parses it afresh on every call, so no prepared statement the body could
// deallocate and re-create under the same name answers for it; every type,
// function and operator is `pg_catalog`-qualified, so neither `search_path`
// nor `pg_temp` can redirect it; and declared names are inlined as escape-string
// literals, which no `standard_conforming_strings` setting can reinterpret.
// Continuity comes back in a row of its own, the profile only while the gate
// is open: the session facts once, in a row after it, and each declared setting
// as a scalar text column of its own detail row: text-format arrays could not
// keep a value spelled `NULL` apart from SQL NULL, one column per setting would
// meet the server's target-list limit, and repeating the facts on every row
// would multiply the result. It calls only the functions the bound statement it
// replaces called, so no role needs a new grant.
const OBSERVATION: &str = include_str!("validation.sql");

// The template's bind placeholders, in the order they appear in it.
const PLACEHOLDERS: [&str; 4] = [
    "$4::pg_catalog.bool",
    "$1::pg_catalog.text[]",
    "$2::pg_catalog.text[]",
    "$3::pg_catalog.text[]",
];

// One pass over the template: each placeholder is searched for only in the
// text after the previous one, never inside a literal already inlined, because
// a declared name may itself spell a later placeholder.
fn observation(
    gate: ProfileGate<'_>,
    schemas: &[String],
    timeouts: &[&str],
    settings: &[&str],
) -> String {
    let values = [
        gate_condition(gate),
        text_array(schemas.iter().map(String::as_str)),
        text_array(timeouts.iter().copied()),
        text_array(settings.iter().copied()),
    ];
    let mut rendered =
        String::with_capacity(OBSERVATION.len() + values.iter().map(String::len).sum::<usize>());
    let mut rest = OBSERVATION;
    for (placeholder, value) in PLACEHOLDERS.into_iter().zip(&values) {
        let (before, after) = rest
            .split_once(placeholder)
            .expect("validation.sql holds each placeholder once, in order");
        rendered.push_str(before);
        rendered.push_str(value);
        rest = after;
    }
    rendered.push_str(rest);
    rendered
}

// The gate compares the continuity columns with the expected transaction as
// `name` literals, through the name-to-text equality the schema lookup already
// uses, so it calls no further function. A missing XID makes it NULL: closed.
fn gate_condition(gate: ProfileGate<'_>) -> String {
    match gate {
        ProfileGate::Unconditional => "true".to_owned(),
        ProfileGate::Continuity(xid) => format!(
            "({}::pg_catalog.name OPERATOR(pg_catalog.=) continuity.xid \
             AND E'read committed'::pg_catalog.name OPERATOR(pg_catalog.=) continuity.isolation \
             AND E'off'::pg_catalog.name OPERATOR(pg_catalog.=) continuity.read_only)",
            literal(xid)
        ),
    }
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
