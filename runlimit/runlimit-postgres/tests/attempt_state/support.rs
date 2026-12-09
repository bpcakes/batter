use crate::schema::IsolatedSchema;
use runlimit_core::{
    PolicyId, QuotaPeriod, ScopeId,
    attempts::{
        AttemptCompletionResult, AttemptDenial, AttemptObservation, AttemptObserver,
        AttemptOutcome, AttemptPolicy,
    },
};
use runlimit_memory::Clock;
use runlimit_postgres::attempts::PostgresAttemptLimiter;
use std::{
    ops::Deref,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

pub const MINUTE: u64 = 60_000;

#[derive(Clone, Copy)]
pub enum Step {
    Advance(u64),
    Admit,
    Complete(usize, AttemptOutcome),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Seen {
    Admitted,
    Busy(u64),
    Backoff(u64),
    StorageCapacity,
    Applied(AttemptOutcome, u32, u64),
    Stale,
    CommitUncertain,
}

pub fn minutes_up(delay: runlimit_core::Delay) -> u64 {
    u64::try_from(delay.duration().as_millis())
        .unwrap()
        .div_ceil(MINUTE)
}
pub fn denied(denial: AttemptDenial) -> Seen {
    match denial {
        AttemptDenial::Busy { retry_after } => Seen::Busy(minutes_up(retry_after)),
        AttemptDenial::Backoff { retry_after } => Seen::Backoff(minutes_up(retry_after)),
        AttemptDenial::StorageCapacity => Seen::StorageCapacity,
    }
}
pub fn completed(result: AttemptCompletionResult) -> Seen {
    match result {
        AttemptCompletionResult::Applied(done) => {
            let delay = u64::try_from(done.retry_after().duration().as_millis()).unwrap();
            assert_eq!(delay % MINUTE, 0, "completion delays are exact");
            Seen::Applied(done.outcome(), done.consecutive_failures(), delay / MINUTE)
        }
        AttemptCompletionResult::Stale => Seen::Stale,
    }
}

#[derive(Default)]
pub struct Recorder(pub Mutex<Vec<Seen>>);
impl AttemptObserver for Recorder {
    fn observe(&self, observation: AttemptObservation) {
        self.0.lock().unwrap().push(match observation {
            AttemptObservation::Admitted => Seen::Admitted,
            AttemptObservation::Denied(denial) => denied(denial),
            AttemptObservation::Completed(done) => {
                completed(AttemptCompletionResult::Applied(done))
            }
            AttemptObservation::Stale => Seen::Stale,
            AttemptObservation::CommitUncertain => Seen::CommitUncertain,
        });
    }
}

#[derive(Clone, Default)]
pub struct ScriptClock(pub Arc<AtomicU64>);
impl Clock for ScriptClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::SeqCst))
    }
}

pub fn policy() -> AttemptPolicy {
    let minutes = |value: u64| QuotaPeriod::new(Duration::from_millis(value * MINUTE)).unwrap();
    AttemptPolicy::new(
        PolicyId::new("auth").unwrap(),
        ScopeId::new("identifier").unwrap(),
        minutes(10),
        minutes(40),
        minutes(100),
        minutes(20),
    )
    .unwrap()
}

pub struct Database(IsolatedSchema);
impl Deref for Database {
    type Target = IsolatedSchema;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Database {
    pub async fn new() -> Self {
        let schema = IsolatedSchema::create("attempt_state", 2).await;
        PostgresAttemptLimiter::new(schema.pool.clone(), schema.limiter_schema())
            .migrate()
            .await
            .unwrap();
        Self(schema)
    }
    pub async fn advance(&self, minutes: i64) {
        sqlx::query(
            "UPDATE runlimit_attempts SET last_failure_ms=last_failure_ms-$1,\
             retry_at_ms=retry_at_ms-$1,lease_until_ms=lease_until_ms-$1",
        )
        .bind(minutes * i64::try_from(MINUTE).unwrap())
        .execute(&self.pool)
        .await
        .unwrap();
    }
    pub async fn close(self) {
        self.0.teardown().await;
    }
}
