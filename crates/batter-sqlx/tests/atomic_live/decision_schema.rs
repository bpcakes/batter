//! The schema a live decision case creates its objects in, and the runner that
//! owns every live decision case's lifecycle.
//!
//! Every live decision case runs through [`decision_case`]. The runner builds
//! the case's profiled pool from a profile the case chooses: one whose search
//! path is the case schema, or the `public` path for a case that names nothing
//! unqualified. It gives the body the created schema, the fixture and that
//! pool. Whatever the body does, even if it panics, the runner then closes the
//! pool, tears the schema down and finishes the fixture, combining every
//! result. A case that creates nothing still gets a schema, which costs two
//! statements. No case orders or skips those steps itself, and only the runner
//! can create or remove a schema.
//!
//! This fixture is test infrastructure. Its teardown and abandonment behaviour
//! has no live tests of its own and is unverified. The decision cases exercise
//! its success path on every run, and an offline test checks that combining
//! the steps' results keeps every error. What follows describes what the code
//! does; the boundary below is all it promises.
//!
//! Each schema is named `batter_decision_<UUID v4>` in the test process, and a
//! case creates every persistent object there, never in `public`. Teardown is
//! one `DROP SCHEMA <name> CASCADE`. Inside a namespace that no other session
//! knows, what CASCADE removes is the case's own objects and what PostgreSQL
//! created with them.
//!
//! Statements run on one control connection within the shared local bound.
//! From the moment a statement is sent, the connection counts as abandoned
//! until the server answers within the bound, with success or with an
//! ERROR-severity refusal, after which the session continues. A statement the
//! fixture gives up on, a call dropped before its answer, a FATAL response and
//! a client-side error therefore all leave it abandoned. An abandoned
//! connection is never used again. It stays open, so its backend's PID cannot
//! be reused, until teardown has terminated that backend and seen it gone. The
//! backend is identified by the PID and start time recorded at connect.
//! Teardown then drops the schema on a fresh connection, so no late response is
//! read, mistaken for another statement's or lost by a later step. Both
//! connections disable the server timeouts a login may set by default, so only
//! the local bound decides when the fixture gives up on them. These rules cover
//! only the connections the case schema opens itself: its control connection
//! and its teardown connection. The support fixture's blocker and observer are
//! shared base support, whose behaviour this change does not alter.
//!
//! The boundary:
//! - The live suite runs in a disposable database that only the suite uses.
//! - A case never drops an object outside its own schema, except dependents
//!   created as described in the next point, and it attempts teardown on every
//!   path. A temporary table belongs to the session that created it, not to
//!   the schema: PostgreSQL drops it when that session ends.
//! - It does not defend against a session that looks a case's schema up in the
//!   catalogs and alters it or makes its own objects depend on it; CASCADE
//!   drops such dependents wherever they are.
//! - When the fixture gives up on a statement, the case fails with the budget
//!   error. What the server reported afterwards is not collected.
//! - If teardown itself fails, its error is in the result, and the schema may
//!   remain in the disposable database.
use super::{
    decision_read::close,
    fixture,
    support::{Fixture, OBSERVE, Result, bounded, combine, errors, require},
};
use batter_core::{BoxError, cleanup::CleanupStack};
use batter_sqlx::PgProfiledPool;
use futures_util::FutureExt;
use sqlx::{
    AssertSqlSafe, Connection, PgConnection,
    postgres::{PgConnectOptions, PgDatabaseError, PgSeverity},
};
use std::{future::Future, panic::AssertUnwindSafe, time::Duration};
use tokio::time::Instant;

/// Server timeouts a login may set by default, disabled on a session so that
/// only the local bound ends a wait.
const UNTIMED: &str = "SET statement_timeout = 0; SET lock_timeout = 0; \
     SET idle_in_transaction_session_timeout = 0; SET transaction_timeout = 0; \
     SET idle_session_timeout = 0";

/// The refusal of a statement on a connection the fixture abandoned.
const ABANDONED: &str = "the fixture abandoned the case's connection";

