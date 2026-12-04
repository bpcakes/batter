"""Verify compile-time-checked decision queries through the `batter::sqlx` facade.

Exercises an isolated external consumer depending only on `batter` (`sqlx`) and
`sqlx` (`macros`, `json`, `uuid`), proving:
- `decision_query_execute!`, `decision_query_scalar!`, and `decision_query_as!`
  compile in offline mode (`SQLX_OFFLINE=true`) with inline SQL, `+` literal
  concatenation, external `file = "..."`, `Uuid`, `jsonb`, explicit `$1::json`,
  and 130 bind parameters within Rust's default macro recursion limit;
- runtime execution with `sqlx/json` enabled enforces Batter's 127-container
  depth cap (with a depth-127 accepted boundary control) and eagerly dismantles
  owned deep `serde_json::Value` arguments before later `?` exits on a 256 KiB stack;
- realistic PostgreSQL-producible `.sqlx/` routine drift (changed parameter
  type, changed scalar return type, renamed `SELECT *` row column, narrowed
  `Int4` vs `i64`, `Void` -> returning row), offline cache miss, and bind-count
  mismatch fail the consumer's build (while live `DATABASE_URL` / `cargo sqlx
  prepare --check` detects routine arity drift on unchanged SQL);
- non-OID parameters (`sqlx::types::Json`), post-check `.bind(...)`,
  `PgDecisionBindable` on checked queries, non-`Debug` `decision_query_as!`
  custom overrides, and raw `sqlx::query_scalar!` on `PgDecisionRead` remain
  rejected at compile time.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path


DECIDE_SQL = 'SELECT app.decide_handoff($1, $2) AS "allowed!"'
DECIDE_3ARG_SQL = 'SELECT app.decide_handoff($1, $2, $3) AS "allowed!"'
DETAIL_SQL = (
    'SELECT allowed AS "allowed!", reason, kind AS "type!", attempt AS "attempt!" '
    'FROM app.decide_handoff_detail($1, $2)'
)
STATUS_SQL = "SELECT * FROM app.decide_handoff_status($1)"
CLAIM_SQL = "SELECT app.claim_handoff($1)"
LEGACY_JSON_SQL = 'SELECT json_typeof($1::json) AS "kind!"'
CUSTOM_OVERRIDE_SQL = 'SELECT $1::text AS "status!: RedactedStatus"'
NON_DEBUG_OVERRIDE_SQL = 'SELECT $1::text AS "status!: OpaqueStatus"'
JSON_FIRST_SQL = 'SELECT jsonb_typeof($1) = $2 AS "matched!"'
ARRAY_SQL = 'SELECT cardinality($1::bigint[]) + cardinality($2::text[]) + cardinality($3::bytea[]) + cardinality($4::jsonb[]) AS "n!"'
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


def write_sqlx_cache(case: Path, entries: list[tuple[str, dict]]) -> None:
    sqlx_dir = case / ".sqlx"
    sqlx_dir.mkdir(exist_ok=True)
    for stale in sqlx_dir.glob("query-*.json"):
        stale.unlink()
    for filename, payload in entries:
        (sqlx_dir / filename).write_text(json.dumps(payload, indent=2) + "\n")


def baseline_entries() -> list[tuple[str, dict]]:
    return [
        query_entry(DECIDE_SQL, ["Uuid", "Jsonb"], [col(0, "allowed!", "Bool")], [None]),
        query_entry(
            DETAIL_SQL,
            ["Uuid", "Jsonb"],
            [
                col(0, "allowed!", "Bool"),
                col(1, "reason", "Text"),
                col(2, "type!", "Text"),
                col(3, "attempt!", "Int8"),
            ],
            [None, True, None, None],
        ),
        query_entry(
            STATUS_SQL,
            ["Uuid"],
            [col(0, "allowed", "Bool"), col(1, "reason", "Text")],
            [None, None],
        ),
        query_entry(CLAIM_SQL, ["Uuid"], [col(0, "claim_handoff", "Void")], [None]),
        query_entry(LEGACY_JSON_SQL, ["Json"], [col(0, "kind!", "Text")], [None]),
        query_entry(CUSTOM_OVERRIDE_SQL, ["Text"], [col(0, "status!: RedactedStatus", "Text")], [None]),
        query_entry(NON_DEBUG_OVERRIDE_SQL, ["Text"], [col(0, "status!: OpaqueStatus", "Text")], [None]),
        query_entry(JSON_FIRST_SQL, ["Jsonb", "Text"], [col(0, "matched!", "Bool")], [None]),
        query_entry(
            MANY_BINDS_SQL,
            ["Int8"] * MANY_BINDS_COUNT,
            [col(0, "total!", "Int8")],
            [None],
        ),
        query_entry(ARRAY_SQL, ["Int8Array", "TextArray", "ByteaArray", "JsonbArray"], [col(0, "n!", "Int4")], [None]),
    ]


def positive_source() -> str:
    many_args = ", ".join(f"{i}_i64" for i in range(1, MANY_BINDS_COUNT + 1))
    return f'''use batter::sqlx::{{
    PgCheckedExecute, PgCheckedRow, PgCheckedScalar, PgDecisionBindable, PgDecisionQuery,
    PgDecisionRead,
}};
use batter::sqlx;
use serde_json::Value;
use uuid::Uuid;

#[allow(dead_code)]
struct HandoffDecision {{
    allowed: bool,
    reason: Option<String>,
    r#type: String,
    attempt: i64,
}}

#[allow(dead_code)]
struct HandoffStatus {{
    allowed: Option<bool>,
    reason: Option<String>,
}}

#[allow(dead_code)]
struct RedactedStatus(String);

impl std::fmt::Debug for RedactedStatus {{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{
        f.write_str("RedactedStatus(<redacted>)")
    }}
}}

impl ::sqlx::Type<::sqlx::Postgres> for RedactedStatus {{
    fn type_info() -> ::sqlx::postgres::PgTypeInfo {{
        <String as ::sqlx::Type<::sqlx::Postgres>>::type_info()
    }}
    fn compatible(ty: &::sqlx::postgres::PgTypeInfo) -> bool {{
        <String as ::sqlx::Type<::sqlx::Postgres>>::compatible(ty)
    }}
}}

impl<'r> ::sqlx::Decode<'r, ::sqlx::Postgres> for RedactedStatus {{
    fn decode(
        value: ::sqlx::postgres::PgValueRef<'r>,
    ) -> Result<Self, ::sqlx::error::BoxDynError> {{
        <String as ::sqlx::Decode<'r, ::sqlx::Postgres>>::decode(value).map(Self)
    }}
}}

#[allow(dead_code)]
struct CustomStatusRow {{
    status: RedactedStatus,
}}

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
        file = "queries/decide_handoff.sql",
        id,
        ctx,
    );
    read.fetch_one(query).await
}}

#[allow(dead_code)]
async fn decide_detail(
    read: PgDecisionRead<'_>,
    id: Uuid,
    ctx: &Value,
) -> Result<HandoffDecision, batter::sqlx::PgDecisionError> {{
    let query: PgDecisionQuery<PgCheckedRow<HandoffDecision>> = sqlx::decision_query_as!(
        HandoffDecision {{ allowed, reason, r#type, attempt }},
        r#"SELECT allowed AS "allowed!", reason, kind AS "type!", attempt AS "attempt!" "#
            + "FROM app.decide_handoff_detail($1, $2)",
        id,
        ctx,
    );
    read.fetch_one(query).await
}}

#[allow(dead_code)]
async fn decide_status(
    read: PgDecisionRead<'_>,
    id: Uuid,
) -> Result<HandoffStatus, batter::sqlx::PgDecisionError> {{
    let query: PgDecisionQuery<PgCheckedRow<HandoffStatus>> = sqlx::decision_query_as!(
        HandoffStatus {{ allowed, reason }},
        "SELECT * FROM app.decide_handoff_status($1)",
        id,
    );
    read.fetch_one(query).await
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
fn custom_redacted_debug_override(label: String) -> PgDecisionQuery<PgCheckedRow<CustomStatusRow>> {{
    sqlx::decision_query_as!(
        CustomStatusRow {{ status }},
        r#"SELECT $1::text AS "status!: RedactedStatus""#,
        label.as_str(),
    )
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
    let _ = sqlx::decision_query_as!(HandoffDecision {{ attempt, r#type, reason, allowed }},
        file = "queries/detail.sql", id, doc);
    let _ = sqlx::decision_query_execute!(file = "queries/claim.sql", id);
    #[repr(C, packed)]
    struct Count {{ n: i32 }}
    let _ = sqlx::decision_query_as!(Count {{ n }}, r#"{ARRAY_SQL}"#,
        vec![1_i64], &["ready", "waiting"], [Some(&b"id"[..]), None], [Some(doc), None]);
    let _ = sqlx::decision_query_scalar!(r#"{ARRAY_SQL}"#,
        &[Some(1_i64), None][..], None::<Vec<Option<String>>>,
        vec![b"id".to_vec()], vec![serde_json::Value::Null]);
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

    // Depth 128 exceeds the 127-container cap and fails before acquisition with the exact cause.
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

    // Depth 127 is at the accepted boundary and must pass encoding into acquisition.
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
    (case / "queries").mkdir()
    (case / "tests").mkdir()
    (case / "queries/decide_handoff.sql").write_text(DECIDE_SQL)
    (case / "queries/detail.sql").write_text(DETAIL_SQL)
    (case / "queries/claim.sql").write_text(CLAIM_SQL)
    dependencies = [
        facade.facade_dependency(selected),
        'serde_json = "1"',
        'tokio = { version = "1.53.1", features = ["macros", "rt", "time"] }',
        'uuid = "1"',
        'sqlx = { version = "0.9.1", default-features = false, features = ["runtime-tokio", "postgres", "macros", "json", "uuid"] }',
    ]
    (case / "Cargo.toml").write_text(
        facade.manifest("facade-checked-decision-consumer", dependencies, selected)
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
    # Offline routine-drift, cache-miss, and bind-count controls (consumer source unchanged).
    metadata_drifts = [
        (
            "offline-cache-miss",
            [
                query_entry(DECIDE_3ARG_SQL, ["Uuid", "Jsonb", "Text"], [col(0, "allowed!", "Bool")], [None]),
                *base[1:],
            ],
            ("no cached data for this query",),
        ),
        (
            "bind-count-mismatch",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Jsonb", "Text"], [col(0, "allowed!", "Bool")], [None]),
                *base[1:],
            ],
            ("expected 3 parameters, got 2",),
        ),
        (
            "routine-changed-param-type",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Int8"], [col(0, "allowed!", "Bool")], [None]),
                *base[1:],
            ],
            ("error[E0308]", "i64"),
        ),
        (
            "routine-changed-return-type",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Jsonb"], [col(0, "allowed!", "Text")], [None]),
                *base[1:],
            ],
            ("error[E0308]", "String"),
        ),
        (
            "routine-renamed-row-column",
            [
                *base[:2],
                query_entry(STATUS_SQL, ["Uuid"], [col(0, "allowed", "Bool"), col(1, "detail", "Text")], [None, None]),
                *base[3:],
            ],
            ("error[E0560]", "detail"),
        ),
        (
            "routine-narrowed-row-int4-no-implicit-into",
            [
                base[0],
                query_entry(
                    DETAIL_SQL,
                    ["Uuid", "Jsonb"],
                    [
                        col(0, "allowed!", "Bool"),
                        col(1, "reason", "Text"),
                        col(2, "type!", "Text"),
                        col(3, "attempt!", "Int4"),
                    ],
                    [None, True, None, None],
                ),
                *base[2:],
            ],
            ("error[E0308]", "i32"),
        ),
        (
            "routine-void-changed-to-returning-row",
            [
                *base[:3],
                query_entry(CLAIM_SQL, ["Uuid"], [col(0, "claim_handoff", "Bool")], [None]),
                *base[4:],
            ],
            ("error[E0308]", "Query"),
        ),
    ]
    for label, entries, expected in metadata_drifts:
        write_sqlx_cache(case, entries)
        (case / "src/main.rs").write_text(f"// drift: {label}\n" + src)
        assert_check_fails(facade, cargo, case, target, label, expected)

    # Restore valid metadata and verify API misuse still fails at compile time.
    write_sqlx_cache(case, base)
    api_negatives = [
        (
            "wrong-array-element-type",
            'use batter::sqlx;\n'
            f'fn main() {{ let _ = sqlx::decision_query_scalar!(r#"{ARRAY_SQL}"#, '
            'vec![Some(1_i32)], ["ok"], [*b"id"], [serde_json::Value::Null]); }\n',
            ("error[E0308]", "i64"),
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
            "row-non-debug-override-rejected",
            'use batter::sqlx::decision_query_as;\n'
            'struct OpaqueStatus(String);\n'
            'impl sqlx::Type<sqlx::Postgres> for OpaqueStatus {\n'
            '    fn type_info() -> sqlx::postgres::PgTypeInfo { <String as sqlx::Type<sqlx::Postgres>>::type_info() }\n'
            '    fn compatible(ty: &sqlx::postgres::PgTypeInfo) -> bool { <String as sqlx::Type<sqlx::Postgres>>::compatible(ty) }\n'
            '}\n'
            'impl<\'r> sqlx::Decode<\'r, sqlx::Postgres> for OpaqueStatus {\n'
            '    fn decode(v: sqlx::postgres::PgValueRef<\'r>) -> Result<Self, sqlx::error::BoxDynError> {\n'
            '        <String as sqlx::Decode<\'r, sqlx::Postgres>>::decode(v).map(Self)\n'
            '    }\n'
            '}\n'
            'struct OpaqueRow { status: OpaqueStatus }\n'
            'fn main() {\n'
            '    let _ = decision_query_as!(OpaqueRow { status }, r#"SELECT $1::text AS "status!: OpaqueStatus""#, "ok");\n'
            '}\n',
            ("error[E0277]", "Debug"),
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


def assert_check_fails(
    facade,
    cargo: list[str],
    case: Path,
    target: Path,
    label: str,
    expected: tuple[str, ...],
) -> None:
    outcome = facade.execute_outcome(
        cargo + ["check", "--locked", "--offline", "--target-dir", str(target)],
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
