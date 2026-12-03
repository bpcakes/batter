//! The decided send path: the application's decision is asked after connection
//! setup succeeds and before the request is handed to the connection, inside
//! this exchange future.

use super::{Connected, Driver, SetupFailure, conclude, establish, open};
use crate::{
    client::Client,
    decided::{
        AllowedUnsent, DecidedExchange, NotAsked, Refused, Undecided, UnsentReason, Verdict,
    },
    exchange::{ConnectFailure, NotStarted, StartRefusal},
    limits::ResponseLimit,
    transport::Gate,
};
use bytes::Bytes;
use http_body_util::Full;
use hyper::{body::Incoming, client::conn::http1};
use std::{
    future::{Future, poll_fn},
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    task::coop,
    time::{Instant, Sleep, sleep_until},
};

/// Run one decided exchange. `start` is called at most once, after setup
/// succeeded, with the exchange deadline. It prepares any decision scope,
/// rechecks whether the exchange stopped before invoking the application
/// factory, and returns either the scope and decision future or the stop
/// reason. The exchange owns both until right after the handoff, or until it
/// returns without one, and then ends the scope before destroying the decision
/// future.
pub(crate) async fn run<C, F, A, R, S, D>(
    client: Client,
    request: http::Request<Full<Bytes>>,
    deadline: Instant,
    limit: ResponseLimit,
    cancelled: C,
    is_cancelled: F,
    start: impl FnOnce(Instant) -> Result<(S, D), StartRefusal>,
) -> DecidedExchange<A, R>
where
    C: Future<Output = ()>,
    F: Fn() -> bool + Sync,
    D: Future<Output = Verdict<A, R>>,
{
    let gate = match open(deadline, is_cancelled) {
        Ok(gate) => gate,
        Err(reason) => {
            return DecidedExchange::NotAsked(NotAsked::NotStarted(NotStarted::new(reason)));
        }
    };
    let timer = sleep_until(gate.deadline);
    tokio::pin!(timer, cancelled);
    let connect_deadline = Instant::now() + client.connect_timeout;
    let setup = establish(
        &client,
        &gate,
        connect_deadline,
        timer.as_mut(),
        cancelled.as_mut(),
    );
    let established = setup_or_stop(setup, &gate, connect_deadline).await;
    after_setup(established, request, &gate, limit, timer, cancelled, start).await
}

/// Wait for setup, reading its stops directly before every poll, in the setup
/// wait's own order: cancellation, the exchange deadline, the connect
/// deadline. That wait's `tokio::select!` returns pending on a spent
/// cooperative budget before it polls any branch, so a task that never leaves
/// the exchange budget would otherwise keep a stalled setup past every stop.
/// Setup I/O itself stays cooperative.
async fn setup_or_stop<T, F>(
    setup: impl Future<Output = Result<T, SetupFailure>>,
    gate: &Gate<F>,
    connect_deadline: Instant,
) -> Result<T, SetupFailure>
where
    F: Fn() -> bool,
{
    tokio::pin!(setup);
    poll_fn(|cx| {
        if let Some(reason) = gate.stopped() {
            return Poll::Ready(Err(SetupFailure::Stopped(reason)));
        }
        if Instant::now() >= connect_deadline {
            return Poll::Ready(Err(SetupFailure::Connection(ConnectFailure::TimedOut)));
        }
        setup.as_mut().poll(cx)
    })
    .await
}

/// The one branch after setup: ask on the established connection, or report
/// why the decision was never asked.
async fn after_setup<C, F, I, A, R, S, D>(
    established: Result<Connected<I>, SetupFailure>,
    request: http::Request<Full<Bytes>>,
    gate: &Gate<F>,
    limit: ResponseLimit,
    timer: Pin<&mut Sleep>,
    cancelled: Pin<&mut C>,
    start: impl FnOnce(Instant) -> Result<(S, D), StartRefusal>,
) -> DecidedExchange<A, R>
where
    C: Future<Output = ()>,
    F: Fn() -> bool,
    I: hyper::rt::Read + hyper::rt::Write + Unpin,
    D: Future<Output = Verdict<A, R>>,
{
    match established {
        Ok(connected) => decide_on(connected, request, gate, limit, timer, cancelled, start).await,
        Err(failure) => DecidedExchange::NotAsked(failure.into_not_asked()),
    }
}

/// Where asking stopped.
enum Asked<A, R> {
    /// The decision completed, possibly in the same poll as a stop.
    Decided(Verdict<A, R>),
    /// Cancellation or the exchange deadline arrived while it was pending.
    Interrupted(StartRefusal),
}

