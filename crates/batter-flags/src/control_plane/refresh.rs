use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use batter_core::{
    RegistrationError,
    operation::{OperationContext, OperationError},
    periodic::{
        PeriodicFailure, PeriodicPolicy, PeriodicReader, PeriodicShutdown, PeriodicStartup,
        register_periodic_in,
    },
    registration::RegistrationTarget,
};
use batter_flags_core::low_level::{CandidateRow, ValidationScope};
use tokio::time::Instant;

use super::{
    LoadCause,
    source::{FetchFailure, Fetched, LoadFailed, LoadSource},
    status::{LastRun, Shared},
    timing::{FILE_SUBDEADLINE, FirstFailure, Startup, work_deadline},
};
use crate::{
    last_good::{self, Persister},
    reader::Writer,
};

struct Refresh {
    source: LoadSource,
    writer: Mutex<Writer>,
    scope: ValidationScope,
    shared: Arc<Shared>,
    persistence: Persistence,
}

pub(crate) enum Persistence {
    Off,
    File(Persister),
}

#[derive(Clone, Copy)]
enum Tolerance {
    FirstRun,
    Strict,
}

pub(crate) struct Prepared {
    refresh: Arc<Refresh>,
    policy: PeriodicPolicy,
    tolerance: Tolerance,
}

#[allow(
    clippy::too_many_arguments,
    reason = "crate-private assembly of one component from already validated parts"
)]
pub(crate) fn prepare(
    source: LoadSource,
    writer: Writer,
    scope: ValidationScope,
    shared: Arc<Shared>,
    persistence: Persistence,
    interval: Duration,
    budget: Duration,
    startup: Startup,
) -> Result<Prepared, super::RegisterError> {
    let policy = PeriodicPolicy::new(
        interval,
        budget,
        PeriodicStartup::after_first_success(startup.allowance)?,
        PeriodicShutdown::StopAtDrain,
    )?;
    Ok(Prepared {
        refresh: Arc::new(Refresh {
            source,
            writer: Mutex::new(writer),
            scope,
            shared,
            persistence,
        }),
        policy,
        tolerance: match startup.first_failure {
            FirstFailure::Tolerated => Tolerance::FirstRun,
            FirstFailure::Recoverable => Tolerance::Strict,
        },
    })
}

impl Prepared {
    pub(crate) fn register<T: RegistrationTarget + ?Sized>(
        self,
        target: &mut T,
    ) -> Result<PeriodicReader, RegistrationError> {
        let Self {
            refresh,
            policy,
            mut tolerance,
        } = self;
        let work = move |context: OperationContext| {
            let refresh = refresh.clone();
            let this_run = std::mem::replace(&mut tolerance, Tolerance::Strict);
            async move {
                let outcome = context
                    .run("flags.load", |child: OperationContext| async move {
                        refresh.run(child.deadline()).await
                    })
                    .await;
                match (outcome, this_run) {
                    (Ok(()), _) | (Err(_), Tolerance::FirstRun) => Ok(()),
                    (Err(OperationError::Failed(failed)), Tolerance::Strict) => {
                        Err(PeriodicFailure::recoverable(failed))
                    }
                    (Err(OperationError::Interrupted(_)), Tolerance::Strict) => {
                        Err(PeriodicFailure::recoverable(LoadFailed::Local(
                            FetchFailure::Failed(LoadCause::Deadline),
                        )))
                    }
                }
            }
        };
        register_periodic_in(target, super::REFRESH, policy, work)
    }
}

impl Refresh {
    async fn run(&self, deadline: Instant) -> Result<(), LoadFailed> {
        let fetched = self.source.fetch(work_deadline(deadline)).await;
        // Keep the verdict and publication in this poll so cancellation cannot separate them.
        let (previous, result) = match fetched {
            Err(error) => {
                let previous = match error.classification() {
                    FetchFailure::SchemaBehind { found } => self.shared.schema_behind(found),
                    FetchFailure::Failed(cause) => self.shared.failed(cause),
                };
                (previous, Err(error))
            }
            Ok(fetched) => {
                // A confirming read can revisit a settled or oversized version. Check the queue
                // before copying its rows.
                let rows = match &self.persistence {
                    Persistence::Off => None,
                    Persistence::File(persister) => persister
                        .wants(fetched.observed().version().get())
                        .then(|| fetched.rows().to_vec()),
                };
                let judged = self.publish(fetched, deadline);
                if let (Ok(()), Some(rows)) = (judged.1, rows) {
                    self.offer(&rows);
                }
                (
                    judged.0,
                    judged
                        .1
                        .map_err(|cause| LoadFailed::Local(FetchFailure::Failed(cause))),
                )
            }
        };
        report(
            previous,
            result
                .as_ref()
                .copied()
                .map_err(|error| error.classification().cause()),
        );
        // A failed read must not strand a pending write from an earlier publication.
        self.persist(deadline).await;
        result
    }

    fn offer(&self, rows: &[CandidateRow]) {
        let Persistence::File(persister) = &self.persistence else {
            return;
        };
        let record = self.shared.live().current();
        let Some(snapshot) = record.snapshot() else {
            return;
        };
        if let Some(file) = last_good::file_of(self.shared.reader().base(), snapshot, rows) {
            persister.offer(file);
        }
    }

    async fn persist(&self, deadline: Instant) {
        let Persistence::File(persister) = &self.persistence else {
            return;
        };
        let by = (Instant::now() + FILE_SUBDEADLINE).min(work_deadline(deadline));
        let _ = persister.attempt(by).await;
    }

    fn publish(&self, fetched: Fetched, deadline: Instant) -> (LastRun, Result<(), LoadCause>) {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        self.shared
            .publish(&mut writer, fetched, &self.scope, deadline)
    }
}

pub(crate) fn level(previous: LastRun, result: Result<(), LoadCause>) -> tracing::Level {
    match (result, previous) {
        (Ok(()), LastRun::Failed(_)) => tracing::Level::INFO,
        (Ok(()), LastRun::None | LastRun::Loaded) => tracing::Level::DEBUG,
        (Err(cause), LastRun::Failed(before)) if before == cause => tracing::Level::DEBUG,
        (Err(_), LastRun::None | LastRun::Loaded | LastRun::Failed(_)) => tracing::Level::WARN,
    }
}

fn report(previous: LastRun, result: Result<(), LoadCause>) {
    let (outcome, cause) = match result {
        Ok(()) => ("loaded", ""),
        Err(cause) => ("failed", cause.as_str()),
    };
    let level = level(previous, result);
    #[cfg(test)]
    EMITTED.with(|emitted| emitted.borrow_mut().push((level, cause)));
    match level {
        tracing::Level::WARN => warn(outcome, cause),
        tracing::Level::INFO => info(outcome, cause),
        _ => debug(outcome, cause),
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static EMITTED: std::cell::RefCell<Vec<(tracing::Level, &'static str)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

macro_rules! load_event {
    ($name:ident, $level:expr) => {
        fn $name(outcome: &'static str, cause: &'static str) {
            tracing::event!(
                name: "flags.load",
                target: "batter::flags",
                $level,
                batter.flags.load.outcome = outcome,
                batter.flags.load.cause = cause,
                "flags load",
            );
        }
    };
}

load_event!(warn, tracing::Level::WARN);
load_event!(info, tracing::Level::INFO);
load_event!(debug, tracing::Level::DEBUG);
