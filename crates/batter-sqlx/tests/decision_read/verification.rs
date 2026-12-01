//! The profile verification as the adapter sends it: one simple Query that the
//! crate's own renderer produced for [`LOGIN`]'s profile. The peer recognizes
//! only that exact text and answers it as PostgreSQL does, in text format.

use crate::encode::{BOOL, BOOL_ARRAY, INT8, INT8_ARRAY, TEXT, data_row, message};
use crate::frontend::Frontend;
use crate::protocol::{LOGIN, row_description};
use crate::render::{Literals, ProfileGate, observation_with};

/// What the adapter inlines for [`LOGIN`]'s profile: its one trusted schema,
/// the four server timeouts and the four transaction defaults it always
/// checks, with the values a satisfying session reports; no custom setting.
const SCHEMA: &str = "public";
const TIMEOUTS: [&str; 4] = [
    "statement_timeout",
    "lock_timeout",
    "idle_in_transaction_session_timeout",
    "transaction_timeout",
];
const SETTINGS: [(&str, &str); 4] = [
    ("default_transaction_isolation", "read committed"),
    ("default_transaction_read_only", "off"),
    ("default_transaction_deferrable", "off"),
    ("row_security", "on"),
];
const SEARCH_PATH: &str = "\"public\", pg_temp";

/// The verification text for [`LOGIN`]'s profile, with a fresh random
/// delimiter part.
pub fn rendered() -> String {
    rendered_with(Literals::fresh()).0
}

// The text and the random part it was rendered with.
fn rendered_with(literals: Literals) -> (String, String) {
    let random = literals.random().to_owned();
    let settings = SETTINGS.map(|(name, _)| name);
    let text = observation_with(
        literals,
        ProfileGate::Unconditional,
        &[SCHEMA.to_owned()],
        &TIMEOUTS,
        &settings,
    )
    .expect("no declared name holds a random part");
    (text, random)
}

/// Whether `sql` is exactly the verification the adapter renders for
/// [`LOGIN`]'s profile with the random delimiter part `sql` carries. The
/// renderer draws its own random part and refuses a value that holds it, so
/// that part occurs only in delimiters: replacing it with the received one
/// gives exactly the text the renderer produces with that part.
pub fn observation(sql: &str) -> bool {
    let Some(random) = random_part(sql) else {
        return false;
    };
    let (text, fresh) = rendered_with(Literals::fresh());
    text.replace(&fresh, random) == sql
}

// The random part of the first delimiter, `$t` and 32 lowercase hex digits
// followed by `_`, as the renderer writes it.
fn random_part(sql: &str) -> Option<&str> {
    let (_, after) = sql.split_once("$t")?;
    let random = after.get(..32)?;
    let hex = random
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    (hex && after.get(32..)?.starts_with('_')).then_some(random)
}

/// Whether a recorded message is that verification.
pub fn sent(message: &Frontend) -> bool {
    matches!(message, Frontend::Query(sql) if observation(sql))
}

/// A recorded message, with a recognized verification's random delimiter part
/// replaced by a fixed token, so that two acquisitions' transcripts compare
/// equal exactly when they differ only in that part. Every other message,
/// including any other Query, is unchanged.
pub fn fixed_random(message: &Frontend) -> Frontend {
    match message {
        Frontend::Query(sql) if observation(sql) => {
            let random = random_part(sql).expect("a recognized verification has one");
            Frontend::Query(sql.replace(random, "RANDOM"))
        }
        other => other.clone(),
    }
}

/// The observation's columns, in its select list's order.
const COLUMNS: [(&str, u32, i16); 12] = [
    ("part", INT8, 8),
    ("xid", TEXT, -1),
    ("isolation", TEXT, -1),
    ("read_only", TEXT, -1),
    ("login", TEXT, -1),
    ("role", TEXT, -1),
    ("can_set_role", BOOL, 1),
    ("path", TEXT, -1),
    ("schemas", BOOL_ARRAY, -1),
    ("timeouts", INT8_ARRAY, -1),
    ("setting_position", INT8, 8),
    ("setting", TEXT, -1),
];

/// PostgreSQL's reply to the verification before ReadyForQuery, for an idle
/// session that satisfies [`LOGIN`]'s profile: the row description, then the
/// continuity row (no transaction ID outside a transaction block, read
/// committed, read write), the facts row and one row per declared setting, in
/// declaration order, every value in text format.
pub fn reply(out: &mut Vec<u8>) {
    row_description(out, &COLUMNS);
    let row = |values: &[(usize, &str)]| {
        let mut columns = vec![None; COLUMNS.len()];
        for (column, value) in values {
            columns[*column] = Some(value.as_bytes().to_vec());
        }
        columns
    };
    data_row(out, &row(&[(0, "0"), (2, "read committed"), (3, "off")]));
    data_row(
        out,
        &row(&[
            (0, "1"),
            (4, LOGIN),
            (5, LOGIN),
            (6, "t"),
            (7, SEARCH_PATH),
            (8, "{t}"),
            (9, "{0,0,0,0}"),
        ]),
    );
    for (index, (_, value)) in SETTINGS.iter().enumerate() {
        let position = (index + 1).to_string();
        data_row(out, &row(&[(0, "2"), (10, &position), (11, value)]));
    }
    message(out, b'C', b"SELECT 6\0");
}
