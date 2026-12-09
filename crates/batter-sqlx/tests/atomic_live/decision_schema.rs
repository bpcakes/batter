use super::{
    decision_backend::{Backend, DecisionFixture as Fixture, IDENTITY, gone, wait_for_retired},
    decision_read::close,
    support::{Result, Steps, bounded, combine},
    versioned_fixture,
};
use batter_core::{BoxError, cleanup::CleanupStack};
use batter_sqlx::PgProfiledPool;
use futures_util::FutureExt;
use sqlx::{
    AssertSqlSafe, Connection, PgConnection,
    postgres::{PgConnectOptions, PgDatabaseError, PgSeverity},
};
use std::{future::Future, panic::AssertUnwindSafe};

const UNTIMED: &str = "SET statement_timeout = 0; SET lock_timeout = 0; \
     SET idle_in_transaction_session_timeout = 0; SET transaction_timeout = 0; \
     SET idle_session_timeout = 0";

const ABANDONED: &str = "the fixture abandoned the case's connection";

const PANICKED: &str = "the case body panicked";

pub(super) async fn decision_case(
    profile: impl FnOnce(&Fixture, &str) -> Result<(CleanupStack, PgProfiledPool)>,
    body: impl AsyncFnOnce(&mut CaseSchema, &mut Fixture, &PgProfiledPool) -> Result,
) -> Result {
    let mut fixture = versioned_fixture().await?;
    let steps = steps(&mut fixture, profile, body).await;
    fixture
        .finish_with(steps.combined(), wait_for_retired)
        .await
}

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

enum State {
    NotCreated,
    Open {
        control: PgConnection,
        backend: Backend,
        phase: Phase,
    },
}

enum Phase {
    Unknown,
    Usable,
    Abandoned,
}

#[derive(Clone, Copy)]
enum Existence {
    Acknowledged,
    Possible,
}

pub(super) struct CaseSchema {
    name: String,
    options: PgConnectOptions,
    state: State,
}

impl CaseSchema {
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

    pub(super) fn object(&self, object: &str) -> String {
        format!("{}.{object}", self.name)
    }

    async fn create(&mut self) -> Result {
        match self.state {
            State::NotCreated => {}
            State::Open { .. } => return Err(local("the case schema was created already")),
        }
        let mut control = bounded(PgConnection::connect_with(&self.options)).await??;
        bounded(sqlx::raw_sql(UNTIMED).execute(&mut control)).await??;
        let backend = bounded(sqlx::query_as(IDENTITY).fetch_one(&mut control)).await??;
        let create = format!("CREATE SCHEMA {}", self.name);
        self.state = State::Open {
            control,
            backend,
            phase: Phase::Unknown,
        };
        let (control, phase) = self.open()?;
        match bounded(sqlx::raw_sql(AssertSqlSafe(create)).execute(control)).await? {
            Ok(_) => {
                *phase = Phase::Usable;
                Ok(())
            }
            Err(error) => {
                if refused(&error) {
                    self.state = State::NotCreated;
                }
                Err(error.into())
            }
        }
    }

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
                if refused(&error) {
                    *phase = Phase::Usable;
                }
                Err(error.into())
            }
        }
    }

    fn open(&mut self) -> Result<(&mut PgConnection, &mut Phase)> {
        match &mut self.state {
            State::Open { control, phase, .. } => Ok((control, phase)),
            State::NotCreated => Err(local("the case schema was not created")),
        }
    }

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
                match (closed, dropped) {
                    (Ok(()), dropped) => dropped,
                    (Err(closing), Ok(())) => Err(closing),
                    (Err(closing), Err(dropping)) => combine(Err(closing), Err(dropping)),
                }
            }
            Phase::Abandoned => {
                drop(control);
                teardown(&options, &name, backend, Existence::Acknowledged).await
            }
            Phase::Unknown => {
                drop(control);
                teardown(&options, &name, backend, Existence::Possible).await
            }
        }
    }
}

fn refused(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(response) => response
            .try_downcast_ref::<PgDatabaseError>()
            .is_some_and(|response| matches!(response.severity(), PgSeverity::Error)),
        _ => false,
    }
}

async fn teardown(
    options: &PgConnectOptions,
    name: &str,
    backend: Backend,
    existence: Existence,
) -> Result {
    let mut fresh = bounded(PgConnection::connect_with(options)).await??;
    let dropped = async {
        bounded(sqlx::raw_sql(UNTIMED).execute(&mut fresh)).await??;
        gone(&mut fresh, backend).await?;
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

async fn caught(body: impl Future<Output = Result>) -> Result {
    match AssertUnwindSafe(body).catch_unwind().await {
        Ok(outcome) => outcome,
        Err(_) => Err(local(PANICKED)),
    }
}

fn local(message: &str) -> BoxError {
    std::io::Error::other(message.to_owned()).into()
}
