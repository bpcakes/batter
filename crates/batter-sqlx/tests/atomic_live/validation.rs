use super::{
    fixture,
    support::{self, Result, require},
    unwound,
};
use batter_sqlx::{PgSessionProfile, PgSessionTimeouts, low_level::PgAtomicTransaction};
use sqlx::Row;
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tracing::{Event, Subscriber};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

#[derive(Clone, Default)]
struct Statements(Arc<AtomicUsize>);

impl<S: Subscriber> Layer<S> for Statements {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

pub(super) async fn counted<T>(expected: usize, future: impl Future<Output = T>) -> T {
    let statements = Statements::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(statements.clone()));
    let future = tracing::dispatcher::with_default(&dispatch, || {
        batter_core::telemetry::with_current_dispatch(future)
    });
    let result = future.await;
    assert_eq!(statements.0.load(Ordering::SeqCst), expected);
    result
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_schema_lookup_remains_index_eligible() -> Result {
    let mut fixture = fixture().await?;
    let body = async {
        // A small test catalog may favor a sequential scan even for an indexed
        // predicate. Disabling that plan exposes whether this query can use the
        // namespace-name index at all.
        sqlx::raw_sql("SET enable_seqscan = off")
            .execute(&mut fixture.observer)
            .await?;
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (VERBOSE, COSTS OFF) {}",
            include_str!("../../src/profile/validation.sql")
        )))
        .bind(vec!["public"])
        .bind(Vec::<String>::new())
        .bind(Vec::<String>::new())
        .bind(true)
        .fetch_all(&mut fixture.observer)
        .await?;
        assert!(
            plan.iter()
                .any(|line| line.contains("Index Scan using pg_namespace_nspname_index")),
            "{plan:#?}"
        );
        assert!(
            plan.iter()
                .any(|line| line.contains("Index Cond: (n.nspname = declared.name)")),
            "{plan:#?}"
        );
        Ok(())
    }
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn atomic_scope_statement_counts_include_recovery_and_completion() -> Result {
    let fixture = fixture().await?;
    let body = async {
        let login = fixture.pool.connect_options().get_username().to_owned();
        let plain = PgSessionProfile::new(
            &login,
            &login,
            vec!["public".into()],
            PgSessionTimeouts::disabled(),
        )?;
        let with_settings = PgSessionProfile::new(
            &login,
            &login,
            vec!["public".into()],
            PgSessionTimeouts::disabled(),
        )?
        .with_setting("app.tenant", "counted")?
        .with_setting("timezone", "UTC")?;
        for profile in [None, Some(&plain), Some(&with_settings)] {
            let mut tx = if let Some(profile) = profile {
                PgAtomicTransaction::begin_profiled(&fixture.pool, profile).await?
            } else {
                PgAtomicTransaction::begin(&fixture.pool).await?
            };
            let count = if profile.is_some() { 5 } else { 4 };
            // First, repeated and post-recovery scopes have the same cost.
            for _ in 0..2 {
                let (owner, value) = counted(
                    count,
                    tx.application(async |sql| {
                        sqlx::query_scalar::<_, i32>("SELECT 42")
                            .fetch_one(sql.executor())
                            .await
                    }),
                )
                .await?;
                assert_eq!(value, 42);
                tx = owner;
            }
            let (owner, rejection) = counted(
                count + 1,
                tx.operation(async |sql| sqlx::query("SELECT 1 / 0").execute(sql.executor()).await),
            )
            .await?;
            assert_eq!(
                rejection
                    .unwrap_err()
                    .as_database_error()
                    .unwrap()
                    .code()
                    .as_deref(),
                Some("22012")
            );
            let (owner, _) = counted(
                count,
                owner
                    .application(async |sql| sqlx::query("SELECT 1").execute(sql.executor()).await),
            )
            .await?;
            let _ = counted(2, owner.commit()).await?;
        }
        Ok(())
    }
    .await;
    fixture.finish(body).await
}

