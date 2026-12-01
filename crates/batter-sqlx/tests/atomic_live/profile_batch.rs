use super::{
    fixture,
    support::{Result, bounded, combine, require},
    unwound,
    validation::counted,
};
use batter_sqlx::{PgSessionProfile, PgSessionTimeouts};
use sqlx::{Row, postgres::PgPoolOptions};
use std::time::Duration;

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn idle_acquisition_statement_count_is_bounded_with_custom_settings() -> Result {
    let fixture = fixture().await?;
    let body = async {
        let options = fixture.pool.connect_options();
        let login = options.get_username();
        for setting_count in [0, 1, 1700] {
            let mut profile = PgSessionProfile::new(
                login,
                login,
                vec!["public".into()],
                PgSessionTimeouts::disabled(),
            )?;
            for i in 0..setting_count {
                profile = profile.with_setting(format!("batch.value_{i}"), "retained")?;
            }
            let database = batter_sqlx::low_level::connect_profiled_pool_lazy(
                options.as_ref().clone(),
                profile,
                PgPoolOptions::new().max_connections(1),
            )?;
            let check = async {
                let mut connection = bounded(database.pool().acquire()).await??;
                let original: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *connection)
                    .await?;
                drop(connection);
                for _ in 0..2 {
                    // Exclude release normalization from acquisition accounting.
                    bounded(async {
                        while database.pool().num_idle() != 1 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await?;
                    let expected = if setting_count == 0 { 1 } else { 2 };
                    let mut connection =
                        counted(expected, bounded(database.pool().acquire())).await??;
                    let reused: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                        .fetch_one(&mut *connection)
                        .await?;
                    assert_eq!(
                        reused, original,
                        "must measure idle reuse, not replacement setup"
                    );
                    drop(connection);
                }
                Ok(())
            }
            .await;
            let close = bounded(database.pool().close()).await;
            combine(check, close)?;
        }
        Ok(())
    }
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn batched_profiles_preserve_large_declarations_and_statement_count() -> Result {
    let fixture = fixture().await?;
    let body = async {
        let login = fixture.pool.connect_options().get_username().to_owned();
        let mut profile = PgSessionProfile::new(
            &login,
            &login,
            vec!["public".into()],
            PgSessionTimeouts::disabled(),
        )?;
        let mut connection = fixture.pool.acquire().await?;
        // Cross the previous 1664-target limit. Every value is checked,
        // including quotes and SQL-looking content passed as data.
        let names: Vec<_> = (0..1700).map(|i| format!("batch.value_{i}")).collect();
        let values: Vec<_> = (0..1700)
            .map(|i| format!("value '{i}'; SELECT 1 --"))
            .collect();
        for (name, value) in names.iter().zip(&values) {
            profile = profile.with_setting(name, value)?;
        }
        counted(5, profile.reset_and_apply(&mut connection)).await?;
        let actual: Vec<String> = sqlx::query_scalar(
            "SELECT current_setting(name) FROM unnest($1::text[]) \
             WITH ORDINALITY AS settings(name, position) ORDER BY position",
        )
        .bind(&names)
        .fetch_all(&mut *connection)
        .await?;
        assert_eq!(actual, values);
        Ok(())
    }
    .await;
    fixture.finish(body).await
}

// Every profiled validation runs the observation, so its result must not grow
// with the declarations beyond one row per setting: the session facts come
// once, in a facts row after the continuity row, and each detail row carries
// only its setting; with the gate closed only the continuity row comes back.
#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profile_observation_returns_its_session_facts_once() -> Result {
    let fixture = fixture().await?;
    let body = unwound(async {
        let mut connection = fixture.pool.acquire().await?;
        let settings = vec!["search_path", "row_security", "timezone"];
        let observe = async |connection: &mut sqlx::PgConnection, gate: bool| {
            sqlx::query(include_str!("../../src/profile/validation.sql"))
                .bind(vec!["public"])
                .bind(vec!["lock_timeout"])
                .bind(&settings)
                .bind(gate)
                .fetch_all(connection)
                .await
        };
        // A closed gate returns the continuity row alone: no profile fact is
        // evaluated or sent.
        let closed = observe(&mut connection, false).await?;
        require!(closed.len() == 1, "only the continuity row")?;
        require!(
            closed[0].try_get::<i64, _>("part")? == 0
                && closed[0]
                    .try_get::<Option<String>, _>("isolation")?
                    .is_some()
                && closed[0].try_get::<Option<String>, _>("path")?.is_none(),
            "the continuity row holds no profile fact"
        )?;
        let rows = observe(&mut connection, true).await?;
        let [continuity, facts, details @ ..] = rows.as_slice() else {
            return Err("a continuity row and a facts row".into());
        };
        require!(
            details.len() == settings.len(),
            "one detail row per declared setting"
        )?;
        require!(
            continuity.try_get::<i64, _>("part")? == 0
                && continuity.try_get::<Option<String>, _>("path")?.is_none(),
            "the continuity row comes first and holds no profile fact"
        )?;
        require!(
            facts.try_get::<i64, _>("part")? == 1
                && facts.try_get::<Option<String>, _>("path")?.is_some()
                && facts.try_get::<Option<String>, _>("isolation")?.is_none()
                && facts
                    .try_get::<Option<i64>, _>("setting_position")?
                    .is_none(),
            "the facts row carries the session facts once and no setting"
        )?;
        for (index, row) in details.iter().enumerate() {
            require!(
                row.try_get::<i64, _>("part")? == 2
                    && row.try_get::<Option<String>, _>("path")?.is_none()
                    && row.try_get::<Option<Vec<bool>>, _>("schemas")?.is_none()
                    && row.try_get::<Option<Vec<i64>>, _>("timeouts")?.is_none(),
                "a detail row repeats no session fact"
            )?;
            require!(
                row.try_get::<i64, _>("setting_position")? == i64::try_from(index + 1)?,
                "detail rows follow the declaration order"
            )?;
        }
        Ok(())
    })
    .await;
    fixture.finish(body).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn profile_timeout_display_units_preserve_exact_milliseconds() -> Result {
    let fixture = fixture().await?;
    let body = async {
        let login = fixture.pool.connect_options().get_username().to_owned();
        let mut connection = fixture.pool.acquire().await?;
        for (millis, displayed) in [
            (0, "0"),
            (999, "999ms"),
            (1000, "1s"),
            (60_000, "1min"),
            (3_600_000, "1h"),
            (86_400_000, "1d"),
            (i32::MAX as u64, "2147483647ms"),
        ] {
            let duration = Duration::from_millis(millis);
            // Keep the total/idle limits disabled so this representation test
            // does not depend on completing a transaction within a tiny limit.
            let timeouts =
                PgSessionTimeouts::new(Duration::ZERO, duration, Duration::ZERO, Duration::ZERO)?;
            let profile = PgSessionProfile::new(&login, &login, vec!["public".into()], timeouts)?;
            profile.reset_and_apply(&mut connection).await?;
            let rendered: String = sqlx::query_scalar("SELECT current_setting('lock_timeout')")
                .fetch_one(&mut *connection)
                .await?;
            assert_eq!(rendered, displayed);
            for style in ["postgres", "postgres_verbose", "sql_standard", "iso_8601"] {
                sqlx::query("SELECT set_config('intervalstyle', $1, false)")
                    .bind(style)
                    .execute(&mut *connection)
                    .await?;
                // Exercise the production conversion, including all declared
                // timeout slots, so it cannot diverge from a test-only replica.
                let rows = sqlx::query(include_str!("../../src/profile/validation.sql"))
                    .bind(vec!["public"])
                    .bind(vec![
                        "statement_timeout",
                        "lock_timeout",
                        "idle_in_transaction_session_timeout",
                        "transaction_timeout",
                    ])
                    .bind(Vec::<String>::new())
                    .bind(true)
                    .fetch_all(&mut *connection)
                    .await?;
                // The facts row follows the continuity row.
                let observed = rows.get(1).ok_or("no facts row")?;
                let timeouts: Vec<Option<i64>> = observed.try_get("timeouts")?;
                assert_eq!(
                    timeouts,
                    vec![Some(0), Some(millis as i64), Some(0), Some(0)],
                    "{style}"
                );
            }
        }
        Ok(())
    }
    .await;
    fixture.finish(body).await
}
