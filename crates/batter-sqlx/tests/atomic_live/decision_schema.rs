//! The schema a live decision case creates its objects in, and its teardown.
//!
//! Each case creates one schema, named `batter_decision_<UUID v4>` in the test
//! process, and creates every object it needs there, never in `public`.
//! Teardown is one `DROP SCHEMA <name> CASCADE`. Inside a namespace that no
//! other session knows, what CASCADE removes is the case's own objects and
//! what PostgreSQL created with them.
//!
//! The case's statements run on one control connection within the shared local
//! bound. When the fixture gives up on one, the case fails with the budget
//! error, and the connection is never used again. It stays open, so its
//! backend's PID cannot be reused, until teardown has terminated that backend
//! and seen it gone. The backend is identified by the PID and start time
//! recorded at connect. Teardown then drops the schema on a fresh connection,
//! so no late response is read, mistaken for another statement's or lost by a
//! later step. Every session the fixture opens disables the server timeouts a
//! login may set by default; only the local bound decides when it gives up.
//!
//! The boundary:
//! - The live suite runs in a disposable database that only the suite uses.
//! - A case never drops an object outside its own schema, except dependents
//!   created as described in the next point, and it attempts teardown on every
//!   path: teardown follows a body that fails or panics.
//! - It does not defend against a session that looks a case's schema up in the
//!   catalogs and alters it or makes its own objects depend on it; CASCADE
//!   drops such dependents wherever they are.
//! - When the fixture gives up on a statement, the case fails with the budget
//!   error. What the server reported afterwards is not collected.
//! - If teardown itself fails, its error is in the result, and the schema may
//!   remain in the disposable database.
use super::support::{Fixture, OBSERVE, Result, bounded, combine, require};
use batter_core::BoxError;
use futures_util::FutureExt;
use sqlx::{AssertSqlSafe, Connection, PgConnection, postgres::PgConnectOptions};
use std::{future::Future, panic::AssertUnwindSafe, time::Duration};
use tokio::time::Instant;

/// Server timeouts a login may set by default, disabled on a session so that
/// only the local bound ends a wait. A case sets them on its own long-held
/// sessions too.
pub(super) const UNTIMED: &str = "SET statement_timeout = 0; SET lock_timeout = 0; \
     SET idle_in_transaction_session_timeout = 0; SET transaction_timeout = 0; \
     SET idle_session_timeout = 0";

/// The refusal of a statement on a connection the fixture gave up on.
pub(super) const ABANDONED: &str = "the fixture gave up on a statement on the case's connection";

/// The error a panicking case body becomes; its payload is dropped unread.
pub(super) const PANICKED: &str = "the case body panicked";

/// A backend's PID and start time in microseconds: a later backend that
/// reuses the PID has another start time.
const IDENTITY: &str = "SELECT pid, (extract(epoch FROM backend_start) * 1000000)::bigint \
     FROM pg_catalog.pg_stat_activity WHERE pid = pg_backend_pid()";
const TERMINATE: &str = "SELECT pg_terminate_backend(pid) FROM pg_catalog.pg_stat_activity \
     WHERE pid = $1 AND (extract(epoch FROM backend_start) * 1000000)::bigint = $2";
const PRESENT: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_stat_activity \
     WHERE pid = $1 AND (extract(epoch FROM backend_start) * 1000000)::bigint = $2)";

/// The backend behind a control connection, as recorded at connect.
#[derive(Clone, Copy)]
struct Backend {
    pid: i32,
    started: i64,
}

