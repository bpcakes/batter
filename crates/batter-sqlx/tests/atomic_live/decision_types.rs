//! Live PostgreSQL verification of OID-bound `PgDecisionQuery` parameters
//! (without catalog type-name lookups) and strict `MultipleRows` refusal on
//! `fetch_one` and `fetch_optional`.
use super::{
    decision_read::{acquisition, profiled_on, statements},
    decision_schema::decision_case,
    support::{Result, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgDecisionError, PgDecisionQuery, PgDecisionRead};
use std::time::Duration;
use uuid::Uuid;

const BUDGET: Duration = Duration::from_secs(5);

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_binds_builtin_oids_and_fails_closed_on_multiple_rows() -> Result {
    decision_case(profiled_on, async |_, _, database| {
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let acquired = acquisition(database.pool()).await?;

        let id = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        let ids = [id];
        let local = String::from("ready");
        let opt_owned = Some(local.clone());
        let opt_cow = Some(std::borrow::Cow::Borrowed(local.as_str()));
        let local_tags = vec![local.as_str(), "steady"];
        let sql = "SELECT $1 AND $2 = 2::smallint AND $3 = 3 AND $4 = 4::bigint \
                   AND $5 > 1.0::real AND $6 > 2.0::double precision AND $7 = 'ready' \
                   AND octet_length($8) = 3 AND $9 = ANY($11) AND $10 IS NULL \
                   AND cardinality($12) = 2 AND $13 = 'ready' AND $14 = 'ready' \
                   AND $15 = ARRAY['ready', 'steady'] AND $16 = 'ready'";
        let query = PgDecisionQuery::scalar::<bool>(sql)
            .bind(true)
            .bind(2_i16)
            .bind(3_i32)
            .bind(4_i64)
            .bind(1.5_f32)
            .bind(2.5_f64)
            .bind("ready")
            .bind(&b"abc"[..])
            .bind(id)
            .bind(None::<i64>)
            .bind(&ids[..])
            .bind(vec![10_i64, 20])
            .bind(&opt_owned)
            .bind(&opt_cow)
            .bind(&local_tags)
            .bind(Some(local.as_str()));

        let read = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.oids")?;
        let (matched, executed) = statements(read.fetch_one(query)).await;
        require!(matched?, "all OID-bound parameters decoded as expected")?;
        require!(
            matches!(executed.split_last(), Some((last, before))
                if last == sql && before == acquired.as_slice()),
            "OID-bound parameters ran zero catalog lookup queries around the statement"
        )?;
        require!(database.pool().size() == 0, "retired after OID-bound read")?;

        let multi = "SELECT x FROM unnest($1::bigint[]) AS x ORDER BY x";
        let one_err = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.one")?
            .fetch_one(PgDecisionQuery::scalar::<i64>(multi).bind(vec![10_i64, 20]))
            .await;
        require!(
            matches!(one_err, Err(PgDecisionError::MultipleRows)),
            "fetch_one fails closed on >1 row"
        )?;
        require!(database.pool().size() == 0, "retired after MultipleRows")?;

        let opt_err = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.opt")?
            .fetch_optional(PgDecisionQuery::scalar::<i64>(multi).bind(vec![10_i64, 20]))
            .await;
        require!(
            matches!(opt_err, Err(PgDecisionError::MultipleRows)),
            "fetch_optional fails closed on >1 row"
        )?;
        require!(database.pool().size() == 0, "retired after MultipleRows")?;

        let all = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.all")?
            .fetch_all(PgDecisionQuery::scalar::<i64>(multi).bind(vec![10_i64, 20]))
            .await?;
        require!(all == [10, 20], "fetch_all returns both rows in order")?;
        require!(database.pool().size() == 0, "retired after fetch_all")?;
        Ok(())
    })
    .await
}
