//! The decided send path: the application's decision is asked after connection
//! setup succeeds and before the request is handed to the connection, inside
//! this exchange future.

use super::{Connected, Driver, conclude, establish, open};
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

pub(crate) async fn run<C, F, A, R>(
    client: Client,
    request: http::Request<Full<Bytes>>,
    deadline: Instant,
    limit: ResponseLimit,
    cancelled: C,
    is_cancelled: F,
    decide: impl AsyncFnOnce(Instant) -> Verdict<A, R>,
) -> DecidedExchange<A, R>
where
    C: Future<Output = ()>,
    F: Fn() -> bool + Sync,
{
    let gate = match open(deadline, is_cancelled) {
        Ok(gate) => gate,
        Err(reason) => {
            return DecidedExchange::NotAsked(NotAsked::NotStarted(NotStarted::new(reason)));
        }
    };
    let timer = sleep_until(gate.deadline);
    tokio::pin!(timer, cancelled);
    match establish(&client, &gate, timer.as_mut(), cancelled.as_mut()).await {
        Ok(connected) => {
            decide_on(connected, request, &gate, limit, timer, cancelled, decide).await
        }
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
/// allowed request, with no await between the verdict and the handoff.
pub(crate) async fn decide_on<C, F, I, A, R>(
    (mut sender, connection): Connected<I>,
    request: http::Request<Full<Bytes>>,
    gate: &Gate<F>,
    limit: ResponseLimit,
    mut timer: Pin<&mut Sleep>,
    mut cancelled: Pin<&mut C>,
    decide: impl AsyncFnOnce(Instant) -> Verdict<A, R>,
) -> DecidedExchange<A, R>
where
    C: Future<Output = ()>,
    F: Fn() -> bool,
    I: hyper::rt::Read + hyper::rt::Write + Unpin,
{
    tokio::pin!(connection);
    let mut driver = Driver::Running(connection);
    // Setup has succeeded: only now is the application's decision invoked.
    let decision = decide(gate.deadline);
    let verdict = match ask(decision, &mut driver, timer.as_mut(), cancelled.as_mut()).await {
        Asked::Decided(verdict) => verdict,
        Asked::Interrupted(reason) => return DecidedExchange::Undecided(Undecided::new(reason)),
    };
    let grant = match verdict {
        Verdict::Refuse(refusal) => return DecidedExchange::Refused(refusal, Refused::new()),
        Verdict::Allow(grant) => grant,
    };
    // Only synchronous checks run between the verdict and the handoff. Unsent
    // evidence rests on send_request never being called, not on hyper's errors.
    if let Some(reason) = gate.stopped() {
        return DecidedExchange::AllowedUnsent(grant, AllowedUnsent::new(stopped(reason)));
    }
    if let Driver::Finished = driver {
        let unsent = AllowedUnsent::new(UnsentReason::ConnectionEnded);
        return DecidedExchange::AllowedUnsent(grant, unsent);
    }
    let pending = sender.send_request(request);
    let handed = conclude(pending, &mut driver, limit, timer, cancelled).await;
    DecidedExchange::Handed(grant, handed)
}

/// Poll the decision inside this future while driving the idle connection.
///
/// Each poll drives the connection first, so a peer close, bytes sent before
/// any request or a failure that the runtime has already delivered to this
/// task is recorded before a verdict in the same poll can reach the handoff.
/// The connection reads a socket only after the I/O driver reported it ready,
/// so an end not yet delivered is not seen. A completed decision then wins over
/// a stop that is ready in the
/// same poll; while it is pending, cancellation wins over the timer. An
/// interrupted decision future is dropped when this returns.
async fn ask<A, R, C, D>(
    decision: impl Future<Output = Verdict<A, R>>,
    driver: &mut Driver<'_, D>,
    mut timer: Pin<&mut Sleep>,
    mut cancelled: Pin<&mut C>,
) -> Asked<A, R>
where
    C: Future<Output = ()>,
    D: Future,
{
    tokio::pin!(decision);
    poll_fn(|cx| {
        driver.poll(cx);
        if let Poll::Ready(verdict) = decision.as_mut().poll(cx) {
            return Poll::Ready(Asked::Decided(verdict));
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
