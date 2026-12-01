//! The profile observation's text, without a server: every inlined value a
//! dollar-quoted literal with a delimiter of its own, every name qualified,
//! the profile part gated on continuity, and no function the bound statement
//! did not already call.
use super::render::{Literals, OBSERVATION, PLACEHOLDERS, observation_with};
use super::*;
use std::collections::BTreeSet;

const IN_TRANSACTION: ProfileGate<'static> = ProfileGate::Continuity("4711");

// Values a declared name may hold: quotes, backslashes, dollar signs, the
// spelling of a placeholder or of a delimiter with another random part, and
// non-ASCII text beside punctuation.
fn adversarial() -> Vec<String> {
    [
        "public",
        "it's \\ \"schema\"",
        "a$",
        "$x$",
        "$$",
        "$t_1$",
        "E'x'",
        "$2::pg_catalog.text[]$3::pg_catalog.text[]",
        "世\\name'",
    ]
    .map(str::to_owned)
    .to_vec()
}

// Render with a fresh random part, and return that part beside the text.
fn rendered(
    gate: ProfileGate<'_>,
    schemas: &[String],
    timeouts: &[&str],
    settings: &[&str],
) -> (String, String) {
    let literals = Literals::fresh();
    let random = literals.random().to_owned();
    let text = observation_with(literals, gate, schemas, timeouts, settings)
        .expect("no declared value holds the random part");
    (text, random)
}

