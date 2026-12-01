//! A decision read that binds a custom type nested in an argument. SQLx looks
//! up a type declared by name inside a composite or array argument between
//! Parse and Bind, with a simple query, on every execution. The read's named
//! statement survives that lookup; an unnamed one would not.
use super::{
    decision_objects::{Created, Kind, Object},
    decision_read::{close, profiled},
    fixture,
    support::{Result, bounded, combine, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::PgDecisionRead;
use sqlx::{
    Encode, Postgres, Type,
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

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_resolves_types_nested_in_arguments_between_parse_and_bind() -> Result {
    let mut fixture = fixture().await?;
    let field = format!("public.batter_decision_state_{}", fixture.key);
    let composite = format!("public.batter_decision_holder_{}", fixture.key);
    let (cleanup, database) = match profiled(&fixture) {
        Ok(owned) => owned,
        Err(error) => return fixture.finish(Err(error)).await,
    };
    let mut created = Created::default();
    let body = async {
        let object = Object::new(Kind::Type, &field);
        created
            .create(&mut fixture.observer, object, "AS ENUM ('ready')")
            .await?;
        let object = Object::new(Kind::Type, &composite);
        let fields = format!("AS (state {field})");
        created
            .create(&mut fixture.observer, object, &fields)
            .await?;
        let holder = Holder {
            composite: composite.clone().leak(),
            field: field.clone().leak(),
        };
        let select = "SELECT ($1).state::text";
        // Plain SQLx on a new connection with an unnamed statement: the lookup
        // between Parse and Bind destroys the statement before Bind.
        let mut plain = bounded(fixture.pool.acquire()).await??.detach();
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
            field: format!("batter_decision_state_{}", fixture.key).leak(),
        };
        let mut plain = bounded(fixture.pool.acquire()).await??.detach();
        let control = bounded(
            sqlx::query_scalar::<_, String>(select)
                .bind(cached)
                .persistent(false)
                .fetch_one(&mut plain),
        )
        .await??;
        drop(plain);
        require!(
            control == "ready",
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
    }
    .await;
    let closed = close(cleanup).await;
    let dropped = created.remove(&mut fixture.observer).await;
    fixture
        .finish(combine(combine(body, closed), dropped))
        .await
}
