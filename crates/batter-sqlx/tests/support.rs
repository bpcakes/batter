macro_rules! require {
    ($condition:expr, $message:expr $(,)?) => {{
        let condition: bool = $condition;
        let message = $message;
        condition
            .then_some(())
            .ok_or_else(|| batter_core::BoxError::from(std::io::Error::other(message)))
    }};
}
use batter_core::BoxError;
use batter_test_support::TestFailure;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgPoolOptions};
use std::{future::Future, time::Duration};
use tokio::time::{Instant, sleep, timeout};
#[path = "support/observation.rs"]
mod observation;

pub type Result<T = ()> = std::result::Result<T, BoxError>;
pub const LOCAL: Duration = Duration::from_secs(2);
pub const OBSERVE: Duration = Duration::from_secs(5);

pub(crate) use require;

pub async fn bounded<T>(future: impl Future<Output = T>) -> Result<T> {
    let started = Instant::now();
    let value = timeout(LOCAL, future)
        .await
        .map_err(|_| std::io::Error::other("local operation exceeded two-second budget"))?;
    // Tokio polls the inner future before checking its timeout. A late ready
    // result must not establish completion within the declared local budget.
    require!(
        started.elapsed() <= LOCAL,
        "local completion exceeded two-second budget",
    )?;
    Ok(value)
}

/// Poll within one observation window. Each sample also has the local query
/// bound. Tokio may poll ready work at expiry, so check the clock both before
/// starting a sample and before accepting its evidence.
pub async fn observe<T>(
    expired: &'static str,
    mut sample: impl AsyncFnMut() -> Result<Option<T>>,
) -> Result<T> {
    let deadline = Instant::now() + OBSERVE;
    observation::before(deadline, async {
        loop {
            require!(Instant::now() < deadline, expired)?;
            let evidence = bounded(sample()).await??;
            if let Some(value) = evidence {
                return Ok(value);
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .ok_or_else(|| std::io::Error::other(expired))?
}

// No provisioning: two native control connections and one one-slot pool in an
// externally supplied disposable database. Session locks require no schema DDL.
pub struct Fixture<T = i32> {
    pub pool: PgPool,
    pub observer: PgConnection,
    blocker: PgConnection,
    pub key: i64,
    pub retired: Vec<T>,
}

pub fn live_url(name: &str, missing_message: &str) -> Result<String> {
    require!(
        std::env::var_os("PGHOSTADDR").is_none(),
        "unset PGHOSTADDR before running live PostgreSQL suites",
    )?;
    Ok(std::env::var(name).map_err(|_| std::io::Error::other(missing_message))?)
}

impl<T> Fixture<T> {
    pub async fn new() -> Result<Self> {
        let url = live_url("DATABASE_URL", "live checks require DATABASE_URL")?;
        let mut blocker = bounded(PgConnection::connect(&url)).await??;
        let observer = bounded(PgConnection::connect(&url)).await??;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .acquire_timeout(LOCAL)
            .connect_lazy(&url)?;
        let pid: i32 =
            bounded(sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut blocker))
                .await??;
        let key = (i64::from(pid) << 32) | 0x42545452;
        bounded(
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(key)
                .execute(&mut blocker),
        )
        .await??;
        Ok(Self {
            pool,
            observer,
            blocker,
            key,
            retired: Vec::new(),
        })
    }

    pub async fn finish_with(
        mut self,
        body: Result,
        wait_for_retired: impl AsyncFnOnce(&mut PgConnection, &mut Vec<T>) -> Result,
    ) -> Result {
        // Drive each cleanup even if a preceding one failed; retain both causes.
        let unlock =
            bounded(sqlx::query("SELECT pg_advisory_unlock_all()").execute(&mut self.blocker))
                .await
                .and_then(|result| result.map(|_| ()).map_err(Into::into));
        let blocker_close = bounded(self.blocker.close())
            .await
            .and_then(|result| result.map_err(Into::into));
        // Closing the blocker also releases its locks if the unlock query failed.
        // The ordinary-return control still owns pool-accounted sessions; close
        // those after unlock before waiting for their independent disappearance.
        let pool_close = bounded(self.pool.close()).await;
        let count = self.retired.len();
        let disappeared = wait_for_retired(&mut self.observer, &mut self.retired).await;
        if disappeared.is_ok() {
            eprintln!("retired_sessions_disappeared count={count}");
        }
        let observer_close = bounded(self.observer.close())
            .await
            .and_then(|result| result.map_err(Into::into));
        let cleanup = combine(
            combine(
                combine(combine(unlock, blocker_close), disappeared),
                pool_close,
            ),
            observer_close,
        );
        combine(body, cleanup)
    }
}

impl Fixture {
    pub async fn blocked(&mut self, pid: i32) -> Result {
        observe("backend did not reach server lock", async || {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND wait_event_type = 'Lock')"
            ).bind(pid).fetch_one(&mut self.observer).await?;
            Ok(blocked.then_some(()))
        }).await
    }

    pub async fn replacement_and_close(&mut self) -> Result {
        let pid: i32 =
            bounded(sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&self.pool)).await??;
        require!(!self.retired.contains(&pid), "retired backend was reused")?;
        bounded(self.pool.close()).await?;
        require!(
            self.pool.size() == 0 && self.pool.is_closed(),
            "pool close did not release local accounting",
        )?;
        for pid in self.retired.clone() {
            self.blocked(pid).await?;
        }
        eprintln!(
            "local_close_before_unlock retired_backend_count={}",
            self.retired.len()
        );
        Ok(())
    }

    pub async fn finish(self, body: Result) -> Result {
        self.finish_with(body, async |observer, retired| {
            observe(
                "retired server sessions remained after unlock",
                async || {
                    let count: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_stat_activity WHERE pid = ANY($1)",
                    )
                    .bind(&*retired)
                    .fetch_one(&mut *observer)
                    .await?;
                    Ok((count == 0).then_some(()))
                },
            )
            .await
        })
        .await
    }
}

