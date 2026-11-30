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
use tokio::time::{Instant, Sleep, sleep_until};

/// Run one decided exchange. `start` is called at most once, after setup
/// succeeded, with the exchange deadline. It returns the scope the decision
/// runs in and the decision future, and the exchange owns both until right
/// after the handoff, or until it returns without one.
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
    // Setup has succeeded: only now is the application's decision invoked.
    let (scope, decision) = start(gate.deadline);
    let (grant, pending) = {
        tokio::pin!(decision);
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
        // handoff; the completed decision is still owned here, so none of its
        // cleanup runs in between. Unsent evidence rests on send_request never
        // being called, not on hyper's errors.
        if let Some(reason) = gate.stopped() {
            return DecidedExchange::AllowedUnsent(grant, AllowedUnsent::new(stopped(reason)));
        }
        if let Driver::Finished = driver {
            let unsent = AllowedUnsent::new(UnsentReason::ConnectionEnded);
            return DecidedExchange::AllowedUnsent(grant, unsent);
        }
        (grant, sender.send_request(request))
        // The decision future is dropped here, right after the handoff.
    };
    // Its scope ends next, before the response is awaited. Every return above
    // drops the decision and then its scope in the same order.
    drop(scope);
    let handed = conclude(pending, &mut driver, limit, timer, cancelled).await;
    DecidedExchange::Handed(grant, handed)
}

/// Poll the decision inside this future while driving the idle connection.
///
/// Each poll drives the connection first, so a peer close, bytes sent before
/// any request or a failure that the connection's read returns is recorded
/// before a verdict in the same poll can reach the handoff. That read returns
/// a socket event only after Tokio's I/O driver reported it ready, and only
/// while the task has cooperative budget left. A completed decision then wins
/// over a stop that is ready in the same poll. While it is pending, the stops
/// are read through the gate, cancellation first, because a decision that spent
/// the task's budget makes even an elapsed timer report pending. The
/// cancellation future and the timer are still polled, so that they wake the
/// task.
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
