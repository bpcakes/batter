//! The profile observation's text, without a server: parameters inlined as
//! literals the session cannot reinterpret, every name qualified, and no
//! function the bound statement did not already call.
use super::*;
use std::collections::BTreeSet;

#[test]
fn inlined_observation_has_no_parameter_left() {
    let rendered = observation(
        &["public".to_owned(), "app's \\ \"schema\"".to_owned()],
        &["statement_timeout"],
        &["app.mode"],
    );
    assert!(!rendered.contains('$'), "{rendered}");
    assert!(
        rendered.contains(r#"ARRAY[E'public', E'app''s \\ "schema"']::pg_catalog.text[]"#),
        "quote and backslash doubled inside an escape string: {rendered}"
    );
    assert!(
        rendered.contains("unnest(ARRAY[E'app.mode']::pg_catalog.text[])"),
        "{rendered}"
    );
    let empty = observation(&[], &[], &[]);
    assert_eq!(
        empty.matches("ARRAY[]::pg_catalog.text[]").count(),
        3,
        "empty arrays stay typed: {empty}"
    );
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

// A declared name may spell a later placeholder: each array still lands in its
// own position, and no placeholder remains outside the literal that carries it.
#[test]
fn names_spelling_a_placeholder_stay_inside_their_literal() {
    let spelled = "$2::pg_catalog.text[]$3::pg_catalog.text[]";
    let rendered = observation(
        &[format!("s{spelled}")],
        &["statement_timeout"],
        &["app.mode"],
    );
    let arrays = [
        format!("ARRAY[E's{spelled}']::pg_catalog.text[]"),
        "ARRAY[E'statement_timeout']::pg_catalog.text[]".to_owned(),
        "ARRAY[E'app.mode']::pg_catalog.text[]".to_owned(),
    ];
    let mut previous = 0;
    for array in &arrays {
        assert_eq!(
            rendered.matches(array.as_str()).count(),
            1,
            "{array} in {rendered}"
        );
        let position = rendered.find(array.as_str()).expect("present");
        assert!(previous <= position, "{array} out of order in {rendered}");
        previous = position;
    }
    let outside = rendered.replacen(arrays[0].as_str(), "", 1);
    assert!(
        !outside.contains('$'),
        "a placeholder outside a literal: {outside}"
    );
}

#[test]
fn escape_strings_double_backslashes_and_quotes_only() {
    assert_eq!(literal(""), "E''", "empty");
    assert_eq!(literal("read committed"), "E'read committed'", "plain");
    assert_eq!(literal("it's"), "E'it''s'", "quote");
    assert_eq!(literal(r"a\b"), r"E'a\\b'", "backslash");
    assert_eq!(literal("NULL"), "E'NULL'", "a value, not SQL NULL");
}

// Types and operators resolve through search_path, and types also through
// pg_temp, unless qualified; a body can create either before a reading.
#[test]
fn every_type_and_operator_is_qualified() {
    let rendered = observation(&["public".to_owned()], &["lock_timeout"], &["row_security"]);
    for unqualified in ["::text", "::interval", "::bigint", "::int8", " = ", " * "] {
        assert!(
            !rendered.contains(unqualified),
            "{unqualified} in {rendered}"
        );
    }
}

// A role whose PUBLIC EXECUTE on a built-in function was revoked must keep
// working: the observation calls exactly the functions the bound statement it
// replaces called, and no other.
#[test]
fn the_observation_needs_no_new_function_grant() {
    let rendered = observation(&["public".to_owned()], &["lock_timeout"], &["row_security"]);
    let called: BTreeSet<&str> = rendered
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
    assert_eq!(called, base, "{rendered}");
}
