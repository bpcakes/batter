//! The decided composition with controlled I/O and a paused clock: setup that
//! stops before the decision is asked, a decision that spends the task's
//! cooperative budget, cancellation waking an exchange parked on a decision,
//! cleanup that the exchange defers past the handoff, and a delivered end that
//! a spent budget withholds. The connection here has no writer guard;
//! `transport/decision_tests.rs` runs the decision phase over the production
//! guard.

use super::*;
use crate::{Handed, ResponseLimit, UnknownReason, send::await_setup};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::{
    future::{pending, ready},
    io,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Wake, Waker},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::watch,
    task::coop::{consume_budget, has_budget_remaining},
    time::advance,
};

const BUDGET: Duration = Duration::from_secs(1);
const CONNECT: Duration = Duration::from_millis(400);
const GRANT: &str = "grant";
const REFUSAL: &str = "refusal";

type Choice = Verdict<&'static str, &'static str>;
type Decided = DecidedExchange<&'static str, &'static str>;
type Idle = Connected<TokioIo<DuplexStream>>;

fn gate(cancel: &AtomicBool) -> Gate<impl Fn() -> bool + '_> {
    Gate {
        deadline: Instant::now() + BUDGET,
        is_cancelled: move || cancel.load(Ordering::SeqCst),
    }
}