/// Ask the decision on an established connection, then hand off only an
/// allowed request, with no await and no application code between the verdict
/// and the handoff.
pub(crate) async fn decide_on<C, F, I, A, R, S, D>(
    (mut sender, connection): Connected<I>,
    request: http::Request<Full<Bytes>>,
    gate: &Gate<F>,
    limit: ResponseLimit,
    mut timer: Pin<&mut Sleep>,
    mut cancelled: Pin<&mut C>,
    start: impl FnOnce(Instant) -> Result<(S, D), StartRefusal>,
) -> DecidedExchange<A, R>
where
    C: Future<Output = ()>,
    F: Fn() -> bool,
    I: hyper::rt::Read + hyper::rt::Write + Unpin,
    D: Future<Output = Verdict<A, R>>,
{
    tokio::pin!(connection);
    let mut driver = Driver::Running(connection);
    let (grant, pending) = {
        // A factory can decide synchronously, before returning its future.
        poll_fn(|cx| poll_idle(&mut driver, gate, cx)).await;
        // The idle check may yield. Observe any stop before application code starts.
        if let Some(reason) = gate.stopped() {
            return DecidedExchange::NotAsked(NotAsked::NotStarted(NotStarted::new(reason)));
        }
        let (scope, decision) = match start(gate.deadline) {
            Ok(started) => started,
            Err(reason) => {
                return DecidedExchange::NotAsked(NotAsked::NotStarted(NotStarted::new(reason)));
            }
        };
        tokio::pin!(decision);
        // Bound after the pinned decision, so every way out of this block,
        // dropping the exchange included, ends the scope first: the decision's
        // cleanup, and anything waiting on the scope, see it ended before the
        // decision future is destroyed.
        let _scope = scope;
        let asked = ask(
            decision.as_mut(),
            &mut driver,
            gate,
            timer.as_mut(),
            cancelled.as_mut(),
        );
        let verdict = match asked.await {
            Asked::Decided(verdict) => verdict,
            Asked::Interrupted(reason) => {
                return DecidedExchange::Undecided(Undecided::new(reason));
            }
        };
        let grant = match verdict {
            Verdict::Refuse(refusal) => return DecidedExchange::Refused(refusal, Refused::new()),
            Verdict::Allow(grant) => grant,
        };
        // Only these synchronous checks run between the verdict and the
        // handoff; the scope and the completed decision are still owned here,
        // so none of their cleanup runs in between. Unsent evidence rests on
        // send_request never being called, not on hyper's errors.
        if let Some(reason) = gate.stopped() {
            return DecidedExchange::AllowedUnsent(grant, AllowedUnsent::new(stopped(reason)));
        }
        if let Driver::Finished = driver {
            let unsent = AllowedUnsent::new(UnsentReason::ConnectionEnded);
            return DecidedExchange::AllowedUnsent(grant, unsent);
        }
        (grant, hand_off(&mut sender, request))
        // Leaving the block right after the handoff ends the scope, then
        // destroys the decision future, before the response is awaited.
    };
    let handed = conclude(pending, &mut driver, limit, timer, cancelled).await;
    DecidedExchange::Handed(grant, handed)
}

/// Drive the idle connection before application code can produce a verdict.
fn poll_idle<E: Future, F: Fn() -> bool>(
    driver: &mut Driver<'_, E>,
    gate: &Gate<F>,
    cx: &mut Context<'_>,
) -> Poll<()> {
    driver.poll(cx);
    if let Driver::Running(_) = driver
        && !coop::has_budget_remaining()
        && gate.stopped().is_none()
        && coop::poll_proceed(cx).is_pending()
    {
        return Poll::Pending;
    }
    Poll::Ready(())
}

/// Poll the decision inside this future while driving the idle connection.
///
/// Each poll drives the connection first, so an end that this idle read
/// returns is recorded, and the connection marked finished, before a verdict
/// in the same poll can reach the handoff; no read follows before it. While
/// the connection runs, the gate is open and the task has no cooperative
/// budget left, the decision is not asked: the exchange yields through
/// `poll_proceed`, which spends no budget, so the next poll's read can look.
/// Once the gate has stopped no handoff can follow, so an already-started
/// decision is polled as usual. A completed decision wins over a stop that is ready in the same
/// poll. While it is pending, the cancellation future and then the timer are
/// polled so that another poll is arranged, and then the stops are read
/// through the gate, cancellation first, which decides. Which ends Tokio's
/// read returns, and how the next poll is arranged, are upstream runtime
/// behaviour.
async fn ask<A, R, C, F, D, E>(
    mut decision: Pin<&mut D>,
    driver: &mut Driver<'_, E>,
    gate: &Gate<F>,
    mut timer: Pin<&mut Sleep>,
    mut cancelled: Pin<&mut C>,
) -> Asked<A, R>
where
    C: Future<Output = ()>,
    F: Fn() -> bool,
    D: Future<Output = Verdict<A, R>>,
    E: Future,
{
    // The factory just passed the idle check in this same poll. Every
    // subsequent poll must drive the connection again before resuming it.
    enum DecisionPoll {
        First,
        Resumed,
    }
    let mut phase = DecisionPoll::First;
    poll_fn(|cx| {
        match phase {
            DecisionPoll::First => phase = DecisionPoll::Resumed,
            DecisionPoll::Resumed => std::task::ready!(poll_idle(driver, gate, cx)),
        }
        if let Poll::Ready(verdict) = decision.as_mut().poll(cx) {
            return Poll::Ready(Asked::Decided(verdict));
        }
        // The decision is pending. Both stop sources are polled, cancellation
        // and then the timer, only so that another poll is arranged; the gate
        // read after both is what decides, cancellation first, because a
        // timer with no budget reports pending even after its deadline, and a
        // stop can arrive while either is polled.
        let _ = cancelled.as_mut().poll(cx);
        let _ = timer.as_mut().poll(cx);
        match gate.stopped() {
            Some(reason) => Poll::Ready(Asked::Interrupted(reason)),
            None => Poll::Pending,
        }
    })
    .await
}

/// The decided path's one synchronous `send_request` call. Every unsent
/// outcome returns before it; tests count the calls made on their thread.
fn hand_off(
    sender: &mut http1::SendRequest<Full<Bytes>>,
    request: http::Request<Full<Bytes>>,
) -> impl Future<Output = hyper::Result<http::Response<Incoming>>> + use<> {
    #[cfg(test)]
    HANDOFFS.with(|calls| calls.set(calls.get() + 1));
    sender.send_request(request)
}

#[cfg(test)]
thread_local! {
    /// `send_request` calls made by decided exchanges on this thread.
    pub(crate) static HANDOFFS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn stopped(reason: StartRefusal) -> UnsentReason {
    match reason {
        StartRefusal::DeadlineTooClose => UnsentReason::DeadlineTooClose,
        StartRefusal::Cancelled => UnsentReason::Cancelled,
    }
}

#[cfg(test)]
mod tests;
