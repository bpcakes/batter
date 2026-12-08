"""External consumer controls for checked scalar and execute decision queries.

Exercise facade and file paths, eager JSONB binding, PostgreSQL wire types,
metadata-only rebuilds, and compile-time rejection of API misuse.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path


DECIDE_SQL = 'SELECT app.decide_handoff($1, $2) AS "allowed!"'
DECIDE_FILE_SQL = 'SELECT app.decide_handoff_file($1, $2) AS "allowed!"'
DECIDE_3ARG_SQL = 'SELECT app.decide_handoff($1, $2, $3) AS "allowed!"'
NULLABLE_EXPR_SQL = "SELECT app.handoff_note($1) AS note"
TABLE_LABEL_SQL = "SELECT label FROM app.handoffs WHERE id = $1"
TABLE_NOTE_SQL = "SELECT note FROM app.handoffs WHERE id = $1"
TEXT_AND_BYTES_SQL = 'SELECT char_length($1::text) + octet_length($2::bytea) AS "n!"'
CLAIM_SQL = "SELECT app.claim_handoff($1)"
CLAIM_FILE_SQL = "SELECT app.claim_handoff_file($1)"
NO_COLUMNS_SQL = "DO $$ BEGIN NULL; END $$"
TEXT_EXECUTE_SQL = "SELECT app.record_handoff($1)"
LEGACY_JSON_SQL = 'SELECT json_typeof($1::json) AS "kind!"'
JSON_FIRST_SQL = 'SELECT jsonb_typeof($1) = $2 AS "matched!"'
ARRAY_SQL = 'SELECT cardinality($1::bigint[]) + cardinality($2::text[]) + cardinality($3::bytea[]) + cardinality($4::jsonb[]) AS "n!"'
VECTOR_SQL = 'SELECT cardinality($1::bigint[]) + octet_length($2::bytea) AS "n!"'
BORROWED_VECTOR_SQL = 'SELECT $2::text = ANY($1::text[]) AS "matched!: SliceParameter"'
ACCOUNT_SQL = 'SELECT $1::bigint AS "value!: crate::sqlx::AccountId"'
NUMERIC_SQL = 'SELECT $1::smallint + $2::integer + $3::bigint + $4::real + $5::double precision AS "n!"'
MANY_BINDS_COUNT = 130
MANY_BINDS_SQL = (
    "SELECT ("
    + " + ".join(f"${i}::bigint" for i in range(1, MANY_BINDS_COUNT + 1))
    + ') AS "total!"'
)


def query_entry(sql: str, parameters: list[str], columns: list[dict], nullable: list[bool | None]) -> tuple[str, dict]:
    digest = hashlib.sha256(sql.encode("utf-8")).hexdigest()
    return f"query-{digest}.json", {
        "db_name": "PostgreSQL",
        "query": sql,
        "describe": {
            "columns": columns,
            "parameters": {"Left": parameters},
            "nullable": nullable,
        },
        "hash": digest,
    }


def col(ordinal: int, name: str, type_info: str) -> dict:
    return {"ordinal": ordinal, "name": name, "type_info": type_info, "origin": "Expression"}


def table_col(ordinal: int, name: str, type_info: str, table: str, column: str) -> dict:
    return {
        "ordinal": ordinal,
        "name": name,
        "type_info": type_info,
        "origin": {"Table": {"table": table, "name": column}},
    }


def write_sqlx_cache(case: Path, entries: list[tuple[str, dict]]) -> None:
    sqlx_dir = case / ".sqlx"
    sqlx_dir.mkdir(exist_ok=True)
    expected = dict(entries)
    for path in sqlx_dir.glob("query-*.json"):
        if path.name not in expected:
            path.unlink()
    for filename, payload in expected.items():
        path = sqlx_dir / filename
        content = json.dumps(payload, indent=2) + "\n"
        if not path.exists() or path.read_text() != content:
            path.write_text(content)


def baseline_entries() -> list[tuple[str, dict]]:
    return [
        query_entry(DECIDE_SQL, ["Uuid", "Jsonb"], [col(0, "allowed!", "Bool")], [None]),
        query_entry(DECIDE_FILE_SQL, ["Uuid", "Jsonb"], [col(0, "allowed!", "Bool")], [None]),
        query_entry(NULLABLE_EXPR_SQL, ["Uuid"], [col(0, "note", "Text")], [None]),
        query_entry(TABLE_LABEL_SQL, ["Uuid"], [table_col(0, "label", "Text", "handoffs", "label")], [False]),
        query_entry(TABLE_NOTE_SQL, ["Uuid"], [table_col(0, "note", "Text", "handoffs", "note")], [True]),
        query_entry(TEXT_AND_BYTES_SQL, ["Text", "Bytea"], [col(0, "n!", "Int4")], [None]),
        query_entry(CLAIM_SQL, ["Uuid"], [col(0, "claim_handoff", "Void")], [None]),
        query_entry(CLAIM_FILE_SQL, ["Uuid"], [col(0, "claim_handoff_file", "Void")], [None]),
        query_entry(NO_COLUMNS_SQL, [], [], []),
        query_entry(TEXT_EXECUTE_SQL, ["Text"], [col(0, "record_handoff", "Void")], [None]),
        query_entry(LEGACY_JSON_SQL, ["Json"], [col(0, "kind!", "Text")], [None]),
        query_entry(JSON_FIRST_SQL, ["Jsonb", "Text"], [col(0, "matched!", "Bool")], [None]),
        query_entry(
            MANY_BINDS_SQL,
            ["Int8"] * MANY_BINDS_COUNT,
            [col(0, "total!", "Int8")],
            [None],
        ),
        query_entry(NUMERIC_SQL, ["Int2", "Int4", "Int8", "Float4", "Float8"], [col(0, "n!", "Float8")], [None]),
        query_entry(ARRAY_SQL, ["Int8Array", "TextArray", "ByteaArray", "JsonbArray"], [col(0, "n!", "Int4")], [None]),
        query_entry(VECTOR_SQL, ["Int8Array", "Bytea"], [col(0, "n!", "Int4")], [None]),
        query_entry(BORROWED_VECTOR_SQL, ["TextArray", "Text"], [col(0, "matched!: SliceParameter", "Bool")], [None]),
        query_entry(ACCOUNT_SQL, ["Int8"], [col(0, "value!: crate::sqlx::AccountId", "Int8")], [None]),
    ]


def positive_source() -> str:
    many_args = ", ".join(f"{i}_i64" for i in range(1, MANY_BINDS_COUNT + 1))
    return f'''use batter::sqlx::{{
    PgCheckedExecute, PgCheckedScalar, PgDecisionBindable, PgDecisionQuery,
    PgDecisionRead,
}};
use batter::sqlx;
use serde_json::Value;
use uuid::Uuid;

#[allow(dead_code)]
fn bind_tenant<D: PgDecisionBindable>(q: PgDecisionQuery<D>, tenant: Uuid) -> PgDecisionQuery<D> {{
    q.bind(tenant)
}}

#[allow(dead_code)]
async fn decide_scalar(
    read: PgDecisionRead<'_>,
    id: Uuid,
    ctx: &Value,
) -> Result<bool, batter::sqlx::PgDecisionError> {{
    let query: PgDecisionQuery<PgCheckedScalar<bool>> = sqlx::decision_query_scalar!(
        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,
        id,
        ctx,
    );
    read.fetch_one(query).await
}}

#[allow(dead_code)]
async fn decide_from_file(
    read: PgDecisionRead<'_>,
    id: Uuid,
    ctx: Value,
) -> Result<bool, batter::sqlx::PgDecisionError> {{
    let query: PgDecisionQuery<PgCheckedScalar<bool>> = sqlx::decision_query_scalar!(
        file = "./decide_handoff.sql",
        id,
        ctx,
    );
    read.fetch_one(query).await
}}

#[allow(dead_code)]
async fn decide_nullable_expr(
    read: PgDecisionRead<'_>,
    id: Uuid,
) -> Result<Option<Option<String>>, batter::sqlx::PgDecisionError> {{
    let query: PgDecisionQuery<PgCheckedScalar<Option<String>>> =
        sqlx::decision_query_scalar!("{NULLABLE_EXPR_SQL}", id);
    read.fetch_optional(query).await
}}

#[allow(dead_code)]
async fn decide_table_label(
    read: PgDecisionRead<'_>,
    id: Uuid,
) -> Result<String, batter::sqlx::PgDecisionError> {{
    let query: PgDecisionQuery<PgCheckedScalar<String>> =
        sqlx::decision_query_scalar!("{TABLE_LABEL_SQL}", id);
    read.fetch_one(query).await
}}

#[allow(dead_code)]
async fn decide_table_note(
    read: PgDecisionRead<'_>,
    id: Uuid,
) -> Result<Option<Option<String>>, batter::sqlx::PgDecisionError> {{
    let query: PgDecisionQuery<PgCheckedScalar<Option<String>>> =
        sqlx::decision_query_scalar!("{TABLE_NOTE_SQL}", id);
    read.fetch_optional(query).await
}}

#[allow(dead_code)]
async fn claim_void(
    read: PgDecisionRead<'_>,
    id: Uuid,
) -> Result<u64, batter::sqlx::PgDecisionError> {{
    let query: PgDecisionQuery<PgCheckedExecute> =
        sqlx::decision_query_execute!("SELECT app.claim_handoff($1)", id);
    Ok(read.execute(query).await?.rows_affected())
}}

#[allow(dead_code)]
async fn legacy_json_cast(
    read: PgDecisionRead<'_>,
    doc: &Value,
) -> Result<String, batter::sqlx::PgDecisionError> {{
    let query = sqlx::decision_query_scalar!(r#"SELECT json_typeof($1::json) AS "kind!""#, doc);
    read.fetch_one(query).await
}}

#[allow(dead_code)]
fn borrow_then_move_and_hygiene() -> PgDecisionQuery<PgCheckedScalar<bool>> {{
    #[allow(non_camel_case_types, dead_code)]
    struct w;
    #[allow(non_camel_case_types, dead_code)]
    struct w0;
    #[allow(non_upper_case_globals, dead_code)]
    const w1: () = ();
    let doc = serde_json::json!({{"ok": true}});
    let tag = String::from("object");
    let _ = sqlx::decision_query_scalar!(
        r#"SELECT jsonb_typeof($1) = $2 AS "matched!""#,
        &doc,
        tag.as_str(),
    );
    sqlx::decision_query_scalar!(
        r#"SELECT jsonb_typeof($1) = $2 AS "matched!""#,
        doc,
        tag,
    )
}}

#[allow(dead_code)]
fn many_binds_within_default_recursion_limit() -> PgDecisionQuery<PgCheckedScalar<i64>> {{
    sqlx::decision_query_scalar!(
        r#"{MANY_BINDS_SQL}"#,
        {many_args}
    )
}}

#[allow(dead_code)]
fn checked_arrays_and_file_forms(id: Uuid, doc: &Value) {{
    let _ = sqlx::decision_query_execute!(file = "./claim.sql", id);
    let integer = 3;
    let float = 1.5;
    let _ = sqlx::decision_query_scalar!(r#"{NUMERIC_SQL}"#, 1, Some(2), &integer, float, 2.5);

    let _ = sqlx::decision_query_scalar!(r#"{ARRAY_SQL}"#,
        vec![1], &["ready", "waiting"], [Some(&b"id"[..]), None], [Some(doc), None]);
    let _ = sqlx::decision_query_scalar!(r#"{ARRAY_SQL}"#,
        &[Some(1_i64), None][..], None::<Vec<Option<String>>>,
        vec![b"id".to_vec()], vec![serde_json::Value::Null]);
    let _ = sqlx::decision_query_scalar!(r#"{ARRAY_SQL}"#,
        &[] as &[i64], &[] as &[String], &[] as &[Vec<u8>], &[] as &[Value]);
}}

fn main() {{}}
'''


RUNTIME_TEST_SOURCE = '''use batter::operation::OperationOwner;
use batter::sqlx::{
    PgDecisionError, PgDecisionRead, PgSessionProfile, PgSessionTimeouts,
    decision_query_scalar, low_level,
};
use serde_json::Value;
use std::net::TcpListener;
use std::time::Duration;
use uuid::Uuid;

fn nested_arrays(depth: usize) -> Value {
    let mut value = Value::Null;
    for _ in 0..depth {
        value = Value::Array(vec![value]);
    }
    value
}

fn lazy_database(listener: &TcpListener) -> batter::sqlx::PgProfiledPool {
    let address = listener.local_addr().unwrap();
    let options = sqlx::postgres::PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .hostaddr(address.ip())
        .port(address.port())
        .username("login")
        .database("unused")
        .ssl_mode(sqlx::postgres::PgSslMode::Disable);
    let profile = PgSessionProfile::new(
        "login",
        "login",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .unwrap();
    low_level::connect_profiled_pool_lazy(
        options,
        profile,
        sqlx::postgres::PgPoolOptions::new()
            .min_connections(0)
            .acquire_timeout(Duration::from_millis(200)),
    )
    .unwrap()
}

#[tokio::test]
async fn checked_macro_enforces_jsonb_depth_boundary_with_sqlx_json_enabled() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let database = lazy_database(&listener);
    let owner = OperationOwner::new(Duration::from_secs(5)).unwrap();

    let over_query = decision_query_scalar!(
        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,
        Uuid::nil(),
        nested_arrays(128),
    );
    let over_err = PgDecisionRead::within(
        &database,
        owner.context(),
        Duration::from_secs(1),
        "checked.jsonb_depth_128",
    )
    .unwrap()
    .fetch_one(over_query)
    .await
    .unwrap_err();
    let PgDecisionError::Arguments(failure) = over_err else {
        panic!("expected Arguments for depth 128, got {over_err:?}");
    };
    let sqlx::Error::Encode(cause) = failure.native() else {
        panic!("expected Encode cause, got {:?}", failure.native());
    };
    assert!(
        cause.to_string().contains("maximum nesting depth of 127"),
        "unexpected encode cause: {cause}"
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "depth 128 must fail before opening a socket"
    );

    let ok_query = decision_query_scalar!(
        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,
        Uuid::nil(),
        nested_arrays(127),
    );
    let ok_err = PgDecisionRead::within(
        &database,
        owner.context(),
        Duration::from_secs(1),
        "checked.jsonb_depth_127",
    )
    .unwrap()
    .fetch_one(ok_query)
    .await
    .unwrap_err();
    assert!(
        matches!(ok_err, PgDecisionError::Acquisition(_)),
        "depth 127 must pass encoding and fail only at acquisition, got {ok_err:?}"
    );
    drop(listener.accept().expect("depth 127 reaches the listener"));
}

#[test]
fn checked_macro_dismantles_owned_deep_json_before_later_question_mark_exit() {
    let handle = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let deep = nested_arrays(100_000);
            let fail = || -> Result<&'static str, &'static str> { Err("later arg failed") };
            let outcome: Result<_, &'static str> = (|| {
                let query = decision_query_scalar!(
                    r#"SELECT jsonb_typeof($1) = $2 AS "matched!""#,
                    deep,
                    fail()?,
                );
                Ok(query)
            })();
            assert_eq!(outcome.unwrap_err(), "later arg failed");
        })
        .expect("spawn 256 KiB stack thread");
    handle.join().expect("early exit must not stack-overflow owned JSON drop");
}
'''


def run_checked_decision_query_case(
    facade,
    cargo: list[str],
    host: str,
    root_lock: bytes,
    known: set[tuple[str, str, str | None]],
    parent: Path,
    target: Path,
) -> None:
    """Verify compile-time-checked decision queries and routine-drift rejection."""
    selected = ("sqlx",)
    case = parent / "checked-decision-query"
    (case / "src").mkdir(parents=True)
    (case / "tests").mkdir()
    (case / "decide_handoff.sql").write_text(DECIDE_FILE_SQL)
    (case / "claim.sql").write_text(CLAIM_FILE_SQL)
    (case / "sqlx.toml").write_text("")
    (case / "build.rs").write_text('''fn main() {
    println!("cargo::rerun-if-changed=.sqlx");
    println!("cargo::rerun-if-changed=sqlx.toml");
}
''')
    # The fixture owns one package-local cache and recompiles against its edits.
    cargo = [
        "env", "-u", "SQLX_OFFLINE_DIR", "RUSTC_WRAPPER=", "RUSTC_WORKSPACE_WRAPPER=",
        # Pin the cfg(debug_assertions) branches used by the integration target.
        "CARGO_PROFILE_DEV_DEBUG_ASSERTIONS=true", "CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=false",
        *cargo,
    ]
    dependencies = [
        facade.facade_dependency(selected),
        'serde_json = "1"',
        'tokio = { version = "1.53.1", features = ["macros", "rt", "time"] }',
        'uuid = "1"',
        'sqlx = { version = "0.9.1", default-features = false, features = ["runtime-tokio", "postgres", "macros", "json", "uuid", "sqlx-toml"] }',
    ]
    (case / "Cargo.toml").write_text(
        facade.manifest("facade-checked-decision-consumer", dependencies, selected)
        + "\n[features]\nreporting = []\n"
    )
    (case / "Cargo.lock").write_bytes(root_lock)
    src = positive_source()
    (case / "src/main.rs").write_text(src)
    (case / "tests/checked_jsonb_runtime.rs").write_text(RUNTIME_TEST_SOURCE)
    write_sqlx_cache(case, baseline_entries())

    drift = facade.source_tuples(facade.run_metadata(cargo, host, case)) - known
    if drift:
        raise RuntimeError(f"checked-decision-query dependency drift: {sorted(drift)}")
    facade.execute(cargo + ["check", "--locked", "--offline", "--target-dir", str(target)], case)
    runtime_out = facade.execute(
        cargo
        + [
            "test",
            "--locked",
            "--offline",
            "--test",
            "checked_jsonb_runtime",
            "--target-dir",
            str(target),
        ],
        case,
        timeout=600,
    )
    if "test result: ok. 2 passed; 0 failed; 0 ignored;" not in runtime_out:
        raise RuntimeError("checked decision query runtime jsonb tests did not pass")

    base = baseline_entries()
    others = [entry for entry in base if entry[1]["query"] != DECIDE_SQL]
    # Offline routine-drift, cache-miss, and bind-count controls (consumer source unchanged).
    metadata_drifts = [
        (
            "offline-cache-miss",
            [
                query_entry(DECIDE_3ARG_SQL, ["Uuid", "Jsonb", "Text"], [col(0, "allowed!", "Bool")], [None]),
                *others,
            ],
            ("no cached data for this query",),
        ),
        (
            "bind-count-mismatch",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Jsonb", "Text"], [col(0, "allowed!", "Bool")], [None]),
                *others,
            ],
            ("expected 3 parameters, got 2",),
        ),
        (
            "routine-changed-param-type",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Int8"], [col(0, "allowed!", "Bool")], [None]),
                *others,
            ],
            ("error[E0308]", "i64"),
        ),
        (
            "routine-changed-return-type",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Jsonb"], [col(0, "allowed!", "Text")], [None]),
                *others,
            ],
            ("error[E0308]", "String"),
        ),
        (
            "narrowed-numeric-return-type",
            [
                *(entry for entry in base if entry[1]["query"] != MANY_BINDS_SQL),
                query_entry(MANY_BINDS_SQL, ["Int8"] * MANY_BINDS_COUNT, [col(0, "total!", "Int4")], [None]),
            ],
            ("error[E0308]", "i32", "i64"),
        ),
        (
            "routine-void-changed-to-returning-row",
            [
                *(entry for entry in base if entry[1]["query"] != CLAIM_SQL),
                query_entry(CLAIM_SQL, ["Uuid"], [col(0, "claim_handoff", "Bool")], [None]),
            ],
            ("error[E0308]", "Query"),
        ),
        (
            "file-scalar-cache-miss",
            [entry for entry in base if entry[1]["query"] != DECIDE_FILE_SQL],
            ("no cached data for this query",),
        ),
        (
            "file-scalar-param-drift",
            [
                *(entry for entry in base if entry[1]["query"] != DECIDE_FILE_SQL),
                query_entry(DECIDE_FILE_SQL, ["Uuid", "Int8"], [col(0, "allowed!", "Bool")], [None]),
            ],
            ("error[E0308]", "i64"),
        ),
        (
            "file-scalar-return-drift",
            [
                *(entry for entry in base if entry[1]["query"] != DECIDE_FILE_SQL),
                query_entry(DECIDE_FILE_SQL, ["Uuid", "Jsonb"], [col(0, "allowed!", "Text")], [None]),
            ],
            ("error[E0308]", "String"),
        ),
        (
            "file-execute-returning-row",
            [
                *(entry for entry in base if entry[1]["query"] != CLAIM_FILE_SQL),
                query_entry(CLAIM_FILE_SQL, ["Uuid"], [col(0, "claim_handoff_file", "Bool")], [None]),
            ],
            ("error[E0308]", "Query"),
        ),
        (
            "table-column-dropped-not-null",
            [
                *(entry for entry in base if entry[1]["query"] != TABLE_LABEL_SQL),
                query_entry(
                    TABLE_LABEL_SQL,
                    ["Uuid"],
                    [table_col(0, "label", "Text", "handoffs", "label")],
                    [True],
                ),
            ],
            ("error[E0308]", "Option<String>", "String"),
        ),
        (
            "table-column-set-not-null",
            [
                *(entry for entry in base if entry[1]["query"] != TABLE_NOTE_SQL),
                query_entry(
                    TABLE_NOTE_SQL,
                    ["Uuid"],
                    [table_col(0, "note", "Text", "handoffs", "note")],
                    [False],
                ),
            ],
            ("error[E0308]", "Option<String>", "String"),
        ),
    ]
    for label, entries, expected in metadata_drifts:
        write_sqlx_cache(case, entries)
        assert_check_fails(facade, cargo, case, target, label, expected)
        # Start each control from a successful warm build with identical Rust source.
        write_sqlx_cache(case, base)
        facade.execute(cargo + ["check", "--locked", "--offline", "--target-dir", str(target)], case)

    check_text_overrides(facade, cargo, case, target)
    check_owned_scalar_overrides(facade, cargo, case, target)
    check_vector_overrides(facade, cargo, case, target)
    check_borrowed_slice_overrides(facade, cargo, case, target)
    check_query_targets(facade, cargo, case, target)
    check_query_args_collision(facade, cargo, case, target)
    check_decision_capabilities(facade, cargo, case, target)

    api_negatives = [
        (
            "checked-row-constructor-deferred",
            'use batter::sqlx::decision_query_as;\nfn main() {}\n',
            ("error[E0432]", "decision_query_as"),
        ),
        (
            "wrong-numeric-width",
            'use batter::sqlx;\n'
            f'fn main() {{ let fixed = 3_i32; let _ = sqlx::decision_query_scalar!(r#"{NUMERIC_SQL}"#, '
            '1, 2, fixed, 4.0, 5.0); }\n',
            ("error[E0308]", "i64", "i32"),
        ),
        (
            "wrong-array-element-type",
            'use batter::sqlx;\n'
            f'fn main() {{ let _ = sqlx::decision_query_scalar!(r#"{ARRAY_SQL}"#, '
            'vec![Some(1_i32)], ["ok"], [*b"id"], [serde_json::Value::Null]); }\n',
            ("error[E0277]", "i32", "i64"),
        ),
        (
            "json-wrapper-rejected",
            'use batter::sqlx::decision_query_scalar;\n'
            'fn main() {\n'
            '    let _ = decision_query_scalar!(\n'
            '        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,\n'
            '        uuid::Uuid::nil(),\n'
            '        sqlx::types::Json(serde_json::json!({"ok": true})),\n'
            '    );\n'
            '}\n',
            ("error[E0277]", "PgDecisionBind"),
        ),
        (
            "checked-extra-bind-rejected",
            'use batter::sqlx::decision_query_scalar;\n'
            'fn main() {\n'
            '    let ctx = serde_json::json!({"ok": true});\n'
            '    let _ = decision_query_scalar!(\n'
            '        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,\n'
            '        uuid::Uuid::nil(),\n'
            '        &ctx,\n'
            '    ).bind(1_i64);\n'
            '}\n',
            ("error[E0599]", "bind"),
        ),
        (
            "checked-bindable-bound-rejected",
            'use batter::sqlx::{PgDecisionBindable, PgDecisionQuery, decision_query_scalar};\n'
            'fn helper<D: PgDecisionBindable>(q: PgDecisionQuery<D>) -> PgDecisionQuery<D> { q.bind(1_i64) }\n'
            'fn main() {\n'
            '    let ctx = serde_json::json!({"ok": true});\n'
            '    let q = decision_query_scalar!(\n'
            '        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,\n'
            '        uuid::Uuid::nil(),\n'
            '        &ctx,\n'
            '    );\n'
            '    let _ = helper(q);\n'
            '}\n',
            ("error[E0277]", "PgDecisionBindable"),
        ),
        (
            "raw-sqlx-macro-still-rejected",
            'async fn raw(read: batter::sqlx::PgDecisionRead<\'_>, id: uuid::Uuid, ctx: &serde_json::Value) {\n'
            '    let _ = read.fetch_one(sqlx::query_scalar!(\n'
            '        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,\n'
            '        id,\n'
            '        ctx,\n'
            '    )).await;\n'
            '}\n'
            'fn main() {}\n',
            ("error[E0308]", "PgDecisionQuery"),
        ),
    ]
    for label, source, expected in api_negatives:
        (case / "src/main.rs").write_text(source)
        assert_check_fails(facade, cargo, case, target, label, expected)


def check_decision_capabilities(facade, cargo: list[str], case: Path, target: Path) -> None:
    execute = f'sqlx::decision_query_execute!("{NO_COLUMNS_SQL}")'
    scalar = f'sqlx::decision_query_scalar!(r#"{LEGACY_JSON_SQL}"#, serde_json::Value::Null)'
    cases = [
        ("fetch-execute", f"read.fetch_one({execute}).await", ("E0277", "PgDecisionDecode")),
        ("execute-scalar", f"read.execute({scalar}).await", ("E0277", "PgDecisionExecute")),
        ("bind-execute", f"{execute}.bind(1_i64)", ("E0599", "PgDecisionBindable")),
        ("scalar-without-columns", f'sqlx::decision_query_scalar!("{NO_COLUMNS_SQL}")', ("E0308", "QueryScalar")),
        ("execute-runtime-scalar", 'read.execute(sqlx::PgDecisionQuery::scalar::<i64>("SELECT 1")).await',
         ("E0277", "PgDecisionExecute")),
        ("execute-native", 'read.execute(::sqlx::query("SELECT 1")).await', ("E0308", "PgDecisionQuery")),
        ("take-arguments", '::sqlx::Execute::take_arguments(&mut sqlx::PgDecisionQuery::new("SELECT 1"))',
         ("E0277", "Execute")),
    ]
    for label, expr, diagnostic in cases:
        (case / "src/main.rs").write_text(f'''use batter::sqlx;
async fn example(read: sqlx::PgDecisionRead<'_>) {{ let _ = {expr}; }}
fn main() {{}}
''')
        assert_check_fails(facade, cargo, case, target, label, diagnostic)

    for marker, items in [("PgDecisionBindable", ""), ("PgDecisionDecode", "type Output = ();"),
                          ("PgDecisionExecute", "")]:
        (case / "src/main.rs").write_text(
            f"struct Forged;\nimpl batter::sqlx::{marker} for Forged {{ {items} }}\nfn main() {{}}\n"
        )
        assert_check_fails(facade, cargo, case, target, f"sealed-{marker}", ("E0277", "Forged"))


def check_text_overrides(facade, cargo: list[str], case: Path, target: Path) -> None:
    (case / "src/main.rs").write_text(f'''use batter::sqlx;
fn main() {{
    let text = String::from("ready");
    let _ = sqlx::decision_query_execute!("{TEXT_EXECUTE_SQL}", &text);
    let _ = sqlx::decision_query_scalar!(r#"{JSON_FIRST_SQL}"#, serde_json::Value::Null, Some(text.clone()));
    let _ = sqlx::decision_query_execute!("{TEXT_EXECUTE_SQL}", text);
}}
''')
    check = cargo + ["check", "--locked", "--offline", "--target-dir", str(target)]
    facade.execute(check, case)
    config = case / "sqlx.toml"
    config.write_text('[macros.type-overrides]\nTEXT = "String"\n')
    facade.execute(check, case)
    # A config-only change must cause macro expansion even with identical Rust source.
    config.write_text('[macros.type-overrides]\nTEXT = "bool"\n')
    assert_check_fails(facade, cargo, case, target, "edit-sqlx-toml", ("error[E0308]", "bool", "String"))
    config.write_text("")
    facade.execute(check, case)


def check_owned_scalar_overrides(facade, cargo: list[str], case: Path, target: Path) -> None:
    check = cargo + ["check", "--locked", "--offline", "--target-dir", str(target)]
    config = case / "sqlx.toml"
    main = case / "src/main.rs"

    main.write_text(f'''use batter::sqlx;
use std::borrow::Cow;
use std::sync::Arc;
fn main() {{
    let boxed_text: Box<str> = "ready".into();
    let arc_text: Arc<str> = "ready".into();
    let boxed_bytes: Box<[u8]> = b"ok".as_slice().into();
    let arc_bytes: Arc<[u8]> = b"ok".as_slice().into();
    let local_text = String::from("ready");
    let local_bytes = vec![1_u8, 2];
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, &boxed_text, &boxed_bytes);
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, Some(boxed_text), Some(boxed_bytes));
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, &arc_text, &arc_bytes);
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, Some(arc_text), Some(arc_bytes));
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, Cow::Borrowed(local_text.as_str()), Cow::Borrowed(local_bytes.as_slice()));
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, local_text, local_bytes);
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, "ok", [1_u8, 2]);
}}
''')
    config.write_text("")
    facade.execute(check, case)

    box_source = f'''use batter::sqlx;
fn main() {{
    let text: Box<str> = "ready".into();
    let bytes: Box<[u8]> = b"ok".as_slice().into();
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, &text, &bytes);
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, Some(text.clone()), Some(bytes.clone()));
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, text, bytes);
}}
'''
    main.write_text(box_source)
    config.write_text('[macros.type-overrides]\nTEXT = "Box<str>"\nBYTEA = "Box<[u8]>"\n')
    facade.execute(check, case)
    main.write_text(f'''use batter::sqlx;
fn main() {{
    let bytes: Box<[u8]> = b"ok".as_slice().into();
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, "ready", bytes);
}}
''')
    assert_check_fails(facade, cargo, case, target, "box-str-rejects-borrowed", ("error[E0308]", "Box<str>"))
    main.write_text(f'''use batter::sqlx;
fn main() {{
    let text: Box<str> = "ready".into();
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, text, &b"ok"[..]);
}}
''')
    assert_check_fails(facade, cargo, case, target, "box-bytes-rejects-borrowed", ("error[E0308]", "Box<[u8]>"))

    main.write_text(f'''use batter::sqlx;
use std::sync::Arc;
fn main() {{
    let text: Arc<str> = "ready".into();
    let bytes: Arc<[u8]> = b"ok".as_slice().into();
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, &text, &bytes);
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, Some(Arc::clone(&text)), Some(Arc::clone(&bytes)));
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, text, bytes);
}}
''')
    config.write_text('[macros.type-overrides]\nTEXT = "std::sync::Arc<str>"\nBYTEA = "std::sync::Arc<[u8]>"\n')
    facade.execute(check, case)
    main.write_text(box_source)
    assert_check_fails(facade, cargo, case, target, "arc-override-rejects-box", ("error[E0308]", "Arc<str>"))

    main.write_text(f'''use batter::sqlx;
use std::borrow::Cow;
fn main() {{
    let local_text = String::from("ready");
    let local_bytes = vec![1_u8, 2];
    let text = Cow::Borrowed(local_text.as_str());
    let bytes = Cow::Borrowed(local_bytes.as_slice());
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, &text, &bytes);
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, Some(text), Some(bytes));
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, Cow::Owned(local_text), Cow::Owned(local_bytes));
}}
''')
    config.write_text('[macros.type-overrides]\nTEXT = "std::borrow::Cow<\'_, str>"\nBYTEA = "std::borrow::Cow<\'_, [u8]>"\n')
    facade.execute(check, case)
    main.write_text(f'''use batter::sqlx;
fn main() {{
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, "ready", &b"ok"[..]);
}}
''')
    assert_check_fails(facade, cargo, case, target, "cow-override-rejects-borrowed", ("error[E0308]", "Cow"))

    main.write_text(f'''use batter::sqlx;
fn main() {{
    let fixed = [1_u8, 2];
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, "ready", &fixed);
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, "ready", Some([1, 2]));
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, "ready", fixed);
}}
''')
    config.write_text('[macros.type-overrides]\nBYTEA = "[u8; 2]"\n')
    facade.execute(check, case)
    main.write_text(f'''use batter::sqlx;
fn main() {{
    let _ = sqlx::decision_query_scalar!(r#"{TEXT_AND_BYTES_SQL}"#, "ready", [1_u8, 2, 3]);
}}
''')
    assert_check_fails(facade, cargo, case, target, "byte-array-length-mismatch", ("error[E0277]", "[u8; 3]", "[u8; 2]"))
    config.write_text("")
    main.write_text("fn main() {}\n")
    facade.execute(check, case)


def check_vector_overrides(facade, cargo: list[str], case: Path, target: Path) -> None:
    (case / "src/lib.rs").write_text(f'''use batter::sqlx;
type SliceParameter = bool;
pub fn vectors() -> sqlx::PgDecisionQuery<sqlx::PgCheckedScalar<i32>> {{
    let values = vec![Some(1), None];
    let bytes = vec![0, 255];
    let _ = sqlx::decision_query_scalar!(r#"{VECTOR_SQL}"#, Some(&values), &bytes);
    sqlx::decision_query_scalar!(r#"{VECTOR_SQL}"#, values, bytes)
}}
pub fn borrowed(text: String) -> sqlx::PgDecisionQuery<sqlx::PgCheckedScalar<bool>> {{
    sqlx::decision_query_scalar!(r#"{BORROWED_VECTOR_SQL}"#, vec![Some(text.as_str()), None], text)
}}
''')
    check = cargo + ["check", "--locked", "--offline", "--lib", "--target-dir", str(target)]
    facade.execute(check, case)
    config = case / "sqlx.toml"
    overrides = '[macros.type-overrides]\n"INT8[]" = "Vec<Option<i64>>"\n"TEXT[]" = "Vec<Option<&str>>"\nBYTEA = "Vec<u8>"\n'
    config.write_text(overrides)
    facade.execute(check, case)
    config.write_text(overrides.replace('Vec<Option<i64>>', 'Vec<i64>'))
    assert_check_fails(facade, cargo, case, target, "vector-nullability", ("error[E0277]", "Option", "i64"))

    with (case / "src/lib.rs").open("a") as source:
        source.write(f'''pub fn slice(values: &[Option<i64>], bytes: &[u8]) -> sqlx::PgDecisionQuery<sqlx::PgCheckedScalar<i32>> {{
    let _ = sqlx::decision_query_scalar!(r#"{VECTOR_SQL}"#, Some(values), bytes);
    sqlx::decision_query_scalar!(r#"{VECTOR_SQL}"#, values, bytes)
}}
''')
    slices = '[macros.type-overrides]\n"INT8[]" = "&[Option<i64>]"\n"TEXT[]" = "&[Option<&str>]"\n'
    config.write_text(slices)
    facade.execute(check, case)
    config.write_text(slices.replace("Option<i64>", "Option<i32>"))
    assert_check_fails(facade, cargo, case, target, "slice-element-width", ("Option<i32>", "i64"), "--lib")
    config.write_text("")
    facade.execute(check, case)

    # Metadata-only drift must also invalidate a library, which compiler
    # wrappers can cache even when they decline to cache binary targets.
    baseline = baseline_entries()
    changed = query_entry(VECTOR_SQL, ["Int8Array", "Bytea"], [col(0, "n!", "Int8")], [None])
    write_sqlx_cache(case, [entry for entry in baseline if entry[0] != changed[0]] + [changed])
    assert_check_fails(facade, cargo, case, target, "library-result-drift", ("error[E0308]", "i32", "i64"))
    write_sqlx_cache(case, baseline)
    facade.execute(check, case)


def check_borrowed_slice_overrides(facade, cargo: list[str], case: Path, target: Path) -> None:
    lib = case / "src/lib.rs"
    source = f'''use batter::sqlx;
type SliceParameter = bool;
pub fn arrays(text: &[&str], bytes: &[&[u8]], docs: &[&serde_json::Value]) {{
    let _ = sqlx::decision_query_scalar!(r#"{ARRAY_SQL}"#, &[1_i64], text, bytes, docs);
}}
pub fn borrow_then_move(text: String) {{
    let _ = sqlx::decision_query_scalar!(r#"{BORROWED_VECTOR_SQL}"#, &[text.as_str()][..], text);
}}
'''
    lib.write_text(source)
    check = cargo + ["check", "--locked", "--offline", "--lib", "--target-dir", str(target)]
    facade.execute(check, case)
    config = case / "sqlx.toml"
    overrides = '[macros.type-overrides]\n"TEXT[]" = "&[&str]"\n"BYTEA[]" = "&[&[u8]]"\n"JSONB[]" = "&[&serde_json::Value]"\n'
    config.write_text(overrides)
    lib.write_text(source + f'''pub fn native_arrays(text: &[&str], bytes: &[&[u8]], docs: &[&serde_json::Value]) {{
    use ::sqlx;
    let _ = sqlx::query_scalar!(r#"{ARRAY_SQL}"#, &[1_i64][..], text, bytes, docs);
}}
''')
    facade.execute(check, case)
    lib.write_text(source)
    config.write_text(overrides.replace("&[&str]", "&[Option<&str>]"))
    assert_check_fails(facade, cargo, case, target, "borrowed-slice-nullability", ("error[E0277]", "Option<&str>"), "--lib")
    config.write_text("")


def check_query_targets(facade, cargo: list[str], case: Path, target: Path) -> None:
    integration = case / "tests/account.rs"
    source = f'''#![cfg(all(feature = "reporting", not(debug_assertions)))]
mod sqlx {{
    pub use ::sqlx::*;
    #[derive(Type)]
    #[sqlx(transparent)]
    pub struct AccountId(pub i64);
}}

#[test]
fn checked_account() {{
    use batter::sqlx::{{PgCheckedScalar, PgDecisionQuery, decision_query_scalar}};
    let _: PgDecisionQuery<PgCheckedScalar<sqlx::AccountId>> =
        decision_query_scalar!(r#"{ACCOUNT_SQL}"#, 42_i64);
}}
'''
    package = ["-p", "facade-checked-decision-consumer"]
    check = cargo + ["check", "--locked", "--offline", "--target-dir", str(target), *package]
    integration.write_text(source.replace("42_i64", '"wrong"'))
    # Each omitted selector hides this integration test's invalid bind.
    facade.execute(check + ["--all-targets", "--all-features"], case)
    facade.execute(check + ["--profile", "release", "--all-targets"], case)
    facade.execute(check + ["--profile", "release", "--all-features"], case)
    selection = ["--profile", "release", "--all-targets", "--all-features"]
    assert_check_fails(facade, cargo, case, target, "feature-gated-integration",
                       ("error[E0308]", "tests/account.rs", "i64"), *package, *selection)
    integration.write_text(source)
    facade.execute(check + selection, case)


def check_query_args_collision(facade, cargo: list[str], case: Path, target: Path) -> None:
    sql = 'SELECT 1::integer AS "n!"'
    write_sqlx_cache(case, [*baseline_entries(), query_entry(sql, [], [col(0, "n!", "Int4")], [False])])
    main = case / "src/main.rs"
    for query_macro in ("sqlx::query_scalar", "batter::sqlx::decision_query_scalar"):
        source = f'''fn main() {{
    #[allow(non_upper_case_globals, dead_code)]
    const query_args: () = ();
    let _ = {query_macro}!(r#"{sql}"#);
}}
'''
        main.write_text(source)
        assert_check_fails(facade, cargo, case, target, query_macro,
                           ("error[E0308]", "`query_args` is interpreted as a constant"))
        main.write_text(source.replace("const query_args:", "const QUERY_ARGS:"))
        facade.execute(cargo + ["check", "--locked", "--offline", "--target-dir", str(target)], case)


def assert_check_fails(
    facade,
    cargo: list[str],
    case: Path,
    target: Path,
    label: str,
    expected: tuple[str, ...],
    *cargo_args: str,
) -> None:
    outcome = facade.execute_outcome(
        cargo + ["check", "--locked", "--offline", "--target-dir", str(target), *cargo_args],
        case,
        timeout=600,
        output_limit=2 * 1024 * 1024,
    )
    diagnostics = (outcome.stdout + outcome.stderr).decode(errors="replace")
    if (
        outcome.status != 101
        or outcome.watchdog
        or outcome.overflow
        or outcome.errors
        or not outcome.reaped
        or not outcome.output_eof
        or any(token not in diagnostics for token in expected)
    ):
        facade.render_outcomes([label], [outcome])
        raise RuntimeError(f"checked decision query {label} did not fail as expected")
