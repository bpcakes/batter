use super::policy::{Failure, Policy};
use super::*;
use batter_sqlx::{
    PgScopeLoss, PgSessionProfile, PgSessionTimeouts, PgTransactionError,
    run_atomic_profiled_fail_fast_with,
};

fn not_submitted_by_drift(error: Failure) {
    let Failure::NotSubmitted(evidence) = error else {
        panic!("profile drift never submitted COMMIT")
    };
    let PgScopeLoss::Transaction(cause) = evidence.cause() else {
        panic!("native profile cause retained")
    };
    assert!(matches!(**cause, PgTransactionError::Query(_)));
}

#[derive(Clone, Copy, Debug)]
enum Then {
    CallRejects,
    BodyCompletes,
    BodyRejects,
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn fail_fast_profile_checks_before_work_and_restores_rejected_changes() -> Result {
    let mut fixture = fixture().await?;
    let schema = format!("fast_profile_{}", fixture.key);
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
        )?
        .with_setting("app.tenant", "original")?;
        for then in [Then::CallRejects, Then::BodyCompletes, Then::BodyRejects] {
            let error = run_atomic_profiled_fail_fast_with(
                &fixture.pool,
                &profile,
                &Policy,
                async |mut scope| {
                    scope
                        .sql(async |sql| {
                            sqlx::query("SELECT set_config('app.tenant', 'changed', true)")
                                .execute(sql.executor())
                                .await?;
                            match then {
                                Then::CallRejects => Err(Failure::Rejected("restore settings")),
                                Then::BodyCompletes | Then::BodyRejects => Ok(()),
                            }
                        })
                        .await?;
                    match then {
                        Then::BodyRejects => Err(Failure::Rejected("rejected after drift")),
                        Then::CallRejects | Then::BodyCompletes => Ok(1),
                    }
                },
            )
            .await
            .unwrap_err();
            match then {
                Then::CallRejects => {
                    assert!(matches!(error, Failure::Rejected("restore settings")));
                }
                Then::BodyCompletes => not_submitted_by_drift(error),
                Then::BodyRejects => {
                    assert!(matches!(error, Failure::Rejected("rejected after drift")));
                }
            }
        }
        let error = run_atomic_profiled_fail_fast_with(
            &fixture.pool,
            &profile,
            &Policy,
            async |mut scope| {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema}")))
                    .execute(&mut fixture.observer)
                    .await?;
                super::validation::counted(
                    1,
                    scope.sql(async |_| {
                        panic!("external profile drift must prevent work");
                        #[expect(unreachable_code, reason = "names the return type")]
                        Ok(())
                    }),
                )
                .await?;
                Ok(2)
            },
        )
        .await
        .unwrap_err();
        not_submitted_by_drift(error);
        Ok(())
    }
    .await;
    let cleanup = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema}"
    )))
    .execute(&mut fixture.observer)
    .await
    .map(|_| ())
    .map_err(Into::into);
    fixture.finish(support::combine(body, cleanup)).await
}
