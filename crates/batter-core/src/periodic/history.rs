#[cfg(test)]
mod tests;

use std::{
    error::Error,
    fmt,
    sync::{Arc, Mutex, MutexGuard},
};

/// One retained cause and its invocation position.
///
/// The cause keeps its concrete type behind `dyn Error`, so the inherent
/// `downcast_ref` on `dyn Error + Send + Sync` still recovers it. Nothing here
/// requires `E: Clone` or converts the error to text. Debug never formats the
/// cause.
#[derive(Clone)]
pub struct PeriodicFailureSample {
    /// One-based index of the admitted run that failed, except for the library's
    /// initialization-expiry cause: that uses the number of runs admitted before
    /// expiry (zero if none) and does not identify a failing run.
    pub invocation: u64,
    /// Original application or library initialization error, retained by reference count.
    pub error: Arc<dyn Error + Send + Sync>,
}

impl fmt::Debug for PeriodicFailureSample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeriodicFailureSample")
            .field("invocation", &self.invocation)
            .field("error", &"retained")
            .finish()
    }
}

/// How a periodic runner's loop ended, as published by the runner itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PeriodicCompletion {
    /// The runner published no final snapshot: it was never polled, or it
    /// panicked, was aborted, or remained unjoined. This makes no termination
    /// claim about the loop or about any remote effect it may have started.
    #[default]
    Pending,
    /// Drain was observed while initialization was still pending, so the loop
    /// abandoned its registration. Readiness stays gated on this component.
    AbandonedDuringStartup,
    /// The selected first-success allowance expired before any run succeeded.
    /// The matching [`super::PeriodicInitializationExpired`] error is retained
    /// in the process report's task records.
    InitializationExpired,
    /// The loop reached its applicable stopping point.
    Stopped,
    /// A run returned an explicit fatal failure; the original error is retained
    /// in the process report's task records.
    Fatal,
}

/// Bounded evidence about one periodic component's runs.
///
/// Counters saturate instead of wrapping, and saturation is reported rather
/// than hidden. A recorded nonfatal outcome contributes to one of `succeeded`,
/// `skipped`, `recoverable_failures`, `deadline_exceeded` or
/// `stop_interrupted`; fatal run evidence is retained separately. Later success never erases earlier
/// evidence. Only the library-owned sample count is bounded here: application
/// error payload size and caller-retained clones remain the caller's own.
///
/// `invocations` counts admitted runs, including active work. Runs still active
/// or lost before classification through panic, abort or an unjoined runner
/// need not have a recorded outcome. In particular, a panicking destructor can
/// prevent recording a deadline or stop interruption. `completion` records how
/// the loop ended, not an exact accounting identity; saturation also prevents
/// exact accounting.
#[derive(Clone, Debug, Default)]
#[must_use = "inspect the retained periodic evidence"]
pub struct PeriodicSummary {
    /// Admitted runs, including the run that ended the loop.
    pub invocations: u64,
    /// Runs that returned success after doing their work.
    pub succeeded: u64,
    /// Runs that returned [`PeriodicOutcome::Skipped`](super::PeriodicOutcome::Skipped):
    /// admitted and counted in [`invocations`](Self::invocations), but they did
    /// not do their work, so they are not successes.
    ///
    /// Migration: a struct literal or exhaustive pattern of `PeriodicSummary`
    /// adds `skipped`, or ends in `..`.
    pub skipped: u64,
    /// Runs that returned a recoverable application failure.
    pub recoverable_failures: u64,
    /// Runs whose own deadline expired before they returned.
    pub deadline_exceeded: u64,
    /// Runs destroyed by the applicable stopping point or forced cancellation.
    pub stop_interrupted: u64,
    /// Recoverable failures whose cause was deliberately not retained, because
    /// the two bounded sample slots were already occupied.
    pub unsampled_failures: u64,
    /// Whether any counter reached its maximum and stopped advancing.
    pub saturated: bool,
    /// First retained recoverable failure, kept for the whole lifetime.
    pub first_failure: Option<PeriodicFailureSample>,
    /// Most recent retained recoverable failure from the second failure onward,
    /// replaced as newer ones arrive. This is `None` until the second failure;
    /// when it is `None`, [`Self::first_failure`] holds the newest retained
    /// cause, if any.
    pub last_failure: Option<PeriodicFailureSample>,
    /// The concrete cause that ended the component, retained here independently
    /// of the runner's own task result.
    ///
    /// A panicking capture destructor can discard the error the component
    /// future was returning, leaving only the panic in the process report, so
    /// this slot is written before the runner's application captures are
    /// destroyed. It carries an escalated run's original error or the library's
    /// own initialization-expiry error.
    /// For initialization expiry, `invocation` counts admitted runs before the
    /// expiry, including successful, skipped or recoverably failed runs; it is
    /// zero when expiry precedes the first admission. It does not identify a failing run.
    pub terminal_failure: Option<PeriodicFailureSample>,
    /// Whether this component acknowledged its registered startup.
    pub acknowledged: bool,
    /// How the loop ended, or `Pending` when the runner published nothing.
    pub completion: PeriodicCompletion,
}

impl PeriodicSummary {
    /// Whether the runner published a final snapshot. A `false` value marks an
    /// explicitly incomplete snapshot and claims nothing about termination.
    pub fn is_complete(&self) -> bool {
        self.completion != PeriodicCompletion::Pending
    }