// Declared names are inlined as escape strings and each setting returns as a
// scalar column of its own detail row: a schema name holding a backslash, a
// quote and the spelling of a later placeholder, values spelled like SQL or
// array syntax, and a body that turns standard_conforming_strings off leave
// what validation reads unchanged.
#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn inlined_declarations_read_back_exactly() -> Result {
    let mut fixture = fixture().await?;
    let schema = format!(r"spelled\'$2::pg_catalog.text[]{}", fixture.key);
    let quoted = format!("\"{}\"", schema.replace('"', "\"\""));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {quoted}")))
        .execute(&mut fixture.observer)
        .await?;
    // A failed check unwinds into an error, so the schema drop and the fixture
    // teardown below still run and keep their own failures beside it.
    let body = unwound(async {
        let login = fixture.pool.connect_options().get_username().to_owned();
        let mut profile = PgSessionProfile::new(
            &login,
            &login,
            vec!["public".into(), schema.clone()],
            PgSessionTimeouts::disabled(),
        )?;
        let values = [
            "NULL",
            "null",
            "",
            "{a,NULL}",
            r"back\slash",
            "quote ' and \"",
            "E'x'",
        ];
        for (index, value) in values.into_iter().enumerate() {
            profile = profile.with_setting(format!("spelled.value_{index}"), value)?;
        }
        // Applying the profile ends with the observation, and so does every
        // scope: each one read every declaration back exactly.
        let tx = PgAtomicTransaction::begin_profiled(&fixture.pool, &profile).await?;
        let (tx, ()) = tx
            .application(async |sql| {
                sqlx::raw_sql("SET LOCAL standard_conforming_strings = off")
                    .execute(sql.executor())
                    .await?;
                Ok::<_, sqlx::Error>(())
            })
            .await?;
        let (tx, ()) = tx.application(async |_| Ok::<_, sqlx::Error>(())).await?;
        // A value changed to another spelling is still drift.
        let drifted = tx
            .application(async |sql| {
                sqlx::raw_sql("SET LOCAL spelled.value_0 = 'null'")
                    .execute(sql.executor())
                    .await?;
                Ok::<_, sqlx::Error>(())
            })
            .await;
        require!(
            matches!(drifted, Err(batter_sqlx::PgScopeError::Terminal(_))),
            "a changed spelling is drift"
        )
    })
    .await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {quoted}"
    )))
    .execute(&mut fixture.observer)
    .await
    .map(|_| ())
    .map_err(Into::into);
    fixture.finish(support::combine(body, cleanup)).await
}

// The production renderer, compiled into this suite so the case below sends
// exactly the text validation sends.
#[allow(dead_code, reason = "shared renderer; this suite uses part of it")]
#[path = "../../src/profile/validation/render.rs"]
mod render;

// The client-only encodings PostgreSQL 18 supports: each can read the last
// byte of a UTF-8 name together with the byte after it as one character.
const CLIENT_ONLY: [&str; 7] = [
    "SJIS",
    "SHIFT_JIS_2004",
    "BIG5",
    "GBK",
    "UHC",
    "GB18030",
    "JOHAB",
];

// Run one statement after `SET LOCAL client_encoding`, as body SQL can, and
// keep its own result; the rollback restores the encoding either way.
async fn under_encoding(
    connection: &mut sqlx::PgConnection,
    encoding: &str,
    statement: String,
) -> Result<std::result::Result<Vec<sqlx::postgres::PgRow>, sqlx::Error>> {
    let mut transaction = sqlx::Connection::begin(&mut *connection).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET LOCAL client_encoding = '{encoding}'"
    )))
    .execute(&mut *transaction)
    .await?;
    let read = sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
        .fetch_all(&mut *transaction)
        .await;
    transaction.rollback().await?;
    Ok(read)
}

fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

