//! Optional bounded-cardinality foundation metrics via the `metrics` 0.24 [`facade`].
//! Install an application-root recorder via [`crate::service::start`] or [`install`];
//! recording is synchronous, non-blocking, and bounds series at [`MAX_SERIES`].
//!
//! ```
//! use batter_core::operation::OperationOwner;
//! use std::time::Duration;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // The application root installs one recorder built on the re-exported
//! // facade, usually an exporter's recorder, before starting the supervisor.
//! # let recorder = batter_core::telemetry::metrics::facade::NoopRecorder;
//! batter_core::telemetry::metrics::install(recorder)?;
//! let context = OperationOwner::new(Duration::from_secs(1))?.into_context();
//! context
//!     .run("example.read", |_| async { Ok::<_, std::io::Error>(()) })
//!     .await?;
//! # Ok(())
//! # }
//! ```

use crate::telemetry::metrics::vocabulary::ThreadState;
use crate::telemetry::record::TaskCategory;

pub mod catalog;
mod installation;
mod keys;
mod names;
mod terminal;
mod vocabulary;

pub use ::metrics as facade;
pub use vocabulary::{
    ADMISSIONS, BULKHEAD_DECISIONS, CLEANUP_OUTCOMES, COALESCE_DOMAINS, COALESCE_REASONS, OUTCOMES,
    PROCESS_DECISIONS, RETRY_RESULTS, ROOT_DECISIONS, SHUTDOWN_CAUSES, SHUTDOWN_RESULTS,
    TASK_KINDS, TASK_OUTCOMES,
};

use super::{Boundary, Outcome, record::CleanupHook};
use crate::lifecycle::{ProcessAdmissionError, Readiness, ShutdownCause, TaskOutcome};
use keys::{KeyCache, increment, index_of, sample};
use names::{NameLabel, OPERATION_NAMES, TASK_NAMES};
use std::time::Duration;

pub(crate) use terminal::{AttemptTerminal, BulkheadTerminal, RetryTerminal, ShutdownTerminal};

/// Completed operation boundaries, including dropped ones.
pub const OPERATION_COMPLETIONS: &str = "batter_operation_completions_total";
/// Elapsed time of each operation boundary in seconds.
pub const OPERATION_DURATION: &str = "batter_operation_duration_seconds";
/// Finished retry attempts whose factory was invoked; not counted as operations.
pub const RETRY_ATTEMPTS: &str = "batter_retry_attempts_total";
/// Terminal results of whole retry executions.
pub const RETRY_EXECUTIONS: &str = "batter_retry_executions_total";
/// Bulkhead, process and root lifecycle admission decisions.
pub const ADMISSION_DECISIONS: &str = "batter_admission_decisions_total";
/// Observed direct task exits, including successful finite completion.
pub const TASK_EXITS: &str = "batter_task_exits_total";
/// Cleanup hook outcomes, including skipped and abandoned hooks.
pub const CLEANUP_HOOKS: &str = "batter_cleanup_hooks_total";
/// Supervisor drives, completed or abandoned.
pub const SHUTDOWNS: &str = "batter_shutdowns_total";
/// Time from the lifecycle stop instant to the final shutdown report in
/// seconds; abandoned drivers have no report and record no sample.
pub const SHUTDOWN_DURATION: &str = "batter_shutdown_duration_seconds";
/// Names replaced by [`INVALID_NAME`] or [`OVERFLOW_NAME`].
pub const LABELS_COALESCED: &str = "batter_metric_labels_coalesced_total";

/// Distinct admitted names per domain (operations and tasks).
pub const NAME_CAPACITY: usize = 64;
/// Longest admitted operation or task name in bytes, shared with registration.
pub const MAX_NAME_LEN: usize = crate::validation::NAME_MAX_LEN;
/// Label value recorded for a name outside the vocabulary. Its `<` and `>`
/// bytes are outside that vocabulary, so it cannot collide with a real name.
pub const INVALID_NAME: &str = "<invalid>";
/// Label value recorded once a name table is full; also collision-free.
pub const OVERFLOW_NAME: &str = "<overflow>";

const NAME_VALUES: usize = NAME_CAPACITY + 2;

const OPERATION_SERIES: usize = NAME_VALUES * OUTCOMES.len();
const RETRY_SERIES: usize = NAME_VALUES * RETRY_RESULTS.len();
const TASK_SERIES: usize = TASK_KINDS.len() * NAME_VALUES * TASK_OUTCOMES.len();
const SHUTDOWN_SERIES: usize = SHUTDOWN_CAUSES.len() * SHUTDOWN_RESULTS.len();
const COALESCE_SERIES: usize = COALESCE_DOMAINS.len() * COALESCE_REASONS.len();