/// The error a panicking case body becomes; its payload is dropped unread.
const PANICKED: &str = "the case body panicked";

/// A backend's PID and start time in microseconds: a later backend that
/// reuses the PID has another start time.
const IDENTITY: &str = "SELECT pid, (extract(epoch FROM backend_start) * 1000000)::bigint \
     FROM pg_catalog.pg_stat_activity WHERE pid = pg_backend_pid()";
const TERMINATE: &str = "SELECT pg_terminate_backend(pid) FROM pg_catalog.pg_stat_activity \
     WHERE pid = $1 AND (extract(epoch FROM backend_start) * 1000000)::bigint = $2";
const PRESENT: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_activity \
     WHERE pid = $1 AND (extract(epoch FROM backend_start) * 1000000)::bigint = $2)";

/// Run one live decision case. `profile` builds its profiled pool from the
/// fixture and the case schema's name. `body` gets the created schema, the
/// fixture and that pool. Afterwards, whatever the body did, the pool is
/// closed, the schema torn down and the fixture finished, and every result is
/// combined.
pub(super) async fn decision_case(
    profile: impl FnOnce(&Fixture, &str) -> Result<(CleanupStack, PgProfiledPool)>,
    body: impl AsyncFnOnce(&mut CaseSchema, &mut Fixture, &PgProfiledPool) -> Result,
) -> Result {
    let mut fixture = fixture().await?;
    let steps = steps(&mut fixture, profile, body).await;
    fixture.finish(steps.combined()).await
}

/// What each step of a decision case returned, kept apart until they are
/// combined.
struct Steps {
    /// The body's result, or the failure that kept it from running: the
    /// profile or the schema's creation.
    body: Result,
    /// Closing the profiled pool. Nothing to close when the profile failed.
    closed: Result,
    /// Removing the case schema. Nothing to remove when none was created.
    removed: Result,
}

impl Steps {
    fn combined(self) -> Result {
        combine(combine(self.body, self.closed), self.removed)
    }
}

/// The steps of a decision case, in the only order they run: build the pool,
/// create the schema, run the body (a panic becomes an error), close the pool
/// and remove the schema.
async fn steps(
    fixture: &mut Fixture,
    profile: impl FnOnce(&Fixture, &str) -> Result<(CleanupStack, PgProfiledPool)>,
    body: impl AsyncFnOnce(&mut CaseSchema, &mut Fixture, &PgProfiledPool) -> Result,
) -> Steps {
    let mut schema = CaseSchema::new(fixture);
    let (cleanup, database) = match profile(fixture, &schema.name) {
        Ok(owned) => owned,
        Err(error) => {
            return Steps {
                body: Err(error),
                closed: Ok(()),
                removed: Ok(()),
            };
        }
    };
    let body = caught(async {
        schema.create().await?;
        body(&mut schema, fixture, &database).await
    })
    .await;
    let closed = close(cleanup).await;
    let removed = schema.remove().await;
    Steps {
        body,
        closed,
        removed,
    }
}

/// The backend behind a control connection, as recorded at connect.
#[derive(Clone, Copy)]
struct Backend {
    pid: i32,
    started: i64,
}

/// What the case has established about its schema.
enum State {
    /// CREATE SCHEMA was never sent, or the server refused it with an
    /// ERROR-severity response: nothing exists, and no connection is held.
    NotCreated,
    /// The control connection is open, its backend recorded; `phase` says
    /// what the server has answered on it.
    Open {
        control: PgConnection,
        backend: Backend,
        phase: Phase,
    },
}

/// What the server has answered on an open control connection.
enum Phase {
    /// CREATE SCHEMA was sent but neither acknowledged nor refused: it is in
    /// flight, was given up on, its call was dropped, or another error ended
    /// it. The schema may exist, and the connection is never used again.
    Unknown,
    /// The schema exists, and the server answered every statement since then
    /// within the bound, with success or an ERROR-severity refusal.
    Usable,
    /// The schema exists, but a statement on the connection got no such
    /// answer: it was given up on, its call was dropped first, or another
    /// error ended it. The connection is never used again.
    Abandoned,
}

