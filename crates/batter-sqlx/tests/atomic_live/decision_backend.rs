use super::support::{Fixture, Result, bounded, observe, require};
use sqlx::PgConnection;
pub(super) type DecisionFixture = Fixture<Backend>;

#[derive(Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub(super) struct Backend {
    pub(super) pid: i32,
    pub(super) started: i64,
}

pub(super) const IDENTITY: &str = "SELECT pid, (extract(epoch FROM backend_start) * 1000000)::bigint AS started \
     FROM pg_catalog.pg_stat_activity WHERE pid = pg_backend_pid()";
const PRESENT: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_activity \
     WHERE pid = $1 AND (extract(epoch FROM backend_start) * 1000000)::bigint = $2)";

pub(super) async fn gone(session: &mut PgConnection, backend: Backend) -> Result {
    observe("the case's control backend did not end", async || {
        let present: bool = sqlx::query_scalar(PRESENT)
            .bind(backend.pid)
            .bind(backend.started)
            .fetch_one(&mut *session)
            .await?;
        Ok((!present).then_some(()))
    })
    .await
}

pub(super) async fn last_statement_then_gone(
    observer: &mut PgConnection,
    backend: Backend,
    sql: &str,
) -> Result {
    let bytes: i32 = bounded(
        sqlx::query_scalar(
            "SELECT setting::int FROM pg_catalog.pg_settings WHERE name = 'track_activity_query_size'",
        )
        .fetch_one(&mut *observer),
    )
    .await??;
    let expected = &sql[..sql.floor_char_boundary(usize::try_from(bytes - 1)?)];
    let mut visible = 0_u32;
    observe("the retired session did not end", async || {
        let query: Option<String> = sqlx::query_scalar(
            "SELECT query FROM pg_catalog.pg_stat_activity WHERE pid = $1 \
                    AND (extract(epoch FROM backend_start) * 1000000)::bigint = $2",
        )
        .bind(backend.pid)
        .bind(backend.started)
        .fetch_optional(&mut *observer)
        .await?;
        let Some(query) = query else {
            return Ok(Some(()));
        };
        require!(
            query == expected,
            "the retired session ran nothing after its decision"
        )?;
        visible += 1;
        Ok(None)
    })
    .await?;
    eprintln!("decision_backend_ended visible_observations={visible}");
    Ok(())
}

pub(super) async fn check_reused_pid(observer: &mut PgConnection, live: Backend) -> Result {
    let earlier = Backend {
        started: live.started - 1,
        ..live
    };
    last_statement_then_gone(observer, earlier, "SELECT 'earlier'").await?;
    let mut pending = vec![earlier];
    wait_for_retired(observer, &mut pending).await?;
    require!(
        pending.is_empty(),
        "a reused PID leaves no pending retirement"
    )
}

pub(super) async fn waiting_backend(
    observer: &mut PgConnection,
    key: i64,
    excluded: &[Backend],
) -> Result<Backend> {
    observe("the decision did not reach the server lock", async || {
        let waiting: Vec<Backend> = sqlx::query_as(
            "SELECT pid, (extract(epoch FROM backend_start) * 1000000)::bigint AS started \
                 FROM pg_catalog.pg_locks JOIN pg_catalog.pg_stat_activity USING (pid) \
                 WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1 \
                 AND database = (SELECT oid FROM pg_catalog.pg_database \
                                 WHERE datname = pg_catalog.current_database()) \
                 AND classid::bigint = (($1::bigint >> 32) & 4294967295) \
                 AND objid::bigint = ($1::bigint & 4294967295)",
        )
        .bind(key)
        .fetch_all(&mut *observer)
        .await?;
        Ok(waiting
            .into_iter()
            .find(|backend| !excluded.contains(backend)))
    })
    .await
}

pub(super) async fn blocked(observer: &mut PgConnection, backend: Backend) -> Result {
    observe("backend did not reach server lock", async || {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM pg_catalog.pg_stat_activity WHERE pid = $1 \
             AND (extract(epoch FROM backend_start) * 1000000)::bigint = $2 AND wait_event_type = 'Lock')",
        ).bind(backend.pid).bind(backend.started).fetch_one(&mut *observer).await?;
        Ok(waiting.then_some(()))
    }).await
}

pub(super) async fn wait_for_retired(
    observer: &mut PgConnection,
    retired: &mut Vec<Backend>,
) -> Result {
    observe(
        "retired server sessions remained after unlock",
        async || {
            if !retired.is_empty() {
                let (pids, starts): (Vec<_>, Vec<_>) =
                    retired.iter().map(|backend| (backend.pid, backend.started)).unzip();
                *retired = sqlx::query_as(
                    "SELECT pending.pid, pending.started \
                     FROM unnest($1::int[], $2::bigint[]) AS pending(pid, started) \
                     JOIN pg_catalog.pg_stat_activity AS active ON active.pid = pending.pid \
                     AND (extract(epoch FROM active.backend_start) * 1000000)::bigint = pending.started",
                )
                .bind(&pids)
                .bind(&starts)
                .fetch_all(&mut *observer)
                .await?;
            }
            Ok(retired.is_empty().then_some(()))
        },
    )
    .await
}