static COMPLETION_KEYS: KeyCache<OPERATION_SERIES> = KeyCache::new(OPERATION_COMPLETIONS);
static DURATION_KEYS: KeyCache<OPERATION_SERIES> = KeyCache::new(OPERATION_DURATION);
static ATTEMPT_KEYS: KeyCache<OPERATION_SERIES> = KeyCache::new(RETRY_ATTEMPTS);
static RETRY_KEYS: KeyCache<RETRY_SERIES> = KeyCache::new(RETRY_EXECUTIONS);
static BULKHEAD_KEYS: KeyCache<{ BULKHEAD_DECISIONS.len() }> = KeyCache::new(ADMISSION_DECISIONS);
static PROCESS_KEYS: KeyCache<{ PROCESS_DECISIONS.len() }> = KeyCache::new(ADMISSION_DECISIONS);
static ROOT_KEYS: KeyCache<{ ROOT_DECISIONS.len() }> = KeyCache::new(ADMISSION_DECISIONS);
static TASK_KEYS: KeyCache<TASK_SERIES> = KeyCache::new(TASK_EXITS);
static CLEANUP_KEYS: KeyCache<{ CLEANUP_OUTCOMES.len() }> = KeyCache::new(CLEANUP_HOOKS);
static SHUTDOWN_KEYS: KeyCache<SHUTDOWN_SERIES> = KeyCache::new(SHUTDOWNS);
static SHUTDOWN_DURATION_KEYS: KeyCache<{ SHUTDOWN_RESULTS.len() }> =
    KeyCache::new(SHUTDOWN_DURATION);
static COALESCE_KEYS: KeyCache<COALESCE_SERIES> = KeyCache::new(LABELS_COALESCED);

/// Maximum number of distinct metric series across the foundation catalog.
pub const MAX_SERIES: usize = OPERATION_SERIES * 3
    + RETRY_SERIES
    + BULKHEAD_DECISIONS.len()
    + PROCESS_DECISIONS.len()
    + ROOT_DECISIONS.len()
    + TASK_SERIES
    + CLEANUP_OUTCOMES.len()
    + SHUTDOWN_SERIES
    + SHUTDOWN_RESULTS.len()
    + COALESCE_SERIES;

pub(crate) enum End<T> {
    Finished(T),
    Dropped,
    Panicked,
}

#[derive(Clone, Copy)]
pub(crate) enum AdmissionKind {
    Bulkhead,
    Process,
    Root,
}

#[derive(Clone, Copy)]
pub(crate) enum NameDomain {
    Operation,
    Task,
}

#[derive(Clone, Copy)]
pub(crate) enum Coalesce {
    Invalid,
    Capacity,
}

/// Install `recorder` as the process-wide metrics recorder and publish catalog
/// descriptions. Call once before startup; a second call returns the rejected recorder.
/// Prefer passing an OTLP exporter directly to [`crate::service::start`].
///
/// ```
/// use batter_core::telemetry::metrics::{facade, install};
///
/// // Any recorder built on the re-exported facade; exporters usually offer
/// // a builder that returns one instead of installing it themselves.
/// let recorder = facade::NoopRecorder;
/// install(recorder).expect("first installation");
/// ```
///
/// ```compile_fail,E0277
/// // A value that is not a `metrics` 0.24 recorder is rejected at compile time.
/// batter_core::telemetry::metrics::install(42_u8);
/// ```
pub fn install<R>(recorder: R) -> Result<(), facade::SetRecorderError<R>>
where
    R: facade::Recorder + Sync + 'static,
{
    let recorder = installation::install(recorder)?;
    describe(recorder);
    Ok(())
}

fn describe(recorder: &dyn facade::Recorder) {
    for metric in &catalog::CATALOG {
        let name = metric.name().into();
        let unit = Some(metric.unit());
        let description = metric.description().into();
        match metric.kind() {
            catalog::MetricKind::Counter => recorder.describe_counter(name, unit, description),
            catalog::MetricKind::Histogram => recorder.describe_histogram(name, unit, description),
        }
    }
}

fn named(name: NameLabel, values: &[&str], value: &str) -> Option<usize> {
    Some(name.index * values.len() + index_of(values, value)?)
}

pub(crate) fn operation(
    boundary: Boundary,
    name: &'static str,
    outcome: Outcome,
    elapsed: Duration,
) {
    if matches!(boundary, Boundary::Internal) {
        return;
    }
    let operation = OPERATION_NAMES.label(name);
    let outcome = vocabulary::outcome(
        outcome,
        if std::thread::panicking() {
            ThreadState::Unwinding
        } else {
            ThreadState::Running
        },
    );
    let Some(index) = named(operation, &OUTCOMES, outcome) else {
        return;
    };
    let labels = [("operation", operation.text), ("outcome", outcome)];
    increment(COMPLETION_KEYS.key(index, labels), 1);
    sample(DURATION_KEYS.key(index, labels), elapsed.as_secs_f64());
}