pub fn combine(body: Result, cleanup: Result) -> Result {
    batter_test_support::finish(body.map_err(Cause), cleanup.map_err(Cause))
        .map_err(|error| Box::new(error) as BoxError)
}

/// What each step of a live decision case returned, kept apart until they are
/// combined. The runner in `atomic_live/decision_schema.rs` fills it; the
/// offline target tests the combination.
#[allow(
    dead_code,
    reason = "shared support; only the live decision runner and the offline target use step results"
)]
pub struct Steps {
    /// The body's result, or the failure that kept it from running: the
    /// profile or the schema's creation.
    pub body: Result,
    /// Closing the profiled pool. Nothing to close when the profile failed.
    pub closed: Result,
    /// Removing the case schema. Nothing to remove when none was created.
    pub removed: Result,
}

#[allow(
    dead_code,
    reason = "shared support; only the live decision runner and the offline target use step results"
)]
impl Steps {
    /// Every step's result, combined so that none is lost.
    pub fn combined(self) -> Result {
        combine(combine(self.body, self.closed), self.removed)
    }
}

/// Every error a combined result holds, in the order it was combined: each
/// side of a combination is walked, and anything else is one error.
#[allow(
    dead_code,
    reason = "shared support; only the offline target reads a combination"
)]
pub fn errors(error: &BoxError) -> Vec<&(dyn std::error::Error + 'static)> {
    let mut found = Vec::new();
    gather(error.as_ref(), &mut found);
    found
}

#[allow(
    dead_code,
    reason = "shared support; only the offline target reads a combination"
)]
fn gather<'a>(
    error: &'a (dyn std::error::Error + 'static),
    found: &mut Vec<&'a (dyn std::error::Error + 'static)>,
) {
    match error.downcast_ref::<TestFailure<Cause, Cause>>() {
        Some(TestFailure::Body(side) | TestFailure::Cleanup(side)) => gather(&*side.0, found),
        Some(TestFailure::Both { body, cleanup }) => {
            gather(&*body.0, found);
            gather(&*cleanup.0, found);
        }
        None => found.push(error),
    }
}

struct Cause(BoxError);

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Test-owned assertion messages are safe; native causes remain internal.
        if let Some(error) = self.0.downcast_ref::<std::io::Error>() {
            write!(f, "{error}")
        } else {
            f.write_str("live test cause retained")
        }
    }
}
impl std::fmt::Debug for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for Cause {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}
