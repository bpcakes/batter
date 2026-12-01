//! A decision read that binds a custom type nested in an argument. On every
//! execution SQLx checks the types nested in a composite or array argument
//! between Parse and Bind, and looks up by name, with a simple query, one it
//! has not cached. The read's named statement survives that lookup; an
//! unnamed one would not.
use super::{
    decision_read::{close, profiled_on},
    decision_schema::{CaseSchema, caught},
    fixture,
    support::{Fixture, Result, bounded, combine, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::PgDecisionRead;
use sqlx::{
    AssertSqlSafe, Encode, PgConnection, Postgres, Type,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgTypeInfo, types::PgRecordEncoder},
};
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(5);

/// A composite argument with one enum field, both declared by qualified name.
/// The composite's own lookup caches the enum only under its unqualified
/// names, so SQLx still looks the field up by name between Parse and Bind.
#[derive(Clone, Copy)]
struct Holder {
    composite: &'static str,
    field: &'static str,
}

/// The enum label `ready`, declared by the enum's qualified name.
struct Ready(&'static str);

impl Type<Postgres> for Ready {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_name("text")
    }
}

impl Encode<'_, Postgres> for Ready {
    fn produces(&self) -> Option<PgTypeInfo> {
        Some(PgTypeInfo::with_name(self.0))
    }

    fn encode_by_ref(
        &self,
        buf: &mut PgArgumentBuffer,
    ) -> std::result::Result<IsNull, BoxDynError> {
        buf.extend_from_slice(b"ready");
        Ok(IsNull::No)
    }
}

impl Type<Postgres> for Holder {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_name("record")
    }
}

impl Encode<'_, Postgres> for Holder {
    fn produces(&self) -> Option<PgTypeInfo> {
        Some(PgTypeInfo::with_name(self.composite))
    }

    fn encode_by_ref(
        &self,
        buf: &mut PgArgumentBuffer,
    ) -> std::result::Result<IsNull, BoxDynError> {
        let mut record = PgRecordEncoder::new(buf);
        record.encode(Ready(self.field))?;
        record.finish();
        Ok(IsNull::No)
    }
}

/// A new plain SQLx connection with the profile's search path, which names
/// the case schema. Which type names SQLx caches depends on it: regtype output
/// is qualified only for a type outside the path, so the controls must not
/// inherit the login's.
async fn control(fixture: &Fixture, schema: &str) -> Result<PgConnection> {
    let mut plain = bounded(fixture.pool.acquire()).await??.detach();
    let path = format!("SET search_path TO {schema}, pg_temp");
    bounded(sqlx::raw_sql(AssertSqlSafe(path)).execute(&mut plain)).await??;
    Ok(plain)
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_resolves_types_nested_in_arguments_between_parse_and_bind() -> Result {
    let fixture = fixture().await?;
    let mut schema = CaseSchema::new(&fixture);
    let field = schema.object("decision_state");
    let composite = schema.object("decision_holder");
    let (cleanup, database) = match profiled_on(&fixture, schema.name()) {
        Ok(owned) => owned,
        Err(error) => return fixture.finish(Err(error)).await,
    };
    let body = caught(async {
        schema.create().await?;
        schema
            .run(format!(
                "CREATE TYPE {field} AS ENUM ('ready'); CREATE TYPE {composite} AS (state {field})"
            ))
            .await?;
        let holder = Holder {
            composite: composite.clone().leak(),
            field: field.clone().leak(),
        };
        let select = "SELECT ($1).state::text";
        // Plain SQLx on a new connection with an unnamed statement: the lookup
        // between Parse and Bind destroys the statement before Bind.
        let mut plain = control(&fixture, schema.name()).await?;
        let unnamed = bounded(
            sqlx::query_scalar::<_, String>(select)
                .bind(holder)
                .persistent(false)
                .fetch_one(&mut plain),
        )
        .await?;
        drop(plain);
        let code = unnamed.err().and_then(|error| {
            let database = error.as_database_error()?;
            database.code().map(|code| code.into_owned())
        });
        require!(
            code.as_deref() == Some("26000"),
            "SQLx looks the nested type up between Parse and Bind"
        )?;
        // Control: the field's unqualified name is what the composite's lookup
        // cached, so no lookup runs there and the unnamed statement survives.
        let cached = Holder {
            composite: holder.composite,
            field: "decision_state",
        };
        let mut plain = control(&fixture, schema.name()).await?;
        let survived = bounded(
            sqlx::query_scalar::<_, String>(select)
                .bind(cached)
                .persistent(false)
                .fetch_one(&mut plain),
        )
        .await??;
        drop(plain);
        require!(
            survived == "ready",
            "without that lookup an unnamed statement runs"
        )?;
        // The read always names its statement, which survives that lookup.
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let state = PgDecisionRead::within(&database, owner.context(), BUDGET, "decision.nested")?
            .fetch_one(
                sqlx::query_scalar::<_, String>(select)
                    .bind(holder)
                    .persistent(false),
            )
            .await?;
        require!(
            state == "ready",
            "the read binds a type nested in a composite argument"
        )?;
        require!(database.pool().size() == 0, "nothing returned to the pool")?;
        Ok(())
    })
    .await;
    let closed = close(cleanup).await;
    let dropped = schema.remove().await;
    fixture
        .finish(combine(combine(body, closed), dropped))
        .await
}
