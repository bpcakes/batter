"""Verify compile-time-checked decision queries through the `batter::sqlx` facade.

Exercises an isolated external consumer depending only on `batter` (`sqlx`) and
`sqlx` (`macros`, `json`, `uuid`), proving:
- `decision_query_execute!`, `decision_query_scalar!`, and `decision_query_as!`
  compile in offline mode (`SQLX_OFFLINE=true`) with inline SQL, `+` literal
  concatenation, external `file = "..."`, `Uuid`, and `jsonb` (`serde_json::Value`);
- changing a managed PL/pgSQL routine's offline metadata (parameter count,
  parameter type, scalar return type, row column name, row `Int4` vs `i64`
  type, or `Void` -> row return) fails the consumer's build;
- non-OID parameters (`sqlx::types::Json`), post-check `.bind(...)`, and raw
  `sqlx::query_scalar!` on `PgDecisionRead` remain rejected at compile time.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path


DECIDE_SQL = 'SELECT app.decide_handoff($1, $2) AS "allowed!"'
DETAIL_SQL = (
    'SELECT allowed AS "allowed!", reason, kind AS "type!", attempt AS "attempt!" '
    'FROM app.decide_handoff_detail($1, $2)'
)
CLAIM_SQL = "SELECT app.claim_handoff($1)"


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
    return {
        "ordinal": ordinal,
        "name": name,
        "type_info": type_info,
        "origin": "Expression",
    }


def write_sqlx_cache(case: Path, entries: list[tuple[str, dict]]) -> None:
    sqlx_dir = case / ".sqlx"
    sqlx_dir.mkdir(exist_ok=True)
    for stale in sqlx_dir.glob("query-*.json"):
        stale.unlink()
    for filename, payload in entries:
        (sqlx_dir / filename).write_text(json.dumps(payload, indent=2) + "\n")


def baseline_entries() -> list[tuple[str, dict]]:
    return [
        query_entry(
            DECIDE_SQL,
            ["Uuid", "Jsonb"],
            [col(0, "allowed!", "Bool")],
            [None],
        ),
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
            CLAIM_SQL,
            ["Uuid"],
            [col(0, "claim_handoff", "Void")],
            [None],
        ),
    ]


POSITIVE_SOURCE = '''
use batter::sqlx::{
    PgCheckedExecute, PgCheckedRow, PgCheckedScalar, PgDecisionQuery, PgDecisionRead,
    decision_query_as, decision_query_execute, decision_query_scalar,
};
use serde_json::Value;
use uuid::Uuid;

#[allow(dead_code)]
struct HandoffDecision {
    allowed: bool,
    reason: Option<String>,
    r#type: String,
    attempt: i64,
}

#[allow(dead_code)]
async fn decide_scalar(
    read: PgDecisionRead<'_>,
    id: Uuid,
    ctx: &Value,
) -> Result<bool, batter::sqlx::PgDecisionError> {
    let query: PgDecisionQuery<PgCheckedScalar<bool>> = decision_query_scalar!(
        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,
        id,
        ctx,
    );
    read.fetch_one(query).await
}

#[allow(dead_code)]
async fn decide_from_file(
    read: PgDecisionRead<'_>,
    id: Uuid,
    ctx: Value,
) -> Result<bool, batter::sqlx::PgDecisionError> {
    let query: PgDecisionQuery<PgCheckedScalar<bool>> = decision_query_scalar!(
        file = "queries/decide_handoff.sql",
        id,
        ctx,
    );
    read.fetch_one(query).await
}

#[allow(dead_code)]
async fn decide_detail(
    read: PgDecisionRead<'_>,
    id: Uuid,
    ctx: &Value,
) -> Result<HandoffDecision, batter::sqlx::PgDecisionError> {
    let query: PgDecisionQuery<PgCheckedRow<HandoffDecision>> = decision_query_as!(
        HandoffDecision {
            allowed,
            reason,
            r#type,
            attempt,
        },
        r#"SELECT allowed AS "allowed!", reason, kind AS "type!", attempt AS "attempt!" "#
            + "FROM app.decide_handoff_detail($1, $2)",
        id,
        ctx,
    );
    read.fetch_one(query).await
}

#[allow(dead_code)]
async fn claim_void(
    read: PgDecisionRead<'_>,
    id: Uuid,
) -> Result<u64, batter::sqlx::PgDecisionError> {
    let query: PgDecisionQuery<PgCheckedExecute> =
        decision_query_execute!("SELECT app.claim_handoff($1)", id);
    Ok(read.execute(query).await?.rows_affected())
}

fn main() {}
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
    (case / "queries/decide_handoff.sql").write_text(DECIDE_SQL)
    dependencies = [
        facade.facade_dependency(selected),
        'serde_json = "1"',
        'tokio = { version = "1.53.1", features = ["macros", "rt", "time"] }',
        'uuid = "1"',
        'sqlx = { version = "0.9.0", default-features = false, features = ["runtime-tokio", "postgres", "macros", "json", "uuid"] }',
    ]
    (case / "Cargo.toml").write_text(
        facade.manifest("facade-checked-decision-consumer", dependencies, selected)
    )
    (case / "Cargo.lock").write_bytes(root_lock)
    (case / "src/main.rs").write_text(POSITIVE_SOURCE)
    write_sqlx_cache(case, baseline_entries())

    drift = facade.source_tuples(facade.run_metadata(cargo, host, case)) - known
    if drift:
        raise RuntimeError(f"checked-decision-query dependency drift: {sorted(drift)}")
    (case / "tests").mkdir()
    (case / "tests/checked_jsonb_runtime.rs").write_text(
        'use batter::operation::OperationOwner;\n'
        'use batter::sqlx::{\n'
        '    PgDecisionError, PgDecisionRead, PgSessionProfile, PgSessionTimeouts,\n'
        '    decision_query_scalar, low_level,\n'
        '};\n'
        'use serde_json::Value;\n'
        'use std::time::Duration;\n'
        'use uuid::Uuid;\n\n'
        '#[tokio::test]\n'
        'async fn checked_macro_uses_batter_iterative_jsonb_encoder_even_with_sqlx_json_enabled() {\n'
        '    let profile = PgSessionProfile::new(\n'
        '        "login",\n'
        '        "login",\n'
        '        vec!["public".into()],\n'
        '        PgSessionTimeouts::disabled(),\n'
        '    )\n'
        '    .unwrap();\n'
        '    let database = low_level::connect_profiled_pool_lazy(\n'
        '        "postgres://login@127.0.0.1:1/unused".parse().unwrap(),\n'
        '        profile,\n'
        '        sqlx::postgres::PgPoolOptions::new().min_connections(0),\n'
        '    )\n'
        '    .unwrap();\n'
        '    let owner = OperationOwner::new(Duration::from_secs(5)).unwrap();\n'
        '    let mut over_deep = Value::Null;\n'
        '    for _ in 0..128 {\n'
        '        over_deep = Value::Array(vec![over_deep]);\n'
        '    }\n'
        '    let query = decision_query_scalar!(\n'
        '        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,\n'
        '        Uuid::nil(),\n'
        '        over_deep,\n'
        '    );\n'
        '    let err = PgDecisionRead::within(\n'
        '        &database,\n'
        '        owner.context(),\n'
        '        Duration::from_secs(1),\n'
        '        "checked.jsonb_depth",\n'
        '    )\n'
        '    .unwrap()\n'
        '    .fetch_one(query)\n'
        '    .await\n'
        '    .unwrap_err();\n'
        '    assert!(matches!(err, PgDecisionError::Arguments(_)), "{err:?}");\n'
        '    assert_eq!(database.pool().size(), 0, "must never acquire");\n'
        '}\n'
    )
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
    if "test result: ok. 1 passed; 0 failed; 0 ignored;" not in runtime_out:
        raise RuntimeError("checked decision query runtime jsonb test did not pass")

    # Routine signature drift scenarios in offline metadata (consumer source unchanged).
    metadata_drifts = [
        (
            "routine-added-parameter",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Jsonb", "Text"], [col(0, "allowed!", "Bool")], [None]),
                *baseline_entries()[1:],
            ],
            ("expected 3 parameters, got 2",),
        ),
        (
            "routine-changed-param-type",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Int8"], [col(0, "allowed!", "Bool")], [None]),
                *baseline_entries()[1:],
            ],
            ("error[E0308]", "i64"),
        ),
        (
            "routine-changed-return-type",
            [
                query_entry(DECIDE_SQL, ["Uuid", "Jsonb"], [col(0, "allowed!", "Text")], [None]),
                *baseline_entries()[1:],
            ],
            ("error[E0308]", "String"),
        ),
        (
            "routine-renamed-row-column",
            [
                baseline_entries()[0],
                query_entry(
                    DETAIL_SQL,
                    ["Uuid", "Jsonb"],
                    [
                        col(0, "allowed!", "Bool"),
                        col(1, "detail", "Text"),
                        col(2, "type!", "Text"),
                        col(3, "attempt!", "Int8"),
                    ],
                    [None, True, None, None],
                ),
                baseline_entries()[2],
            ],
            ("error[E0560]", "detail"),
        ),
        (
            "routine-narrowed-row-int4-no-implicit-into",
            [
                baseline_entries()[0],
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
                baseline_entries()[2],
            ],
            ("error[E0308]", "i32"),
        ),
        (
            "routine-void-changed-to-returning-row",
            [
                *baseline_entries()[:2],
                query_entry(CLAIM_SQL, ["Uuid"], [col(0, "claimed!", "Bool")], [None]),
            ],
            ("error[E0308]", "Query"),
        ),
    ]
    for label, entries, expected in metadata_drifts:
        write_sqlx_cache(case, entries)
        # Touch main.rs so Cargo always re-expands proc macros after .sqlx/ edits.
        (case / "src/main.rs").write_text(f"// drift: {label}\n" + POSITIVE_SOURCE)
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

    # Restore valid metadata and verify API misuse still fails at compile time.
    write_sqlx_cache(case, baseline_entries())
    api_negatives = [
        (
            "json-wrapper-rejected",
            'use batter::sqlx::decision_query_scalar;\n'
            'fn main() {\n'
            '    let id = uuid::Uuid::nil();\n'
            '    let _ = decision_query_scalar!(\n'
            '        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,\n'
            '        id,\n'
            '        sqlx::types::Json(serde_json::json!({"ok": true})),\n'
            '    );\n'
            '}\n',
            ("error[E0277]", "PgDecisionBind"),
        ),
        (
            "checked-extra-bind-rejected",
            'use batter::sqlx::decision_query_scalar;\n'
            'fn main() {\n'
            '    let id = uuid::Uuid::nil();\n'
            '    let ctx = serde_json::json!({"ok": true});\n'
            '    let _ = decision_query_scalar!(\n'
            '        r#"SELECT app.decide_handoff($1, $2) AS "allowed!""#,\n'
            '        id,\n'
            '        &ctx,\n'
            '    ).bind(1_i64);\n'
            '}\n',
            ("error[E0599]", "bind"),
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

    if (facade.ROOT / "Cargo.lock").read_bytes() != root_lock:
        raise RuntimeError("repository Cargo.lock changed during checked decision query consumer checks")
    print(
        "facade checked decision query: positive offline build, runtime jsonb encoder test, "
        "six routine-drift rejections, and three API misuse controls passed",
        flush=True,
    )