/// What teardown knows about the schema's existence.
#[derive(Clone, Copy)]
enum Existence {
    Acknowledged,
    Possible,
}

/// A schema that only one case knows, and the connection its statements run on.
pub(super) struct CaseSchema {
    name: String,
    options: PgConnectOptions,
    state: State,
}

impl CaseSchema {
    /// A fresh random name. Nothing is sent before [`Self::create`].
    fn new(fixture: &Fixture) -> Self {
        Self {
            name: format!("batter_decision_{}", uuid::Uuid::new_v4().simple()),
            options: (*fixture.pool.connect_options()).clone(),
            state: State::NotCreated,
        }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// The qualified name of `object` in this schema.
    pub(super) fn object(&self, object: &str) -> String {
        format!("{}.{object}", self.name)
    }

    /// Open the control connection, disable its server timeouts, record its
    /// backend and create the schema. A connection given up on before CREATE
    /// SCHEMA is sent is dropped: nothing it ran can touch the schema. Once
    /// CREATE SCHEMA is sent, the connection lives in the state, and only the
    /// server's acknowledgement or refusal settles the schema's existence.
    async fn create(&mut self) -> Result {
        match self.state {
            State::NotCreated => {}
            State::Open { .. } => return Err(local("the case schema was created already")),
        }
        let mut control = bounded(PgConnection::connect_with(&self.options)).await??;
        bounded(sqlx::raw_sql(UNTIMED).execute(&mut control)).await??;
        let (pid, started): (i32, i64) =
            bounded(sqlx::query_as(IDENTITY).fetch_one(&mut control)).await??;
        let create = format!("CREATE SCHEMA {}", self.name);
        self.state = State::Open {
            control,
            backend: Backend { pid, started },
            phase: Phase::Unknown,
        };
        let (control, phase) = self.open()?;
        match bounded(sqlx::raw_sql(AssertSqlSafe(create)).execute(control)).await? {
            Ok(_) => {
                *phase = Phase::Usable;
                Ok(())
            }
            Err(error) => {
                // A refusal rolled CREATE SCHEMA back; any other error leaves
                // the schema unknown, with the connection held.
                if refused(&error) {
                    self.state = State::NotCreated;
                }
                Err(error.into())
            }
        }
    }

    /// Run `sql` on the control connection within the shared bound. Until the
    /// server answers, the connection counts as abandoned, and a statement for
    /// an abandoned connection is refused unsent.
    pub(super) async fn run(&mut self, sql: String) -> Result {
        let (control, phase) = self.open()?;
        match phase {
            Phase::Usable => {}
            Phase::Unknown | Phase::Abandoned => return Err(local(ABANDONED)),
        }
        *phase = Phase::Abandoned;
        match bounded(sqlx::raw_sql(AssertSqlSafe(sql)).execute(control)).await? {
            Ok(_) => {
                *phase = Phase::Usable;
                Ok(())
            }
            Err(error) => {
                // After a refusal the session continues; after any other
                // error part of the answer may remain unread.
                if refused(&error) {
                    *phase = Phase::Usable;
                }
                Err(error.into())
            }
        }
    }

    /// The open control connection and what the server has answered on it.
    fn open(&mut self) -> Result<(&mut PgConnection, &mut Phase)> {
        match &mut self.state {
            State::Open { control, phase, .. } => Ok((control, phase)),
            State::NotCreated => Err(local("the case schema was not created")),
        }
    }

    /// Tear the case down by its state: close a usable connection, or keep an
    /// abandoned one open, and drop the schema on a fresh connection once the
    /// control's backend is gone.
    async fn remove(self) -> Result {
        let Self {
            name,
            options,
            state,
        } = self;
        let (control, backend, phase) = match state {
            State::NotCreated => return Ok(()),
            State::Open {
                control,
                backend,
                phase,
            } => (control, backend, phase),
        };
        match phase {
            Phase::Usable => {
                let closed = bounded(control.close())
                    .await
                    .and_then(|closed| closed.map_err(Into::into));
                let dropped = teardown(&options, &name, backend, Existence::Acknowledged).await;
                // A single failure stays as it is; two are combined.
                match (closed, dropped) {
                    (Ok(()), dropped) => dropped,
                    (Err(closing), Ok(())) => Err(closing),
                    (Err(closing), Err(dropping)) => combine(Err(closing), Err(dropping)),
                }
            }
            Phase::Abandoned => {
                let dropped = teardown(&options, &name, backend, Existence::Acknowledged).await;
                // Released only now that its backend has been seen gone.
                drop(control);
                dropped
            }
            Phase::Unknown => {
                let dropped = teardown(&options, &name, backend, Existence::Possible).await;
                drop(control);
                dropped
            }
        }
    }
}

/// Whether the server refused the statement with an error response, which
/// rolls it back and keeps the session. The end of the session, an error
/// read from no complete answer, or any client-side failure leaves the
/// statement's outcome unknown.
fn refused(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(response) => response
            .try_downcast_ref::<PgDatabaseError>()
            .is_some_and(|response| matches!(response.severity(), PgSeverity::Error)),
        _ => false,
    }
}

