use super::{minimal_project, write_json};
use crate::schema::index::Postgres;
use crate::schema::inputs::{RefreshWorktree, Worktree};
use crate::schema::objects::{Column, parse_qualified_name, parse_routine_signature};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn parses_quoted_and_unquoted_postgres_identifiers_and_signatures() {
    assert_eq!(
        parse_qualified_name("\"user\".\"order\""),
        Some(("user".into(), "order".into())),
        "quoted reserved words"
    );
    assert_eq!(
        parse_qualified_name("\"a\"\"b\".\"c.d\""),
        Some(("a\"b".into(), "c.d".into())),
        "escaped quotes and dots inside quoted names"
    );
    assert_eq!(
        parse_routine_signature("public.f(\"odd, schema\".\"odd, type\",int8)"),
        Some((
            "public".into(),
            "f".into(),
            vec!["\"odd, schema\".\"odd, type\"", "int8"]
        )),
        "preserve commas inside quoted argument types"
    );
    assert_eq!(
        parse_routine_signature("public.zero()"),
        Some(("public".into(), "zero".into(), vec![])),
        "zero-argument signature"
    );
    assert_eq!(
        parse_qualified_name("public.BadCase"),
        None,
        "reject unquoted uppercase identifier"
    );
    let invalid_nn: Column = serde_json::from_value(json!({
        "name": "val",
        "type": "integer",
        "not_null": true,
        "not_null_valid": false
    }))
    .unwrap();
    assert_eq!(
        invalid_nn.to_string(),
        "val integer NOT NULL NOT VALID",
        "render unvalidated NOT NULL distinctly"
    );
}

#[test]
fn oversized_setup_output_drains_and_allows_exit_trap_cleanup() {
    let temp = minimal_project();
    let root = temp.path();
    fs::write(
        root.join("setup.sh"),
        "#!/bin/sh\ntrap 'printf cleaned > cleaned.txt' EXIT\n/bin/cat pg.json\n/bin/cat pg.json\n",
    )
    .unwrap();
    fs::set_permissions(root.join("setup.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let worktree = RefreshWorktree::read(root).unwrap();
    let error =
        Postgres::refresh_with_limit(worktree, std::iter::empty::<(OsString, OsString)>(), 128)
            .err()
            .expect("oversized stdout must fail");
    assert!(
        error.to_string().contains("schema setup output exceeds"),
        "report oversized setup output: {error:#}"
    );
    assert_eq!(
        fs::read_to_string(root.join("cleaned.txt")).unwrap(),
        "cleaned",
        "setup EXIT trap must run after oversized output"
    );
}

#[test]
fn oversized_serialized_index_fails_without_replacing_last_good_index() {
    let temp = minimal_project();
    let root = temp.path();
    let worktree = Worktree::read(root).unwrap();
    Postgres::refresh(
        RefreshWorktree::read(root).unwrap(),
        std::iter::empty::<(OsString, OsString)>(),
    )
    .unwrap();
    let pg_len = fs::metadata(root.join("pg.json")).unwrap().len();
    let index_len = fs::metadata(root.join("target/batter/schema.json"))
        .unwrap()
        .len();
    assert!(
        pg_len < index_len,
        "serialized index must be larger than raw pg.json"
    );
    let error = Postgres::refresh_with_limit(
        RefreshWorktree::read(root).unwrap(),
        std::iter::empty::<(OsString, OsString)>(),
        pg_len,
    )
    .err()
    .expect("serialized index over limit must fail");
    assert!(
        error.to_string().contains("schema index exceeds"),
        "report oversized serialized index: {error:#}"
    );
    Postgres::open(&worktree).expect("previous usable index must remain intact");
}

#[test]
fn rejects_mismatched_object_keys_identities_duplicate_triggers_and_duplicate_json_keys() {
    let temp = minimal_project();
    let root = temp.path();
    let original: Value = serde_json::from_slice(&fs::read(root.join("pg.json")).unwrap()).unwrap();

    let refresh = || {
        Postgres::refresh(
            RefreshWorktree::read(root).unwrap(),
            std::iter::empty::<(OsString, OsString)>(),
        )
    };
    let mut bad_table_name = original.clone();
    bad_table_name["tables"]["\"user\".\"order\""]["name"] = json!("other");
    write_json(&root.join("pg.json"), &bad_table_name);
    assert!(
        refresh()
            .err()
            .expect("mismatched table key must fail")
            .to_string()
            .contains("disagrees"),
        "reject table whose metadata disagrees with map key"
    );

    let mut bad_routine_identity = original.clone();
    bad_routine_identity["routines"]["\"user\".f(bigint)"]["identity"] = json!("\"user\".f(int4)");
    write_json(&root.join("pg.json"), &bad_routine_identity);
    assert!(
        refresh()
            .err()
            .expect("mismatched routine identity must fail")
            .to_string()
            .contains("disagrees"),
        "reject routine identity disagreeing with args"
    );

    let mut dup_identity = original.clone();
    dup_identity["routines"]["\"user\".f(int8)"] =
        dup_identity["routines"]["\"user\".f(bigint)"].clone();
    write_json(&root.join("pg.json"), &dup_identity);
    assert!(
        refresh()
            .err()
            .expect("duplicate routine identity must fail")
            .to_string()
            .contains("duplicate routine identity"),
        "reject duplicate routine identities"
    );

    let mut dup_trigger = original.clone();
    dup_trigger["tables"]["\"user\".\"order\""]["triggers"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "audit", "definition": "CREATE TRIGGER audit", "enabled": "O" }));
    write_json(&root.join("pg.json"), &dup_trigger);
    assert!(
        refresh()
            .err()
            .expect("duplicate trigger must fail")
            .to_string()
            .contains("duplicate trigger"),
        "reject duplicate trigger names on one table"
    );

    let mut bad_nullability = original;
    bad_nullability["tables"]["\"user\".\"order\""]["columns"][0]["not_null"] = json!(false);
    bad_nullability["tables"]["\"user\".\"order\""]["columns"][0]["not_null_valid"] = json!(false);
    write_json(&root.join("pg.json"), &bad_nullability);
    assert!(
        refresh()
            .err()
            .expect("invalid column nullability must fail")
            .to_string()
            .contains("invalid nullability"),
        "reject not_null=false with not_null_valid=false"
    );

    let dup_pg = r#"{"postgres_major":18,"ledgers":{"public._sqlx_migrations":[],"public._sqlx_migrations":[]},"tables":{},"routines":{}}"#;
    fs::write(root.join("pg.json"), dup_pg).unwrap();
    assert!(
        refresh().is_err(),
        "reject duplicate JSON keys in setup output"
    );
}
