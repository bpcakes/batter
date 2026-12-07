//! Process-local concurrency admission, distinct from Runlimit quota checks,
//! and bounded blocking work that holds its permit until the closure returns.

mod asynchronous;
mod blocking;

pub use asynchronous::BulkheadError;
pub use blocking::BlockingError;

use crate::{
    ConfigurationError,
    operation::{Interruption, OperationContext, OperationError},
};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

/// Admission policy. Waiting consumes the caller's existing total budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Reject immediately when capacity is exhausted.
    Reject,
    /// Wait in Tokio's semaphore queue until admitted or interrupted.
    Wait,
}

/// The bounded-work admission outcome.
#[derive(Debug, thiserror::Error)]
pub enum AdmissionError {
    /// No permit is immediately available.
    #[error("concurrency capacity exhausted")]
    Overloaded,
    /// This bulkhead no longer accepts work.
    #[error("concurrency admission is closed")]
    Closed,
    /// Waiting was cancelled or exceeded its total deadline.
    #[error(transparent)]
    Interrupted(#[from] Interruption),
}

/// A shared process-local concurrency bound.
///
/// It does not bound the number of waiting callers or request body memory.
/// Use Reject, an upstream bounded queue, or transport limits for that need.
#[derive(Clone, Debug)]
pub struct Bulkhead {
    semaphore: Arc<Semaphore>,
    name: &'static str,
    metrics: Arc<crate::telemetry::record::BulkheadMetrics>,
}

/// A validated, nonzero process-local concurrency capacity.
///
/// This value retains the result of checking Tokio's semaphore limit, so it can
/// be handed to [`Bulkhead::new`] without another fallible configuration step.
///
/// ```
/// use batter_core::admission::{Bulkhead, BulkheadCapacity};
///
/// let capacity = BulkheadCapacity::new(32)?;
/// let bulkhead = Bulkhead::new(capacity);
/// # Ok::<(), batter_core::ConfigurationError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BulkheadCapacity(usize);

impl BulkheadCapacity {
    /// Validate a nonzero capacity within Tokio's supported semaphore range.
    pub fn new(capacity: usize) -> Result<Self, ConfigurationError> {
        if capacity == 0 {
            return Err(ConfigurationError::Zero("bulkhead capacity"));
        }
        if capacity > Semaphore::MAX_PERMITS {
            return Err(ConfigurationError::TooLarge("bulkhead capacity"));
        }
        Ok(Self(capacity))
    }

    /// Return the validated permit count for diagnostics or native handoff.
    pub const fn get(self) -> usize {
        self.0
    }
}

impl Bulkhead {
    /// Create a bulkhead from an already validated capacity.
    ///
    /// ```compile_fail,E0308
    /// use batter_core::admission::Bulkhead;
    ///
    /// fn cannot_build_from_raw(capacity: usize) {
    ///     let bulkhead = Bulkhead::new(capacity);
    /// }
    /// ```
    pub fn new(capacity: BulkheadCapacity) -> Self {
        Self::build(capacity, "unnamed")
    }

    /// Create a named bulkhead for saturation and admission measurements.
    ///
    /// Names are developer-controlled constants: 1 to 96 ASCII alphanumeric,
    /// `.`, `_` or `-` bytes. Invalid names fail before the bulkhead exists.
    /// The metric name table retains at most 64 names; excess names share an
    /// overflow aggregate. Independent bulkheads with the same name aggregate
    /// their capacity and occupancy. Clones count capacity only once.
    ///
    /// Construction is inert. Measurements start on the first polled call;
    /// capacity remains observed while the bulkhead or its work owns it.
    /// ```
    /// use batter_core::admission::{Bulkhead, BulkheadCapacity};
    /// let provider = Bulkhead::named(BulkheadCapacity::new(8)?, "provider")?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn named(
        capacity: BulkheadCapacity,
        name: &'static str,
    ) -> Result<Self, crate::RegistrationError> {
        crate::validation::name(name)?;
        Ok(Self::build(capacity, name))
    }

    fn build(capacity: BulkheadCapacity, name: &'static str) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(capacity.0)),
            name,
            metrics: Arc::new(crate::telemetry::record::BulkheadMetrics::new(
                name, capacity.0,
            )),
        }
    }

    /// Reject new admissions and wake waiting callers. Existing permits remain.
    pub fn close(&self) {
        self.semaphore.close();
    }

    /// Admit under `admission` without recording; each caller records exactly
    /// one decision around it.
    async fn admit(
        &self,
        context: &OperationContext,
        admission: Admission,
        observation: &crate::telemetry::record::BulkheadObservation,
    ) -> Result<Permit, AdmissionError> {
        context.check()?;
        let semaphore = self.semaphore.clone();
        let permit = match admission {
            Admission::Reject => semaphore.try_acquire_owned().map_err(|error| match error {
                TryAcquireError::NoPermits => AdmissionError::Overloaded,
                TryAcquireError::Closed => AdmissionError::Closed,
            }),
            Admission::Wait => match context
                .run_internal("batter.admission", |_| async move {
                    let mut waiting: Option<crate::telemetry::record::BulkheadWait> = None;
                    let mut acquire = std::pin::pin!(semaphore.acquire_owned());
                    std::future::poll_fn(|cx| {
                        let polled = std::future::Future::poll(acquire.as_mut(), cx);
                        if polled.is_pending() {
                            waiting.get_or_insert_with(|| observation.waiting());
                        }
                        polled
                    })
                    .await
                })
                .await
            {
                Ok(permit) => Ok(permit),
                Err(OperationError::Failed(_)) => Err(AdmissionError::Closed),
                Err(OperationError::Interrupted(reason)) => {
                    Err(AdmissionError::Interrupted(reason))
                }
            },
        }?;
        Ok(Permit {
            _observation: observation.occupied(),
            _native: permit,
        })
    }
}

/// The metric guard retires immediately before the native permit is released,
/// so a woken successor cannot publish an artificial over-capacity snapshot.
/// Both fields remain private and travel together into blocking work.
struct Permit {
    _observation: crate::telemetry::record::BulkheadOccupied,
    _native: OwnedSemaphorePermit,
}