    /// Whether any run failed, expired or was interrupted, or the component
    /// ended terminally.
    ///
    /// A fatal run and an expired initialization allowance advance no
    /// recurring counter, so both are reported through the retained terminal
    /// cause and through `completion`, whichever survived.
    /// [`PeriodicCompletion::AbandonedDuringStartup`] alone does not make this
    /// return `true`; any recorded run failure or interruption still does,
    /// including a pending initialization run interrupted by drain. This
    /// predicate does not determine checked shutdown success.
    pub fn has_failures(&self) -> bool {
        self.recoverable_failures != 0
            || self.deadline_exceeded != 0
            || self.stop_interrupted != 0
            // Retained terminal evidence is checked independently of the
            // completeness marker: a runner can retain its cause and then be
            // lost before publishing, or have its marker reset because the
            // coordinator could not join it.
            || self.terminal_failure.is_some()
            || matches!(
                self.completion,
                PeriodicCompletion::Fatal | PeriodicCompletion::InitializationExpired
            )
    }
}

/// One periodic component's name and its retained evidence at report time.
#[derive(Clone, Debug)]
pub struct PeriodicRecord {
    /// Validated registration name.
    pub name: &'static str,
    /// Evidence retained independently of the runner.
    pub summary: PeriodicSummary,
}

/// Read-only access to one periodic component's retained evidence.
///
/// This projection owns no work and no history: it cannot run, stop, cancel or
/// clear anything, and dropping it changes nothing. Reading is never required,
/// because the completion report already carries the same evidence.
///
/// ```compile_fail,E0599
/// use batter_core::periodic::PeriodicReader;
/// fn cannot_run(reader: PeriodicReader) {
///     reader.run();
/// }
/// ```
///
/// ```compile_fail,E0599
/// use batter_core::periodic::PeriodicReader;
/// fn cannot_clear(reader: PeriodicReader) {
///     reader.clear();
/// }
/// ```
#[derive(Clone)]
pub struct PeriodicReader {
    name: &'static str,
    history: Arc<History>,
}

impl PeriodicReader {
    /// Validated registration name of the observed component.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Copy the current evidence without waiting or changing ownership.
    pub fn snapshot(&self) -> PeriodicSummary {
        self.history.snapshot()
    }
}

impl fmt::Debug for PeriodicReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeriodicReader")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

pub(crate) struct RetainedHistory {
    name: &'static str,
    history: Arc<History>,
}

impl RetainedHistory {
    pub(super) fn new(name: &'static str, history: Arc<History>) -> Self {
        Self { name, history }
    }

    // `unjoined` must list only registered components: finite task labels are a
    // separate vocabulary that can collide with component names.
    pub(crate) fn into_record(self, unjoined: &[&'static str]) -> PeriodicRecord {
        let mut summary = self.history.snapshot();
        if unjoined.contains(&self.name) {
            summary.completion = PeriodicCompletion::Pending;
        }
        PeriodicRecord {
            name: self.name,
            summary,
        }
    }
}

pub(super) type Cause = Arc<dyn Error + Send + Sync>;

pub(super) struct History {
    state: Mutex<PeriodicSummary>,
}

impl History {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(PeriodicSummary::default()),
        })
    }

    pub(super) fn reader(self: &Arc<Self>, name: &'static str) -> PeriodicReader {
        PeriodicReader {
            name,
            history: self.clone(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PeriodicSummary> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn snapshot(&self) -> PeriodicSummary {
        self.lock().clone()
    }

    #[cfg(test)]
    fn is_publishing(&self) -> bool {
        self.state.try_lock().is_err()
    }

    pub(super) fn admitted(&self) {
        let mut guard = self.lock();
        let state = &mut *guard;
        bump(&mut state.invocations, &mut state.saturated);
    }

    pub(super) fn succeeded(&self) {
        let mut guard = self.lock();
        let state = &mut *guard;
        bump(&mut state.succeeded, &mut state.saturated);
    }

    pub(super) fn skipped(&self) {
        let mut guard = self.lock();
        let state = &mut *guard;
        bump(&mut state.skipped, &mut state.saturated);
    }

    pub(super) fn deadline_exceeded(&self) {
        let mut guard = self.lock();
        let state = &mut *guard;
        bump(&mut state.deadline_exceeded, &mut state.saturated);
    }

    pub(super) fn stop_interrupted(&self) {
        let mut guard = self.lock();
        let state = &mut *guard;
        bump(&mut state.stop_interrupted, &mut state.saturated);
    }

    pub(super) fn acknowledged(&self) {
        self.lock().acknowledged = true;
    }

    pub(super) fn finished(&self, completion: PeriodicCompletion) {
        self.lock().completion = completion;
    }

    pub(super) fn terminal(&self, invocation: u64, error: Cause) {
        self.lock().terminal_failure = Some(PeriodicFailureSample { invocation, error });
    }

    // Move any displaced cause out and drop it after releasing the publication
    // lock so an application destructor never runs under the lock.
    pub(super) fn recoverable(&self, invocation: u64, error: Cause) {
        let displaced = {
            let mut guard = self.lock();
            let state = &mut *guard;
            bump(&mut state.recoverable_failures, &mut state.saturated);
            let sample = PeriodicFailureSample { invocation, error };
            if state.first_failure.is_none() {
                state.first_failure = Some(sample);
                None
            } else {
                let displaced = state.last_failure.replace(sample);
                if displaced.is_some() {
                    bump(&mut state.unsampled_failures, &mut state.saturated);
                }
                displaced
            }
        };
        // The guard above is already released; destroy the displaced cause here.
        drop(displaced);
    }
}

fn bump(counter: &mut u64, saturated: &mut bool) {
    match counter.checked_add(1) {
        Some(next) => *counter = next,
        None => *saturated = true,
    }
}
