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

// Check stops directly before each poll: `tokio::select!` returns Pending on
// a spent coop budget before polling any branch, stalling past deadlines.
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

enum Asked<A, R> {
    Decided(Verdict<A, R>),
    Interrupted(StartRefusal),
}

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
    let mut driver = Driver::Running(connection);
    let (grant, pending) = {
        // A factory can decide synchronously, before returning its future.
        poll_fn(|cx| poll_idle(&mut driver, gate, cx)).await;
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

fn poll_idle<E: Future + Unpin, F: Fn() -> bool>(
    driver: &mut Driver<E>,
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

// Poll the connection first so an idle EOF closes the gate before a verdict
// in the same poll can hand off; yield via `poll_proceed` when coop-starved.
async fn ask<A, R, C, F, D, E>(
    mut decision: Pin<&mut D>,
    driver: &mut Driver<E>,
    gate: &Gate<F>,
    mut timer: Pin<&mut Sleep>,
    mut cancelled: Pin<&mut C>,
) -> Asked<A, R>
where
    C: Future<Output = ()>,
    F: Fn() -> bool,
    D: Future<Output = Verdict<A, R>>,
    E: Future + Unpin,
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