/// Drop the schema on a fresh connection once the control's backend is gone.
/// The fresh connection is closed only after every step succeeded, and is
/// otherwise dropped unused.
async fn teardown(
    options: &PgConnectOptions,
    name: &str,
    backend: Backend,
    existence: Existence,
) -> Result {
    let mut fresh = bounded(PgConnection::connect_with(options)).await??;
    let dropped = async {
        bounded(sqlx::raw_sql(UNTIMED).execute(&mut fresh)).await??;
        ended(&mut fresh, backend).await?;
        let statement = match existence {
            Existence::Acknowledged => format!("DROP SCHEMA {name} CASCADE"),
            Existence::Possible => format!("DROP SCHEMA IF EXISTS {name} CASCADE"),
        };
        bounded(sqlx::raw_sql(AssertSqlSafe(statement)).execute(&mut fresh)).await??;
        Ok(())
    }
    .await;
    match dropped {
        Ok(()) => bounded(fresh.close())
            .await
            .and_then(|closed| closed.map_err(Into::into)),
        Err(error) => Err(error),
    }
}

/// Terminate `backend` if it is still there, and wait until it is gone.
async fn ended(session: &mut PgConnection, backend: Backend) -> Result {
    let terminate = sqlx::query(TERMINATE)
        .bind(backend.pid)
        .bind(backend.started);
    bounded(terminate.execute(&mut *session)).await??;
    let deadline = Instant::now() + OBSERVE;
    loop {
        let present = sqlx::query_scalar(PRESENT)
            .bind(backend.pid)
            .bind(backend.started);
        let present: bool = bounded(present.fetch_one(&mut *session)).await??;
        if !present {
            return Ok(());
        }
        require!(
            Instant::now() < deadline,
            "the case's control backend did not end"
        )?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Run a case body; a panic becomes [`PANICKED`], so teardown still follows.
/// The payload is dropped unread: it could hold a native query.
async fn caught(body: impl Future<Output = Result>) -> Result {
    match AssertUnwindSafe(body).catch_unwind().await {
        Ok(outcome) => outcome,
        Err(_) => Err(local(PANICKED)),
    }
}

fn local(message: &str) -> BoxError {
    std::io::Error::other(message.to_owned()).into()
}

/// The one property of the fixture tested on its own, offline: combining the
/// three step results keeps every error, in step order.
#[test]
fn combined_steps_keep_every_error() {
    let steps = Steps {
        body: Err(local("body")),
        closed: Err(local("closed")),
        removed: Err(local("removed")),
    };
    let combined = steps.combined();
    let kept: Vec<String> = combined
        .as_ref()
        .err()
        .map(|error| errors(error).iter().map(ToString::to_string).collect())
        .unwrap_or_default();
    assert_eq!(
        kept,
        ["body", "closed", "removed"],
        "combining the three step results keeps every error"
    );
}