// Every delimiter occurrence of the statement, in text order, with the
// position where it starts.
fn delimiters(text: &str, random: &str) -> Vec<(usize, String)> {
    let prefix = format!("$t{random}_");
    text.match_indices(prefix.as_str())
        .map(|(start, _)| {
            let digits: String = text[start + prefix.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            let end = start + prefix.len() + digits.len();
            assert_eq!(
                text.get(end..=end),
                Some("$"),
                "a delimiter ends in $: {text}"
            );
            (start, format!("{prefix}{digits}$"))
        })
        .collect()
}

// The literals in text order, as (delimiter, value). Each delimiter occurs
// exactly twice, opening and then closing its own literal, and no two
// literals share one.
fn literals_of(text: &str, random: &str) -> Vec<(String, String)> {
    let found = delimiters(text, random);
    assert_eq!(found.len() % 2, 0, "every delimiter is paired: {text}");
    let mut seen = BTreeSet::new();
    found
        .chunks(2)
        .map(|pair| {
            let [(open, delimiter), (close, closing)] = pair else {
                unreachable!("chunks of two")
            };
            assert_eq!(
                delimiter, closing,
                "a literal closes with its own delimiter"
            );
            assert!(seen.insert(delimiter.clone()), "{delimiter} opens twice");
            let value = text[open + delimiter.len()..*close].to_owned();
            (delimiter.clone(), value)
        })
        .collect()
}

// The statement with every literal removed.
fn outside(text: &str, random: &str) -> String {
    let mut rest = text.to_owned();
    for (delimiter, value) in literals_of(text, random) {
        rest = rest.replacen(&format!("{delimiter}{value}{delimiter}"), "", 1);
    }
    rest
}

#[test]
fn every_literal_has_a_delimiter_of_its_own() {
    let schemas = adversarial();
    for gate in [IN_TRANSACTION, ProfileGate::Unconditional] {
        let (text, random) = rendered(gate, &schemas, &["statement_timeout"], &["app.mode"]);
        let gate_values: &[&str] = match gate {
            ProfileGate::Continuity(_) => &["4711", "read committed", "off"],
            ProfileGate::Unconditional => &[],
        };
        let expected: Vec<&str> = gate_values
            .iter()
            .copied()
            .chain(schemas.iter().map(String::as_str))
            .chain(["statement_timeout", "app.mode"])
            .collect();
        let literals = literals_of(&text, &random);
        let values: Vec<&str> = literals.iter().map(|(_, value)| value.as_str()).collect();
        assert_eq!(values, expected, "values in order, written raw: {text}");
        for (delimiter, _) in &literals {
            assert_eq!(text.matches(delimiter.as_str()).count(), 2, "{delimiter}");
        }
        // No placeholder and no stray dollar sign outside a literal.
        let outside = outside(&text, &random);
        assert!(!outside.contains('$'), "{outside}");
    }
}

// Where a value holding the random part would be inlined.
#[derive(Clone, Copy, Debug)]
enum Position {
    Xid,
    Schema,
    Timeout,
    Setting,
}

#[test]
fn a_value_holding_the_random_part_is_refused() {
    let shapes: [fn(&str) -> String; 3] = [
        |random| format!("x{random}"),
        |random| format!("$t{random}_1$"),
        |random| format!("ends in $t{random}_9"),
    ];
    for position in [
        Position::Xid,
        Position::Schema,
        Position::Timeout,
        Position::Setting,
    ] {
        for shape in shapes {
            let literals = Literals::fresh();
            let held = shape(literals.random());
            let (gate, schemas, timeouts, settings) = match position {
                Position::Xid => (
                    ProfileGate::Continuity(held.as_str()),
                    vec!["public".to_owned()],
                    "lock_timeout",
                    "app.mode",
                ),
                Position::Schema => (
                    IN_TRANSACTION,
                    vec![held.clone()],
                    "lock_timeout",
                    "app.mode",
                ),
                Position::Timeout => (
                    IN_TRANSACTION,
                    vec!["public".to_owned()],
                    held.as_str(),
                    "app.mode",
                ),
                Position::Setting => (
                    IN_TRANSACTION,
                    vec!["public".to_owned()],
                    "lock_timeout",
                    held.as_str(),
                ),
            };
            assert!(
                observation_with(literals, gate, &schemas, &[timeouts], &[settings]).is_err(),
                "{position:?}: {held}"
            );
        }
    }
}

#[test]
fn values_are_written_raw_between_their_delimiters() {
    let mut literals = Literals::fresh();
    let random = literals.random().to_owned();
    for (index, value) in adversarial().iter().enumerate() {
        let delimiter = format!("$t{random}_{}$", index + 1);
        assert_eq!(
            literals.quote(value).expect("no random part"),
            format!("{delimiter}{value}{delimiter}")
        );
    }
    assert_eq!(
        literals.quote("").expect("no random part"),
        format!("$t{random}_10$$t{random}_10$"),
        "empty"
    );
}

#[test]
fn empty_declarations_stay_typed_arrays() {
    let (empty, _) = rendered(ProfileGate::Unconditional, &[], &[], &[]);
    assert_eq!(
        empty.matches("ARRAY[]::pg_catalog.text[]").count(),
        3,
        "{empty}"
    );
    assert!(!empty.contains('$'), "{empty}");
}

// Inside a transaction the profile part is evaluated only when the continuity
// row shows the expected XID, read committed and read write; elsewhere always.
#[test]
fn the_gate_opens_on_continuity_or_unconditionally() {
    let (gated, random) = rendered(IN_TRANSACTION, &["public".to_owned()], &[], &[]);
    let quoted =
        |index: usize, value: &str| format!("$t{random}_{index}${value}$t{random}_{index}$");
    for comparison in [
        format!(
            "{}::pg_catalog.name OPERATOR(pg_catalog.=) continuity.xid",
            quoted(1, "4711")
        ),
        format!(
            "{}::pg_catalog.name OPERATOR(pg_catalog.=) continuity.isolation",
            quoted(2, "read committed")
        ),
        format!(
            "{}::pg_catalog.name OPERATOR(pg_catalog.=) continuity.read_only",
            quoted(3, "off")
        ),
    ] {
        assert!(gated.contains(&comparison), "{comparison} in {gated}");
    }
    assert!(
        gated.contains(&format!("SELECT ({}", quoted(1, "4711"))),
        "the gate is the expression: {gated}"
    );
    let (open, _) = rendered(ProfileGate::Unconditional, &["public".to_owned()], &[], &[]);
    assert!(
        open.contains("SELECT true AS open FROM continuity"),
        "{open}"
    );
    // Every profile branch is filtered by the gate; the continuity row is not.
    assert_eq!(gated.matches("WHERE gate.open").count(), 2, "{gated}");
}

// Rendering finds each placeholder after the previous one, so the template
// must hold each exactly once, in order.
#[test]
fn the_template_holds_each_placeholder_once_in_order() {
    let mut previous = 0;
    for placeholder in PLACEHOLDERS {
        assert_eq!(OBSERVATION.matches(placeholder).count(), 1, "{placeholder}");
        let position = OBSERVATION.find(placeholder).expect("present");
        assert!(previous <= position, "{placeholder} out of order");
        previous = position;
    }
}

// Types and operators resolve through search_path, and types also through
// pg_temp, unless qualified; a body can create either before a reading.
#[test]
fn every_type_and_operator_is_qualified() {
    for gate in [IN_TRANSACTION, ProfileGate::Unconditional] {
        let (text, random) = rendered(
            gate,
            &["public".to_owned()],
            &["lock_timeout"],
            &["row_security"],
        );
        let outside = outside(&text, &random);
        for unqualified in [
            "::text",
            "::interval",
            "::bigint",
            "::int8",
            "::name",
            "::bool",
            " = ",
            " * ",
        ] {
            assert!(!outside.contains(unqualified), "{unqualified} in {outside}");
        }
    }
}

// A role whose PUBLIC EXECUTE on a built-in function was revoked must keep
// working: the observation calls exactly the functions the bound statement it
// replaces called, and no other; the gate's equality is the name-to-text
// operator the schema lookup already uses.
#[test]
fn the_observation_needs_no_new_function_grant() {
    let (text, random) = rendered(
        IN_TRANSACTION,
        &["public".to_owned()],
        &["lock_timeout"],
        &["row_security"],
    );
    let outside = outside(&text, &random);
    let called: BTreeSet<&str> = outside
        .split("pg_catalog.")
        .skip(1)
        .filter_map(|tail| {
            let name = tail
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .next()?;
            tail[name.len()..].starts_with('(').then_some(name)
        })
        .collect();
    let base: BTreeSet<&str> = [
        "current_setting",
        "has_schema_privilege",
        "pg_current_xact_id_if_assigned",
        "pg_has_role",
        "unnest",
    ]
    .into();
    assert_eq!(called, base, "{outside}");
    // Every equality is the name-to-text operator: a `name` on its left.
    let equalities = outside.matches("OPERATOR(pg_catalog.=)").count();
    let name_left = outside
        .matches("::pg_catalog.name OPERATOR(pg_catalog.=)")
        .count()
        + outside.matches("n.nspname OPERATOR(pg_catalog.=)").count();
    assert_eq!(equalities, name_left, "{outside}");
}
