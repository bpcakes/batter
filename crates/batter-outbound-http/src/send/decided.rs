//! The decided send path: the application's decision is asked after connection
//! setup succeeds and before the request is handed to the connection, inside
//! this exchange future.

use super::{Connected, Driver, SetupFailure, conclude, establish, open};
use crate::{
    client::Client,
    decided::{
        AllowedUnsent, DecidedExchange, NotAsked, Refused, Undecided, UnsentReason, Verdict,
    },
    exchange::{NotStarted, StartRefusal},
    limits::ResponseLimit,
    transport::Gate,
};
use bytes::Bytes;
use http_body_util::Full;
use std::{
    future::{Future, poll_fn},
    pin::Pin,
    task::Poll,
};
use tokio::{
    task::coop,
    time::{Instant, Sleep, sleep_until},
};

/// Run one decided exchange. `start` is called at most once, after setup
/// succeeded, with the exchange deadline. It returns the scope the decision
/// runs in and the decision future. The exchange owns both until right after
/// the handoff, or until it returns without one, and then ends the scope
/// before destroying the decision future.
pub(crate) async fn run<C, F, A, R, S, D>(
    client: Client,
    request: http::Request<Full<Bytes>>,
    deadline: Instant,
    limit: ResponseLimit,
    cancelled: C,
    is_cancelled: F,
    start: impl FnOnce(Instant) -> (S, D),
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
    let established = establish(&client, &gate, timer.as_mut(), cancelled.as_mut()).await;
    after_setup(established, request, &gate, limit, timer, cancelled, start).await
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
    start: impl FnOnce(Instant) -> (S, D),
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
    start: impl FnOnce(Instant) -> (S, D),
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
        // Setup has succeeded: only now is the application's decision invoked.
        let (scope, decision) = start(gate.deadline);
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
        (grant, sender.send_request(request))
        // Leaving the block right after the handoff ends the scope, then
        // destroys the decision future, before the response is awaited.
    };
    let handed = conclude(pending, &mut driver, limit, timer, cancelled).await;
    DecidedExchange::Handed(grant, handed)
}

/// Poll the decision inside this future while driving the idle connection.
///
/// Each poll drives the connection first, so a peer close, bytes sent before
/// any request or a failure that the runtime has delivered is read, and the
/// connection recorded as ended, before a verdict in the same poll can reach
/// the handoff. Tokio's read stops at an exhausted cooperative budget without
/// looking at readiness, so while the connection runs and the gate is open, a
/// poll that leaves the task without budget does not ask the decision: it
/// yields, as Tokio's own resources do. A handoff therefore only follows a read
/// that stopped for lack of input. Once the gate has stopped no handoff can
/// follow, so the decision is asked as usual. A completed decision wins over a
/// stop that is ready in the same poll. While it is pending, the stops are read
/// through the gate, cancellation first, because a decision that spent the
/// budget makes even an elapsed timer report pending. The cancellation future
/// and the timer are polled after that read: a stop that arrived since ends the
/// exchange in this poll, and otherwise they hold the exchange's current waker.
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
    poll_fn(|cx| {
        driver.poll(cx);
        // Only while the gate is open could a verdict lead to a handoff after
        // a read that stopped for lack of budget. Then yield: poll_proceed is
        // pending with no budget and wakes the task once the runtime has
        // polled its drivers. A stopped gate stays stopped, so the decision is
        // then asked as usual and a ready verdict reported.
        if let Driver::Running(_) = driver
            && !coop::has_budget_remaining()
            && gate.stopped().is_none()
            && coop::poll_proceed(cx).is_pending()
        {
            return Poll::Pending;
        }
        if let Poll::Ready(verdict) = decision.as_mut().poll(cx) {
            return Poll::Ready(Asked::Decided(verdict));
        }
        if let Some(reason) = gate.stopped() {
            return Poll::Ready(Asked::Interrupted(reason));
        }
        if cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Asked::Interrupted(StartRefusal::Cancelled));
        }
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Asked::Interrupted(StartRefusal::DeadlineTooClose));
        }
        Poll::Pending
    })
    .await
}

fn stopped(reason: StartRefusal) -> UnsentReason {
    match reason {
        StartRefusal::DeadlineTooClose => UnsentReason::DeadlineTooClose,
        StartRefusal::Cancelled => UnsentReason::Cancelled,
    }
}

#[cfg(test)]
mod tests;
