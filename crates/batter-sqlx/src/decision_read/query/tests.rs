use super::*;
use crate::{
    PgDecisionError, PgDecisionRead, PgSessionProfile, PgSessionTimeouts,
    decision_read::bind::EncodedArguments, low_level,
};
use batter_core::operation::OperationOwner;
use sqlx::{Arguments, error::BoxDynError};
use std::{error::Error, time::Duration};

struct FailingBind(&'static str);

impl crate::decision_read::bind::private::Sealed for FailingBind {
    fn encode_oid_bound(&self, _: &mut EncodedArguments) -> Result<(), BoxDynError> {
        Err(self.0.into())
    }
}

impl PgDecisionBind for FailingBind {}

fn assert_encode_message(result: Result<PgArguments, sqlx::Error>, expected: &str) {
    let error = result.expect_err("encode failure must be retained");
    let sqlx::Error::Encode(source) = error else {
        panic!("expected Encode variant, got {error:?}");
    };
    assert_eq!(source.to_string(), expected);
}

#[test]
fn query_constructors_do_not_capture_borrowed_sql_lifetime() {
    #[derive(Clone, Copy)]
    enum Relation {
        Requests,
    }
    impl Relation {
        const fn sql_name(self) -> &'static str {
            match self {
                Self::Requests => "public.requests",
            }
        }
    }

    fn build_unmapped(relation: Relation) -> PgDecisionQuery {
        let sql = format!("SELECT 1 FROM {}", relation.sql_name());
        PgDecisionQuery::new(sqlx::AssertSqlSafe(sql.as_str()))
    }

    fn build_scalar(relation: Relation) -> PgDecisionQuery<PgDecisionScalar<i64>> {
        let sql = format!("SELECT id FROM {}", relation.sql_name());
        PgDecisionQuery::scalar::<i64>(sqlx::AssertSqlSafe(sql.as_str()))
    }

    fn build_column(relation: Relation) -> PgDecisionQuery<PgDecisionColumn<i64>> {
        let sql = format!("SELECT id FROM {}", relation.sql_name());
        PgDecisionQuery::column::<i64>(sqlx::AssertSqlSafe(sql.as_str()), "id")
    }

    let (unmapped_sql, _, ()) = build_unmapped(Relation::Requests).into_parts();
    let (scalar_sql, _, _) = build_scalar(Relation::Requests).into_parts();
    let (column_sql, _, _) = build_column(Relation::Requests).into_parts();
    assert_eq!(unmapped_sql.as_str(), "SELECT 1 FROM public.requests");
    assert_eq!(scalar_sql.as_str(), "SELECT id FROM public.requests");
    assert_eq!(column_sql.as_str(), "SELECT id FROM public.requests");
}

#[test]
fn bind_retains_first_encoder_and_overflow_failures_and_redacts_debug() {
    let encoder_failed = PgDecisionQuery::new("SELECT $1, $2, $3")
        .bind(FailingBind("first-secret-marker"))
        .bind(FailingBind("second-marker"))
        .bind(42_i64);
    assert_eq!(format!("{encoder_failed:?}"), "PgDecisionQuery");
    let (_, result, ()) = encoder_failed.into_parts();
    assert_encode_message(result, "first-secret-marker");

    let at_limit =
        (0..usize::from(u16::MAX)).fold(PgDecisionQuery::new("SELECT 1"), |q, _| q.bind(1_i16));
    let (_, ok_at_limit, ()) = at_limit.into_parts();
    assert_eq!(
        ok_at_limit.expect("65535 parameters must succeed").len(),
        usize::from(u16::MAX)
    );

    let overflow = (0..=usize::from(u16::MAX))
        .fold(PgDecisionQuery::new("SELECT 1"), |q, _| q.bind(1_i16))
        .bind(FailingBind("later-encoder-error"));
    assert_eq!(format!("{overflow:?}"), "PgDecisionQuery");
    let (_, result, ()) = overflow.into_parts();
    assert_encode_message(
        result,
        "PostgreSQL prepared statements support at most 65535 parameters",
    );
}

#[tokio::test]
async fn failing_bind_and_overflow_report_arguments_on_all_four_methods_without_acquiring() {
    let profile = PgSessionProfile::new(
        "login",
        "login",
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .expect("profile");
    let database = low_level::connect_profiled_pool_lazy(
        "postgres://login@127.0.0.1:1/unused".parse().expect("url"),
        profile,
        sqlx::postgres::PgPoolOptions::new().min_connections(0),
    )
    .expect("lazy pool");
    let owner = OperationOwner::new(Duration::from_secs(5)).expect("owner");
    let read = || {
        PgDecisionRead::within(
            &database,
            owner.context(),
            Duration::from_secs(1),
            "decision.args",
        )
        .expect("within")
    };
    let failing_scalar = || {
        PgDecisionQuery::scalar::<i64>("SELECT $1, $2")
            .bind(FailingBind("first-secret-marker"))
            .bind(FailingBind("second-marker"))
    };
    let failing_exec = PgDecisionQuery::new("SELECT $1, $2")
        .bind(FailingBind("first-secret-marker"))
        .bind(42_i64);

    let outcomes = [
        read().fetch_one(failing_scalar()).await.err(),
        read().fetch_optional(failing_scalar()).await.err(),
        read().fetch_all(failing_scalar()).await.err(),
        read().execute(failing_exec).await.err(),
    ];
    for outcome in outcomes {
        let error = outcome.expect("failing bind must fail before acquisition");
        let formatted = format!("{error} {error:?}");
        assert!(
            !formatted.contains("first-secret-marker"),
            "diagnostics must redact encode payload: {formatted}"
        );
        assert_eq!(
            error.to_string(),
            "PostgreSQL decision read could not encode its arguments; nothing was sent"
        );
        assert!(error.source().is_some(), "source must retain SqlxFailure");
        let PgDecisionError::Arguments(failure) = error else {
            panic!("expected Arguments, got {error:?}");
        };
        let sqlx::Error::Encode(cause) = failure.native() else {
            panic!("expected Encode cause, got {:?}", failure.native());
        };
        assert_eq!(cause.to_string(), "first-secret-marker");
    }

    let overflow =
        (0..=usize::from(u16::MAX)).fold(PgDecisionQuery::new("SELECT 1"), |q, _| q.bind(1_i16));
    let overflow_err = read()
        .execute(overflow)
        .await
        .expect_err("count overflow must fail before acquisition");
    assert!(matches!(overflow_err, PgDecisionError::Arguments(_)));
    assert_eq!(database.pool().size(), 0, "must never acquire");
}

#[test]
fn checked_args_dismantles_deep_owned_json_immediately_before_later_early_return() {
    let handle = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let mut deep = serde_json::Value::Null;
            for _ in 0..100_000 {
                deep = serde_json::Value::Array(vec![deep]);
            }
            let result: Result<(), &'static str> = (|| {
                let mut args = crate::low_level::__decision_query::CheckedArgs::new();
                let _witness = args.bind(deep);
                let _second: i64 = Err("later argument failed")?;
                Ok(())
            })();
            assert_eq!(result, Err("later argument failed"));
        })
        .expect("spawn 256 KiB stack test thread");
    handle.join().expect("thread must not overflow stack");
}
