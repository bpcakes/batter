use super::Supervisor;
use crate::RegistrationError;
use std::{
    fmt, io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::signal::unix::{Signal, SignalKind, signal};

/// Signal installation or component registration failed before readiness.
#[derive(thiserror::Error)]
pub enum SignalRegistrationError {
    /// Original OS/runtime installation failure, available for trusted inspection.
    #[error("Unix shutdown signal installation failed")]
    Install(#[source] io::Error),
    /// Invalid/duplicate component name; installation was not attempted.
    #[error("Unix shutdown signal registration failed")]
    Registration(#[from] RegistrationError),
}
impl fmt::Debug for SignalRegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Install process-wide SIGTERM/SIGINT listeners and register their critical drain task.
/// Call during owned initialization before readiness approval; dropping listeners does not
/// restore the OS disposition, and calling outside a Tokio signal runtime may panic.
///
/// ```no_run
/// # fn example(supervisor: &mut batter_core::lifecycle::Supervisor) -> Result<(), batter_core::lifecycle::SignalRegistrationError> {
/// batter_core::lifecycle::register_signals(supervisor, "signals")?;
/// # Ok(()) }
/// ```
pub fn register_signals(
    supervisor: &mut Supervisor,
    name: &'static str,
) -> Result<(), SignalRegistrationError> {
    install_with(supervisor, name, || {
        Ok((
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
        ))
    })?
    .register(supervisor)
}

/// Installed Unix signal sources pollable via [`Self::received`] during initialization
/// before transfer via [`Self::register`]. Dropping this value does not restore the
/// replaced process-wide OS signal disposition.
///
/// ```no_run
/// # use batter_core::{cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor, install_signals}};
/// # use std::time::Duration;
/// # async fn initialize() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
/// # let second = Duration::from_secs(1);
/// # let cleanup = CleanupBudget::new(second, second, second)?;
/// # let mut supervisor = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
/// let mut signals = install_signals(&supervisor, "signals")?;
/// tokio::select! {
///     _ = signals.received() => supervisor.handle().request(),
///     _ = async { /* application initialization */ } => {}
/// }
/// signals.register(&mut supervisor)?;
/// # Ok(()) }
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::lifecycle::{Supervisor, install_signals};
/// fn discarded(supervisor: &Supervisor) -> Result<(), batter_core::lifecycle::SignalRegistrationError> {
///     install_signals(supervisor, "signals")?;
///     Ok(())
/// }
/// ```
#[must_use = "register the installed listeners; dropping them leaves the process signal disposition replaced"]
pub struct InstalledSignals {
    name: &'static str,
    terminate: Signal,
    interrupt: Signal,
    received: bool,
}

impl InstalledSignals {
    /// Wait until SIGTERM or SIGINT is pending; cancellation-safe.
    /// Completed reception is latched for subsequent waits and later registration.
    pub async fn received(&mut self) {
        std::future::poll_fn(|cx| self.poll_received(cx)).await;
    }

    pub(crate) fn poll_received(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.received {
            return Poll::Ready(());
        }
        let terminate = Pin::new(&mut self.terminate).poll_recv(cx);
        let interrupt = Pin::new(&mut self.interrupt).poll_recv(cx);
        if terminate.is_ready() || interrupt.is_ready() {
            self.received = true;
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    /// Transfer both installed sources into one critical supervisor component.
    pub fn register(self, supervisor: &mut Supervisor) -> Result<(), SignalRegistrationError> {
        let Self {
            name,
            mut terminate,
            mut interrupt,
            received,
        } = self;
        let handle = supervisor.handle();
        supervisor.register(name, move |startup| async move {
            let shutdown = startup.acknowledge_started();
            tokio::select! {
                biased;
                _ = shutdown.draining() => {},
                _ = terminate.recv() => handle.request(),
                _ = interrupt.recv() => handle.request(),
            }
            Ok(shutdown.stopped())
        })?;
        if received {
            supervisor.handle().request();
        }
        Ok(())
    }

    pub(crate) fn register_reserved(self, supervisor: &mut Supervisor) {
        let Self {
            name,
            mut terminate,
            mut interrupt,
            received,
        } = self;
        let handle = supervisor.handle();
        supervisor.register_reserved(name, move |startup| async move {
            let shutdown = startup.acknowledge_started();
            tokio::select! {
                biased;
                _ = shutdown.draining() => {},
                _ = terminate.recv() => handle.request(),
                _ = interrupt.recv() => handle.request(),
            }
            Ok(shutdown.stopped())
        });
        if received {
            supervisor.handle().request();
        }
    }
}

/// Install process-wide SIGTERM/SIGINT sources immediately for polling via
/// [`InstalledSignals::received`] before registering with [`InstalledSignals::register`].
pub fn install_signals(
    supervisor: &Supervisor,
    name: &'static str,
) -> Result<InstalledSignals, SignalRegistrationError> {
    install_with(supervisor, name, || {
        Ok((
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
        ))
    })
}

pub(crate) fn install_reserved_signals(
    name: &'static str,
) -> Result<InstalledSignals, SignalRegistrationError> {
    install_reserved_with(name, signal)
}

fn install_reserved_with(
    name: &'static str,
    mut install: impl FnMut(SignalKind) -> io::Result<Signal>,
) -> Result<InstalledSignals, SignalRegistrationError> {
    let terminate = install(SignalKind::terminate()).map_err(SignalRegistrationError::Install)?;
    let interrupt = install(SignalKind::interrupt()).map_err(SignalRegistrationError::Install)?;
    Ok(InstalledSignals {
        name,
        terminate,
        interrupt,
        received: false,
    })
}

fn install_with(
    supervisor: &Supervisor,
    name: &'static str,
    install: impl FnOnce() -> io::Result<(Signal, Signal)>,
) -> Result<InstalledSignals, SignalRegistrationError> {
    supervisor.check_component_name(name)?;
    let (terminate, interrupt) = install().map_err(SignalRegistrationError::Install)?;
    Ok(InstalledSignals {
        name,
        terminate,
        interrupt,
        received: false,
    })
}

#[cfg(test)]
mod tests;
