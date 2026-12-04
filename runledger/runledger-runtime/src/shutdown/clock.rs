use tokio::{
    runtime::{Handle, TryCurrentError},
    time::Instant,
};

/// The supervisor's timer and a lower bound in its domain, captured together.
#[derive(Clone)]
pub(crate) struct CapturedClock {
    pub(crate) runtime: Handle,
    pub(super) captured_at: Instant,
}

impl CapturedClock {
    pub(crate) fn current() -> Result<Self, TryCurrentError> {
        let runtime = Handle::try_current()?;
        Ok(Self {
            runtime,
            captured_at: Instant::now(),
        })
    }

    pub(crate) fn shares_domain(&self, parent: &Handle) -> bool {
        self.runtime.id() == parent.id()
            || (self.runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
                && parent.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    }

    pub(super) fn sample(&self) -> Option<Instant> {
        if self.runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            // Tokio only supports pausing current-thread runtimes.
            return Some(std::time::Instant::now().into());
        }
        if Handle::try_current().is_ok_and(|handle| handle.id() == self.runtime.id()) {
            return Some(Instant::now());
        }
        // Tokio can synchronously drop a rejected spawn while borrowing its
        // current handle. It can also destroy its TLS before dropping a waiter.
        // Never install a runtime context on the calling thread.
        let runtime = self.runtime.clone();
        std::thread::Builder::new()
            .spawn(move || {
                let _entered = runtime.enter();
                Instant::now()
            })
            .ok()?
            .join()
            .ok()
    }
}