/// Ready once `cancel` is set; the tests drive every poll themselves.
fn cancellation(cancel: &AtomicBool) -> impl Future<Output = ()> + '_ {
    poll_fn(move |_| {
        if cancel.load(Ordering::SeqCst) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
}

/// A fresh HTTP/1 connection over duplex I/O, and the peer's end of it.
async fn idle() -> (Idle, DuplexStream) {
    let (stream, peer) = tokio::io::duplex(4096);
    (http1::handshake(TokioIo::new(stream)).await.unwrap(), peer)
}

fn request() -> http::Request<Full<Bytes>> {
    http::Request::builder()
        .uri("/effect")
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap()
}

fn limit() -> ResponseLimit {
    ResponseLimit::new(1024).unwrap()
}

/// Poll `future` exactly once from this task.
async fn poll_once<T: Future>(mut future: Pin<&mut T>) -> Poll<T::Output> {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

/// Everything the client wrote, read after the exchange dropped its half.
async fn written(mut peer: DuplexStream) -> Vec<u8> {
    let mut received = Vec::new();
    peer.read_to_end(&mut received).await.unwrap();
    received
}

/// Move the paused clock inside the current poll, as a poll that blocks
/// would: `advance` changes the clock before it first yields.
fn jump(by: Duration) {
    let _ = pin!(advance(by)).poll(&mut Context::from_waker(Waker::noop()));
}

/// The composition after entry, as `run` drives it, with `setup` in place of
/// DNS, TCP, TLS and the HTTP/1 handshake and `connect` as the connect
/// timeout. Counts the decision's invocations in `invoked`.
async fn after<T>(
    setup: T,
    connect: Duration,
    cancel: &AtomicBool,
    invoked: &AtomicUsize,
) -> Decided
where
    T: Future<Output = io::Result<Idle>>,
{
    let gate = gate(cancel);
    let connect_deadline = Instant::now() + connect;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(cancel);
    tokio::pin!(timer, cancelled);
    let established = await_setup(
        setup,
        &gate,
        connect_deadline,
        timer.as_mut(),
        cancelled.as_mut(),
    )
    .await;
    let start = |_| {
        invoked.fetch_add(1, Ordering::SeqCst);
        ((), ready(Verdict::Refuse(REFUSAL)))
    };
    after_setup(
        established,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        start,
    )
    .await
}

/// A setup whose one poll lasts `elapsed` and then succeeds, as a poll that
/// blocks in certificate verification would. Returns the outcome, the
/// decision's invocations and what reached the peer.
async fn setup_lasting(elapsed: Duration) -> (Decided, usize, Vec<u8>) {
    let (connection, peer) = idle().await;
    let invoked = AtomicUsize::new(0);
    let setup = async move {
        jump(elapsed);
        Ok(connection)
    };
    let outcome = after(setup, CONNECT, &AtomicBool::new(false), &invoked).await;
    (outcome, invoked.load(Ordering::SeqCst), written(peer).await)
}

#[tokio::test(start_paused = true)]
async fn setup_that_ends_late_never_asks_the_decision() {
    let late = Duration::from_millis(1);
    for (elapsed, label) in [
        (CONNECT + late, "not_asked.connect_timeout"),
        (BUDGET + late, "not_asked.deadline"),
    ] {
        let (outcome, invoked, received) = setup_lasting(elapsed).await;
        assert_eq!(outcome.label(), label, "{outcome:?}");
        assert!(outcome.proves_unsent());
        assert_eq!(invoked, 0, "{label}: asked after a late setup");
        assert!(received.is_empty(), "{label}: wrote");
    }
    // The control: the same setup on time asks the decision once.
    let (outcome, invoked, received) = setup_lasting(Duration::ZERO).await;
    assert!(
        matches!(outcome, Decided::Refused(REFUSAL, _)),
        "{outcome:?}"
    );
    assert_eq!(invoked, 1, "the decision was not asked once");
    assert!(received.is_empty(), "a refusal wrote");
}

#[tokio::test(start_paused = true)]
async fn setup_still_pending_at_a_stop_never_asks_the_decision() {
    let invoked = AtomicUsize::new(0);
    let uncancelled = AtomicBool::new(false);
    // The connect timeout ends a setup that never completes.
    let started = Instant::now();
    let outcome = after(pending(), CONNECT, &uncancelled, &invoked).await;
    assert_eq!(outcome.label(), "not_asked.connect_timeout", "{outcome:?}");
    assert_eq!(Instant::now() - started, CONNECT);
    // The exchange deadline ends it when the connect timeout is longer.
    let started = Instant::now();
    let outcome = after(pending(), BUDGET * 2, &uncancelled, &invoked).await;
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    assert_eq!(Instant::now() - started, BUDGET);
    // Cancellation ends it while it is pending.
    let cancel = AtomicBool::new(false);
    let cancelling = poll_fn(|cx| {
        cancel.store(true, Ordering::SeqCst);
        cx.waker().wake_by_ref();
        Poll::<io::Result<Idle>>::Pending
    });
    let outcome = after(cancelling, CONNECT, &cancel, &invoked).await;
    assert_eq!(outcome.label(), "not_asked.cancelled", "{outcome:?}");
    assert!(outcome.proves_unsent());
    assert_eq!(invoked.load(Ordering::SeqCst), 0, "asked during setup");
}

/// A decision that never completes and spends the whole budget of every poll,
/// as a loop over an always-ready channel would.
async fn spend_every_budget() -> Choice {
    loop {
        consume_budget().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_decision_that_spends_the_budget_is_still_stopped_at_the_deadline() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        |_| ((), spend_every_budget()),
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    assert!(!has_budget_remaining(), "the decision left budget");
    advance(BUDGET).await;
    // The timer cannot report the deadline with the budget spent; the gate can.
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a decision that spent the budget outlived the deadline");
    };
    assert_eq!(outcome.label(), "undecided.deadline", "{outcome:?}");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

/// Counts the wakes of the waker it backs.
struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// The decision phase holds no waker of its own while a decision is pending:
/// it polls the cancellation future so that cancellation wakes the exchange.
/// The decision here never registers a waker, the cancellation future is
/// first polled by the decision phase, and the exchange is polled with a
/// counting waker, so only that poll can make cancellation wake it.
#[tokio::test(start_paused = true)]
async fn cancellation_wakes_an_exchange_parked_on_a_silent_decision() {
    let (cancel, cancellation) = watch::channel(false);
    let gate = Gate {
        deadline: Instant::now() + BUDGET,
        is_cancelled: || *cancellation.borrow(),
    };
    let mut watched = cancellation.clone();
    let cancelled = async move {
        // The sender outlives the exchange, so only `true` ends this wait.
        let _ = watched.wait_for(|cancelled| *cancelled).await;
    };
    let (connection, peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    tokio::pin!(timer, cancelled);
    let silent = |_| ((), pending::<Choice>());
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        silent,
    );
    tokio::pin!(exchange);
    let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    let started = Instant::now();
    assert!(exchange.as_mut().poll(&mut cx).is_pending(), "too soon");
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        0,
        "woken before cancellation"
    );
    cancel.send(true).unwrap();
    let woken = wakes.0.load(Ordering::SeqCst);
    assert!(woken > 0, "cancellation did not wake the parked exchange");
    let Poll::Ready(outcome) = exchange.as_mut().poll(&mut cx) else {
        panic!("cancellation did not end the exchange");
    };
    assert_eq!(outcome.label(), "undecided.cancelled", "{outcome:?}");
    assert_eq!(Instant::now(), started, "the exchange waited for the clock");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

/// Application cleanup that outlasts the exchange budget, such as a
/// destructor that blocks.
struct SlowCleanup;

impl Drop for SlowCleanup {
    fn drop(&mut self) {
        jump(BUDGET + Duration::from_millis(1));
    }
}

/// A decision that allows at once and runs its cleanup when it is dropped.
struct AllowThenClean(SlowCleanup);

impl Future for AllowThenClean {
    type Output = Choice;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Choice> {
        Poll::Ready(Verdict::Allow(GRANT))
    }
}

/// Run the decision phase on a fresh connection with `start` until it ends.
async fn decided_with<S, D>(start: impl FnOnce(Instant) -> (S, D)) -> (Decided, Vec<u8>)
where
    D: Future<Output = Choice>,
{
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    let outcome = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        start,
    )
    .await;
    (outcome, written(peer).await)
}

#[tokio::test(start_paused = true)]
async fn the_decision_and_its_scope_are_dropped_only_after_the_handoff() {
    // Each cleanup moves the clock past the exchange deadline. Run between
    // the verdict and the gate, it would leave the allowed request unsent.
    let in_the_decision = decided_with(|_| ((), AllowThenClean(SlowCleanup))).await;
    let in_the_scope = decided_with(|_| (SlowCleanup, ready(Verdict::Allow(GRANT)))).await;
    for (outcome, received) in [in_the_decision, in_the_scope] {
        assert!(
            matches!(
                outcome,
                Decided::Handed(GRANT, Handed::Unknown(UnknownReason::Deadline))
            ),
            "{outcome:?}"
        );
        let handed_off = received.starts_with(b"GET /effect HTTP/1.1\r\n");
        assert!(handed_off, "the request did not reach the peer");
    }
}

/// Whether the poll that returns the verdict starts with cooperative budget.
#[derive(Clone, Copy, Debug)]
enum Budget {
    Left,
    Spent,
}

/// The peer ends its side while the decision is pending, and the next poll
/// returns an allow verdict with `budget`.
async fn allowed_after_the_peer_ended(budget: Budget) -> (Decided, Vec<u8>) {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, mut peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = cancellation(&cancel);
    tokio::pin!(timer, cancelled);
    // Pending once, then allows, without using the budget itself.
    let start = |_| {
        let decision = async {
            tokio::task::yield_now().await;
            Verdict::Allow(GRANT)
        };
        ((), decision)
    };
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        start,
    );
    tokio::pin!(exchange);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    // Delivered: the next read of the client's half returns the end.
    peer.shutdown().await.unwrap();
    match budget {
        Budget::Left => {}
        Budget::Spent => {
            while has_budget_remaining() {
                consume_budget().await;
            }
        }
    }
    let outcome = exchange.await;
    (outcome, written(peer).await)
}

#[tokio::test(start_paused = true)]
async fn a_spent_budget_can_withhold_a_delivered_end_and_the_request_is_then_handed_off() {
    let (outcome, received) = allowed_after_the_peer_ended(Budget::Left).await;
    assert!(
        matches!(&outcome, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::ConnectionEnded),
        "{outcome:?}"
    );
    assert!(received.is_empty(), "an unsent exchange wrote");
    // With the budget spent, the idle read returns nothing in the verdict's
    // poll, so the end is not seen: the request is handed off, and the end
    // read afterwards fails it as a transport outcome, never an unsent one.
    let (outcome, _) = allowed_after_the_peer_ended(Budget::Spent).await;
    assert!(
        matches!(
            outcome,
            Decided::Handed(GRANT, Handed::Unknown(UnknownReason::Transport))
        ),
        "{outcome:?}"
    );
    assert!(!outcome.proves_unsent());
}
