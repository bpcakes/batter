//! The profile observation's text, rendered for the simple-query protocol.
//!
//! This file names no crate item, so the live suite compiles this same
//! renderer and reads back what validation sends.

use std::fmt;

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

// The observation runs while body SQL controls the session, so it must not
// depend on session state the body can change. The simple-query protocol
// parses it afresh on every call, so no prepared statement the body could
// deallocate and re-create under the same name answers for it; every type,
// function and operator is `pg_catalog`-qualified, so neither `search_path`
// nor `pg_temp` can redirect it; and every inlined value is a dollar-quoted
// literal with a delimiter of its own (see `Literals`). Continuity comes back
// in a row of its own, the profile only while the gate is open: the session
// facts once, in a row after it, and each declared setting as a scalar text
// column of its own detail row: text-format arrays could not keep a value
// spelled `NULL` apart from SQL NULL, one column per setting would meet the
// server's target-list limit, and repeating the facts on every row would
// multiply the result. It calls only the functions the bound statement it
// replaces called, so no role needs a new grant.
pub(crate) const OBSERVATION: &str = include_str!("../validation.sql");

// The template's bind placeholders, in the order they appear in it.
pub(crate) const PLACEHOLDERS: [&str; 4] = [
    "$4::pg_catalog.bool",
    "$1::pg_catalog.text[]",
    "$2::pg_catalog.text[]",
    "$3::pg_catalog.text[]",
];

/// A declared value holds the statement's random delimiter part, so it
/// cannot be inlined; nothing was sent.
#[derive(Debug)]
pub(crate) struct DelimiterCollision;

impl fmt::Display for DelimiterCollision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a declared profile value holds the observation's delimiter")
    }
}

impl std::error::Error for DelimiterCollision {}

/// The literals of one statement, each dollar-quoted with a delimiter of its
/// own: `$t`, a random part drawn once per statement, `_` and the literal's
/// position, then `$`.
///
/// A dollar-quoted constant has no escape character and extends to the first
/// occurrence of its own delimiter, so a value is written raw. A value that
/// holds the random part is refused, which excludes every delimiter of the
/// statement and every value ending in one without its final `$`; the only
/// text that can close a literal is therefore its own closing delimiter, and
/// every opening delimiter follows template ASCII. A delimiter per literal,
/// not one per statement, is what keeps a byte merged under another client
/// encoding from moving a boundary; `PgSessionProfile`'s rustdoc states what
/// such an encoding can still do, and `docs/references/postgresql.md` records
/// the probes.
pub(crate) struct Literals {
    random: String,
    written: usize,
}

impl Literals {
    /// Draw the random part for one statement.
    pub(crate) fn fresh() -> Self {
        Self {
            random: uuid::Uuid::new_v4().simple().to_string(),
            written: 0,
        }
    }

    /// The statement's random part, which no inlined value may hold.
    #[cfg(test)]
    pub(crate) fn random(&self) -> &str {
        &self.random
    }

    /// Write `value` as the next literal, or refuse it before anything is sent.
    pub(crate) fn quote(&mut self, value: &str) -> Result<String, DelimiterCollision> {
        if value.contains(self.random.as_str()) {
            return Err(DelimiterCollision);
        }
        self.written += 1;
        let delimiter = format!("$t{}_{}$", self.random, self.written);
        Ok(format!("{delimiter}{value}{delimiter}"))
    }
}

/// Render the observation with a fresh random part.
pub(crate) fn observation(
    gate: ProfileGate<'_>,
    schemas: &[String],
    timeouts: &[&str],
    settings: &[&str],
) -> Result<String, DelimiterCollision> {
    observation_with(Literals::fresh(), gate, schemas, timeouts, settings)
}

// One pass over the template: each placeholder is searched for only in the
// text after the previous one, never inside a literal already inlined, because
// a declared name may itself spell a later placeholder.
pub(crate) fn observation_with(
    mut literals: Literals,
    gate: ProfileGate<'_>,
    schemas: &[String],
    timeouts: &[&str],
    settings: &[&str],
) -> Result<String, DelimiterCollision> {
    let values = [
        gate_condition(&mut literals, gate)?,
        text_array(&mut literals, schemas.iter().map(String::as_str))?,
        text_array(&mut literals, timeouts.iter().copied())?,
        text_array(&mut literals, settings.iter().copied())?,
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
    Ok(rendered)
}

// The gate compares the continuity columns with the expected transaction as
// `name` literals, through the name-to-text equality the schema lookup already
// uses, so it calls no further function. A missing XID makes it NULL: closed.
fn gate_condition(
    literals: &mut Literals,
    gate: ProfileGate<'_>,
) -> Result<String, DelimiterCollision> {
    Ok(match gate {
        ProfileGate::Unconditional => "true".to_owned(),
        ProfileGate::Continuity(xid) => format!(
            "({}::pg_catalog.name OPERATOR(pg_catalog.=) continuity.xid \
             AND {}::pg_catalog.name OPERATOR(pg_catalog.=) continuity.isolation \
             AND {}::pg_catalog.name OPERATOR(pg_catalog.=) continuity.read_only)",
            literals.quote(xid)?,
            literals.quote("read committed")?,
            literals.quote("off")?
        ),
    })
}

fn text_array<'a>(
    literals: &mut Literals,
    values: impl Iterator<Item = &'a str>,
) -> Result<String, DelimiterCollision> {
    let elements = values
        .map(|value| literals.quote(value))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!("ARRAY[{}]::pg_catalog.text[]", elements.join(", ")))
}