// SQLx sends UTF-8 whatever client encoding the session holds. The declared
// name puts a non-ASCII character, whose last UTF-8 byte SJIS reads together
// with the backslash after it, beside a quote. Under UTF8 the literal and the
// observation read the name exactly. Under each client-only encoding the
// statement fails as a whole or reads a different name, while the text after
// every literal keeps its meaning: the probe's next column still reads
// `after`, the name's tail is read verbatim with no escape processed, and the
// observation still returns its continuity row and then its facts row.
#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn inlined_names_keep_their_boundaries_under_client_encodings() -> Result {
    let mut fixture = fixture().await?;
    let tail = format!("name'{}", fixture.key);
    let schema = format!("世\\{tail}");
    let quoted = format!("\"{}\"", schema.replace('"', "\"\""));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {quoted}")))
        .execute(&mut fixture.observer)
        .await?;
    let body = unwound(async {
        for encoding in std::iter::once("UTF8").chain(CLIENT_ONLY) {
            let mut literals = render::Literals::fresh();
            let probe = format!(
                "SELECT pg_catalog.encode(pg_catalog.convert_to({}, 'UTF8'), 'hex') AS value, \
                 {} AS after",
                literals.quote(&schema)?,
                literals.quote("after")?
            );
            let read = under_encoding(&mut fixture.observer, encoding, probe).await?;
            let observation = render::observation(
                render::ProfileGate::Unconditional,
                std::slice::from_ref(&schema),
                &[],
                &[],
            )?;
            let observed = under_encoding(&mut fixture.observer, encoding, observation).await?;
            let exact = encoding == "UTF8";
            match read {
                Ok(rows) => {
                    require!(rows.len() == 1, format!("{encoding}: one probe row"))?;
                    let value: String = rows[0].try_get("value")?;
                    let after: String = rows[0].try_get("after")?;
                    require!(after == "after", format!("{encoding}: the next column"))?;
                    require!(
                        (value == hex(&schema)) == exact,
                        format!("{encoding}: read {value}")
                    )?;
                    require!(
                        value.ends_with(&hex(&tail)),
                        format!("{encoding}: the tail read verbatim, {value}")
                    )?;
                }
                Err(error) => require!(!exact, format!("{encoding}: probe failed, {error}"))?,
            }
            match observed {
                Ok(rows) => {
                    let parts = rows
                        .iter()
                        .map(|row| row.try_get::<i64, _>("part"))
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    require!(parts == [0, 1], format!("{encoding}: rows {parts:?}"))?;
                    let schemas: Vec<bool> = rows[1].try_get("schemas")?;
                    require!(
                        schemas == [exact],
                        format!("{encoding}: the declared schema found {schemas:?}")
                    )?;
                }
                Err(error) => {
                    require!(!exact, format!("{encoding}: observation failed, {error}"))?;
                }
            }
        }
        Ok(())
    })
    .await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {quoted}"
    )))
    .execute(&mut fixture.observer)
    .await
    .map(|_| ())
    .map_err(Into::into);
    fixture.finish(support::combine(body, cleanup)).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profiled_scope_checks_external_schema_loss_before_work() -> Result {
    let mut fixture = fixture().await?;
    let schema = format!("validation_{}", fixture.key);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&mut fixture.observer)
        .await?;
    let body = async {
        let login = fixture.pool.connect_options().get_username().to_owned();
        let profile = PgSessionProfile::new(
            &login,
            &login,
            vec!["public".into(), schema.clone()],
            PgSessionTimeouts::disabled(),
        )?;
        let tx = PgAtomicTransaction::begin_profiled(&fixture.pool, &profile).await?;
        let (tx, ()) = tx.application(async |_| Ok::<_, sqlx::Error>(())).await?;
        // No SQL runs through the owner between validation and this next scope.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema}")))
            .execute(&mut fixture.observer)
            .await?;
        let result = counted(
            1,
            tx.application(async |_| {
                panic!("catalog drift must be rejected before invoking work");
                #[expect(unreachable_code, reason = "names the return type")]
                Ok::<(), ()>(())
            }),
        )
        .await;
        assert!(matches!(
            result,
            Err(batter_sqlx::PgScopeError::Terminal(_))
        ));
        Ok(())
    }
    .await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema}"
    )))
    .execute(&mut fixture.observer)
    .await?;
    fixture.finish(body).await
}
