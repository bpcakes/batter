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

fn cancellation(cancel: &AtomicBool) -> impl Future<Output = ()> + '_ {
    poll_fn(move |_| {
        if cancel.load(Ordering::SeqCst) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
}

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

async fn poll_once<T: Future>(mut future: Pin<&mut T>) -> Poll<T::Output> {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

async fn written(mut peer: DuplexStream) -> Vec<u8> {
    let mut received = Vec::new();
    peer.read_to_end(&mut received).await.unwrap();
    received
}

fn jump(by: Duration) {
    let _ = pin!(advance(by)).poll(&mut Context::from_waker(Waker::noop()));
}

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
    let setup = await_setup(
        setup,
        &gate,
        connect_deadline,
        timer.as_mut(),
        cancelled.as_mut(),
    );
    let established = setup_or_stop(setup, &gate, connect_deadline).await;
    let start = |_| {
        invoked.fetch_add(1, Ordering::SeqCst);
        Ok(((), ready(Verdict::Refuse(REFUSAL))))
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
    let started = Instant::now();
    let outcome = after(pending(), CONNECT, &uncancelled, &invoked).await;
    assert_eq!(outcome.label(), "not_asked.connect_timeout", "{outcome:?}");
    assert_eq!(Instant::now() - started, CONNECT);
    let started = Instant::now();
    let outcome = after(pending(), BUDGET * 2, &uncancelled, &invoked).await;
    assert_eq!(outcome.label(), "not_asked.deadline", "{outcome:?}");
    assert_eq!(Instant::now() - started, BUDGET);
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

#[tokio::test(start_paused = true)]
async fn cancellation_inside_a_successful_setup_poll_never_asks_the_decision() {
    let (connection, peer) = idle().await;
    let invoked = AtomicUsize::new(0);
    let cancel = AtomicBool::new(false);
    let cancelling_success = async {
        cancel.store(true, Ordering::SeqCst);
        Ok(connection)
    };
    let outcome = after(cancelling_success, CONNECT, &cancel, &invoked).await;
    assert_eq!(outcome.label(), "not_asked.cancelled", "{outcome:?}");
    assert_eq!(
        invoked.load(Ordering::SeqCst),
        0,
        "asked after cancellation"
    );
    assert!(written(peer).await.is_empty(), "wrote");
}

#[tokio::test(start_paused = true)]
async fn a_cancellation_arriving_while_the_stops_are_polled_ends_that_poll() {
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (connection, peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = poll_fn(|_| {
        cancel.store(true, Ordering::SeqCst);
        Poll::Ready(())
    });
    tokio::pin!(timer, cancelled);
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        |_| Ok(((), pending::<Choice>())),
    );
    tokio::pin!(exchange);
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a cancellation arriving while the stops were polled was missed");
    };
    assert_eq!(outcome.label(), "undecided.cancelled", "{outcome:?}");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

#[tokio::test(start_paused = true)]
async fn the_deadline_wakes_an_exchange_parked_on_a_silent_decision() {
    let caller_deadline = Instant::now() + BUDGET;
    let gate = open(caller_deadline, || false).unwrap();
    let (connection, peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    let cancelled = pending::<()>();
    tokio::pin!(timer, cancelled);
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer,
        cancelled,
        |_| Ok(((), pending::<Choice>())),
    );
    tokio::pin!(exchange);
    let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(exchange.as_mut().poll(&mut cx).is_pending(), "too soon");
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        0,
        "woken before the deadline"
    );
    let tick = Duration::from_millis(1);
    advance(BUDGET - crate::RESERVE - tick).await;
    assert!(exchange.as_mut().poll(&mut cx).is_pending(), "ended early");
    advance(tick).await;
    let woken = wakes.0.load(Ordering::SeqCst);
    assert!(woken > 0, "the deadline did not wake the parked exchange");
    let Poll::Ready(outcome) = exchange.as_mut().poll(&mut cx) else {
        panic!("the deadline did not end the exchange");
    };
    assert_eq!(outcome.label(), "undecided.deadline", "{outcome:?}");
    assert_eq!(caller_deadline - Instant::now(), crate::RESERVE);
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn cancellation_wakes_an_exchange_parked_on_a_silent_decision() {
    let (cancel, cancellation) = watch::channel(false);
    let gate = Gate {
        deadline: Instant::now() + BUDGET,
        is_cancelled: || *cancellation.borrow(),
    };
    let mut watched = cancellation.clone();
    let cancelled = async move {
        let _ = watched.wait_for(|cancelled| *cancelled).await;
    };
    let (connection, peer) = idle().await;
    let timer = sleep_until(gate.deadline);
    tokio::pin!(timer, cancelled);
    let silent = |_| Ok(((), pending::<Choice>()));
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

#[tokio::test(start_paused = true)]
async fn a_starved_setup_through_the_public_entry_ends_at_the_connect_timeout() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = crate::Origin::https(&format!("https://{}", listener.local_addr().unwrap()));
    let connect = crate::ConnectTimeout::new(CONNECT).unwrap();
    let client = crate::Client::new(origin.unwrap(), connect).unwrap();
    let prepared = client
        .request(http::Method::POST, ["v1", "effects"])
        .prepare()
        .unwrap();
    let invoked = AtomicUsize::new(0);
    let exchange = crate::low_level::send_decided(
        prepared,
        Instant::now() + BUDGET * 10,
        limit(),
        async |_| {
            invoked.fetch_add(1, Ordering::SeqCst);
            Choice::Refuse(REFUSAL)
        },
    );
    let mut exchange = pin!(exchange);
    starve().await;
    assert!(
        poll_once(exchange.as_mut()).await.is_pending(),
        "the setup ended before its connect timeout"
    );
    advance(CONNECT).await;
    starve().await;
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a starved setup outlived the client's connect timeout");
    };
    assert_eq!(outcome.label(), "not_asked.connect_timeout", "{outcome:?}");
    assert_eq!(invoked.load(Ordering::SeqCst), 0, "asked during setup");
}

async fn starve() {
    while tokio::task::coop::has_budget_remaining() {
        tokio::task::coop::consume_budget().await;
    }
}

mod answered;
mod budget;
mod order;
mod teardown;
