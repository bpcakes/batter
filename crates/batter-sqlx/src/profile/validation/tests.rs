//! The profile observation's text, without a server: parameters inlined as
//! literals the session cannot reinterpret, and every name qualified.
use super::*;

#[test]
fn inlined_observation_has_no_parameter_left() {
    let rendered = observation(
        &["public".to_owned(), "app's \\ \"schema\"".to_owned()],
        &["statement_timeout"],
        &[],
    );
    assert!(!rendered.contains('$'), "{rendered}");
    // Only hex digits reach the text: no quote or backslash of a declared name.
    assert!(rendered.contains(&format!(
        "pg_catalog.decode('{}', 'hex')",
        hex("app's \\ \"schema\"")
    )));
    assert!(!rendered.contains("app's"));
    assert!(
        rendered.contains("ARRAY[]::pg_catalog.text[]"),
        "{rendered}"
    );
}

#[test]
fn hex_matches_postgresql_lower_case_encoding() {
    assert_eq!(hex(""), "");
    assert_eq!(hex("off"), "6f6666");
    assert_eq!(hex("read committed"), "7265616420636f6d6d6974746564");
    assert_eq!(hex("NULL"), "4e554c4c");
    assert_eq!(hex("é"), "c3a9");
}

// Types and operators resolve through search_path, and types also through
// pg_temp, unless qualified; a body can create either before a reading.
#[test]
fn every_type_and_operator_is_qualified() {
    for unqualified in ["::text", "::interval", "::bigint", "::int8", " = ", " * "] {
        assert!(!OBSERVATION.contains(unqualified), "{unqualified}");
    }
}