/// What the case has established about its schema and the connection its
/// statements run on. An unknown schema with a usable connection cannot be
/// represented: giving up on CREATE SCHEMA abandons the connection.
enum State {
    /// CREATE SCHEMA was never sent, or the server refused it: nothing exists
    /// and no connection is held.
    NotCreated,
    /// The server acknowledged CREATE SCHEMA, and every statement since then
    /// within the bound.
    Usable {
        control: PgConnection,
        backend: Backend,
    },
    /// The server acknowledged CREATE SCHEMA, but the fixture gave up on a
    /// later statement. The connection is held open and never used again.
    Abandoned {
        control: PgConnection,
        backend: Backend,
    },
    /// The fixture gave up on CREATE SCHEMA itself, so the schema may exist.
    /// The connection is held open and never used again.
    Unknown {
        control: PgConnection,
        backend: Backend,
    },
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
    pub(super) fn new(fixture: &Fixture) -> Self {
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
    /// SCHEMA is sent is dropped: nothing it ran can touch the schema.
    pub(super) async fn create(&mut self) -> Result {
        match self.state {
            State::NotCreated => {}
            State::Usable { .. } | State::Abandoned { .. } | State::Unknown { .. } => {
                return Err(local("the case schema was created already"));
            }
        }
        let mut control = bounded(PgConnection::connect_with(&self.options)).await??;
        bounded(sqlx::raw_sql(UNTIMED).execute(&mut control)).await??;
        let (pid, started): (i32, i64) =
            bounded(sqlx::query_as(IDENTITY).fetch_one(&mut control)).await??;
        let backend = Backend { pid, started };
        let create = format!("CREATE SCHEMA {}", self.name);
        match bounded(sqlx::raw_sql(AssertSqlSafe(create)).execute(&mut control)).await {
            Ok(Ok(_)) => {
                self.state = State::Usable { control, backend };
                Ok(())
            }
            // Refused within the bound: nothing was created.
            Ok(Err(refused)) => Err(refused.into()),
            Err(budget) => {
                self.state = State::Unknown { control, backend };
                Err(budget)
            }
        }
    }

    /// Run `sql` on the control connection within the shared bound. Giving up
    /// on it abandons the connection, and a statement for an abandoned one is
    /// refused without using it.
    pub(super) async fn run(&mut self, sql: String) -> Result {
        let control = match &mut self.state {
            State::Usable { control, .. } => control,
            State::NotCreated => return Err(local("the case schema was not created")),
            State::Abandoned { .. } | State::Unknown { .. } => return Err(local(ABANDONED)),
        };
        match bounded(sqlx::raw_sql(AssertSqlSafe(sql)).execute(control)).await {
            // Answered within the bound, success or not: still usable.
            Ok(answered) => answered.map(|_| ()).map_err(Into::into),
            Err(budget) => {
                self.abandon();
                Err(budget)
            }
        }
    }

    fn abandon(&mut self) {
        self.state = match std::mem::replace(&mut self.state, State::NotCreated) {
            State::Usable { control, backend } => State::Abandoned { control, backend },
            unchanged @ (State::NotCreated | State::Abandoned { .. } | State::Unknown { .. }) => {
                unchanged
            }
        };
    }

    /// Tear the case down by its state: close or keep the control connection,
    /// and drop the schema on a fresh connection once that backend is gone.
    pub(super) async fn remove(self) -> Result {
        let Self {
            name,
            options,
            state,
        } = self;
        match state {
            State::NotCreated => Ok(()),
            State::Usable { control, backend } => {
                let closed = bounded(control.close())
                    .await
                    .and_then(|closed| closed.map_err(Into::into));
                let dropped = teardown(&options, &name, backend, Existence::Acknowledged).await;
                combine(closed, dropped)
            }
            State::Abandoned { control, backend } => {
                let dropped = teardown(&options, &name, backend, Existence::Acknowledged).await;
                // Released only now that its backend has been seen gone.
                drop(control);
                dropped
            }
            State::Unknown { control, backend } => {
                let dropped = teardown(&options, &name, backend, Existence::Possible).await;
                drop(control);
                dropped
            }
        }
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
pub(super) async fn caught(body: impl Future<Output = Result>) -> Result {
    match AssertUnwindSafe(body).catch_unwind().await {
        Ok(outcome) => outcome,
        Err(_) => Err(local(PANICKED)),
    }
}

fn local(message: &str) -> BoxError {
    std::io::Error::other(message.to_owned()).into()
}
