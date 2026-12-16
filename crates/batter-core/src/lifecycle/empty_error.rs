use super::Supervisor;
use crate::cleanup::CleanupStack;
use std::{
    fmt,
    sync::{Mutex, PoisonError},
};

/// Returned by [`Supervisor::start_unapproved`] when no components or process capacity are
/// registered; owns the unstarted [`Supervisor`] so registered cleanup hooks can be recovered.
#[must_use = "recover the supervisor or close any pending cleanup stack"]
pub struct EmptySupervisorError {
    supervisor: Box<Mutex<Supervisor>>,
}

impl EmptySupervisorError {
    pub(crate) fn new(supervisor: Supervisor) -> Self {
        Self {
            supervisor: Box::new(Mutex::new(supervisor)),
        }
    }

    /// Recover the unstarted [`Supervisor`] without firing abandonment or dropping cleanup hooks.
    pub fn into_supervisor(self) -> Supervisor {
        self.supervisor
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Extract pending finalizers from the rejected [`Supervisor`] and drop it cleanly.
    /// The caller must close the returned [`CleanupStack`] explicitly.
    pub fn into_cleanup(self) -> CleanupStack {
        let mut supervisor = self.into_supervisor();
        supervisor.take_cleanup()
    }
}

impl fmt::Debug for EmptySupervisorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EmptySupervisorError")
    }
}

impl fmt::Display for EmptySupervisorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "cannot start an unapproved supervisor with no registered components or process capacity; \
             register a component or use ShutdownHandle::new_with_readiness_approval",
        )
    }
}

impl std::error::Error for EmptySupervisorError {}