fn retry_attempt(name: &'static str, outcome: &'static str) {
    let operation = OPERATION_NAMES.label(name);
    if let Some(index) = named(operation, &OUTCOMES, outcome) {
        let labels = [("operation", operation.text), ("outcome", outcome)];
        increment(ATTEMPT_KEYS.key(index, labels), 1);
    }
}

fn retry_execution(name: &'static str, result: &'static str) {
    let operation = OPERATION_NAMES.label(name);
    if let Some(index) = named(operation, RETRY_RESULTS, result) {
        let labels = [("operation", operation.text), ("result", result)];
        increment(RETRY_KEYS.key(index, labels), 1);
    }
}

fn admission(kind: AdmissionKind, decision: &'static str) {
    let admission = vocabulary::admission_kind(kind);
    let labels = [("admission", admission), ("decision", decision)];
    let key = match kind {
        AdmissionKind::Bulkhead => {
            index_of(BULKHEAD_DECISIONS, decision).map(|index| BULKHEAD_KEYS.key(index, labels))
        }
        AdmissionKind::Process => {
            index_of(PROCESS_DECISIONS, decision).map(|index| PROCESS_KEYS.key(index, labels))
        }
        AdmissionKind::Root => {
            index_of(ROOT_DECISIONS, decision).map(|index| ROOT_KEYS.key(index, labels))
        }
    };
    if let Some(key) = key {
        increment(key, 1);
    }
}

pub(crate) fn process_rejected(error: &ProcessAdmissionError) {
    admission(AdmissionKind::Process, vocabulary::process(Err(error)));
}

pub(crate) fn process_admitted() {
    admission(AdmissionKind::Process, vocabulary::process(Ok(())));
}

pub(crate) fn root(observed: Readiness) {
    admission(AdmissionKind::Root, vocabulary::root(observed));
}

pub(crate) fn task(
    finite: crate::telemetry::record::TaskCategory,
    name: &'static str,
    outcome: TaskOutcome,
) {
    let finite = matches!(finite, TaskCategory::Process);
    let kind = vocabulary::task_kind(finite);
    let outcome = vocabulary::task_outcome(outcome);
    let task = TASK_NAMES.label(name);
    let Some(kind_index) = index_of(TASK_KINDS, kind) else {
        return;
    };
    if let Some(index) = named(task, TASK_OUTCOMES, outcome) {
        let index = kind_index * NAME_VALUES * TASK_OUTCOMES.len() + index;
        let labels = [("kind", kind), ("task", task.text), ("outcome", outcome)];
        increment(TASK_KEYS.key(index, labels), 1);
    }
}

pub(crate) fn cleanup(hook: CleanupHook, hooks: usize) {
    let outcome = vocabulary::cleanup(hook);
    if hooks == 0 {
        return;
    }
    if let Some(index) = index_of(CLEANUP_OUTCOMES, outcome) {
        increment(
            CLEANUP_KEYS.key(index, [("outcome", outcome)]),
            hooks as u64,
        );
    }
}

fn shutdown(cause: Option<ShutdownCause>, result: &'static str, elapsed: Option<Duration>) {
    let cause = vocabulary::shutdown_cause(cause);
    let (Some(cause_index), Some(result_index)) = (
        index_of(SHUTDOWN_CAUSES, cause),
        index_of(SHUTDOWN_RESULTS, result),
    ) else {
        return;
    };
    let index = cause_index * SHUTDOWN_RESULTS.len() + result_index;
    increment(
        SHUTDOWN_KEYS.key(index, [("cause", cause), ("result", result)]),
        1,
    );
    if let Some(elapsed) = elapsed {
        let key = SHUTDOWN_DURATION_KEYS.key(result_index, [("result", result)]);
        sample(key, elapsed.as_secs_f64());
    }
}

fn coalesced(domain: NameDomain, reason: Coalesce) {
    let domain = vocabulary::name_domain(domain);
    let reason = vocabulary::coalesce_reason(reason);
    if let (Some(domain_index), Some(reason_index)) = (
        index_of(COALESCE_DOMAINS, domain),
        index_of(COALESCE_REASONS, reason),
    ) {
        let index = domain_index * COALESCE_REASONS.len() + reason_index;
        increment(
            COALESCE_KEYS.key(index, [("domain", domain), ("reason", reason)]),
            1,
        );
    }
}

#[cfg(test)]
mod tests;
