use super::{Command, CommandFuture, CommandOwner, CommandScope, driver};
use std::{
    io,
    task::{Context, Poll},
};
use tokio::signal::unix::{Signal, SignalKind, signal};

pub(crate) trait WorkSignals {
    fn poll_received(&mut self, cx: &mut Context<'_>) -> Poll<()>;
}

pub(crate) struct NoSignals;

impl WorkSignals for NoSignals {
    fn poll_received(&mut self, _: &mut Context<'_>) -> Poll<()> {
        Poll::Pending
    }
}

pub(super) struct UnixStopSignals {
    terminate: Signal,
    interrupt: Signal,
}

impl UnixStopSignals {
    pub(super) fn install() -> io::Result<Self> {
        let terminate = signal(SignalKind::terminate())?;
        let interrupt = signal(SignalKind::interrupt())?;
        Ok(Self {
            terminate,
            interrupt,
        })
    }
}

impl WorkSignals for UnixStopSignals {
    fn poll_received(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let terminate = self.terminate.poll_recv(cx).is_ready();
        let interrupt = self.interrupt.poll_recv(cx).is_ready();
        if terminate || interrupt {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

pub(super) fn start_with<F, T, E, S>(
    command: Command<F>,
    install: impl FnOnce() -> io::Result<S>,
) -> io::Result<CommandOwner<T, E>>
where
    F: for<'a> FnOnce(&'a mut CommandScope) -> CommandFuture<'a, T, E> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
    S: WorkSignals + Send + 'static,
{
    if command.context.check().is_err() {
        return Ok(driver::start_owned(command, NoSignals));
    }
    let signals = install()?;
    Ok(driver::start_owned(command, signals))
}
