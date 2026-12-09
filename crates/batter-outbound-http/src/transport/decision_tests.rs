use super::*;
use crate::{
    Body, DecidedExchange, Handed, ResponseLimit, StartRefusal, UnknownReason, UnsentReason,
    Verdict,
    send::{
        Connected,
        decided::{HANDOFFS, decide_on},
    },
};
use bytes::Bytes;
use http_body_util::Full;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use std::{
    future::{Future, pending, poll_fn},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::oneshot,
    task::JoinHandle,
    time::{advance, sleep_until},
};

const BUDGET: Duration = Duration::from_secs(1);
const GRANT: &str = "grant";
const REFUSAL: &str = "refusal";

type Choice = Verdict<&'static str, &'static str>;
type Decided = DecidedExchange<&'static str, &'static str>;

macro_rules! deciding {
    ($decide:expr => $exchange:ident, $cancel:ident, $peer:pat) => {
        let $cancel = AtomicBool::new(false);
        let gate = gate(&$cancel);
        let (stream, $peer) = tokio::io::duplex(4096);
        let connected = connect(stream, &gate).await;
        let timer = sleep_until(gate.deadline);
        let cancelled = cancellation(&$cancel);
        tokio::pin!(timer, cancelled);
        let decide = $decide;
        let $exchange = decide_on(
            connected,
            request(),
            &gate,
            limit(),
            timer,
            cancelled,
            move |deadline| Ok(((), invoke(decide, deadline))),
        );
        tokio::pin!($exchange);
    };
}

fn invoke(
    decide: impl AsyncFnOnce(Instant) -> Choice,
    deadline: Instant,
) -> impl Future<Output = Choice> {
    decide(deadline)
}

fn gate(cancel: &AtomicBool) -> Gate<impl Fn() -> bool + '_> {
    Gate {
        deadline: Instant::now() + BUDGET,
        is_cancelled: move || cancel.load(Ordering::SeqCst),
    }
}

async fn connect<F: Fn() -> bool>(
    stream: DuplexStream,
    gate: &Gate<F>,
) -> Connected<TokioIo<Guarded<'_, DuplexStream, F>>> {
    http1::handshake(TokioIo::new(Guarded {
        inner: stream,
        gate,
    }))
    .await
    .unwrap()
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

async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

fn answered_by(verdict: oneshot::Receiver<Choice>) -> impl AsyncFnOnce(Instant) -> Choice {
    async move |_| verdict.await.unwrap()
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn stalled() -> (Arc<AtomicBool>, impl AsyncFnOnce(Instant) -> Choice) {
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(dropped.clone());
    (dropped, async move |_| {
        let _flag = flag;
        pending().await
    })
}

async fn written(mut peer: DuplexStream) -> Vec<u8> {
    let mut received = Vec::new();
    peer.read_to_end(&mut received).await.unwrap();
    received
}

#[tokio::test(start_paused = true)]
async fn a_refusal_writes_no_request_and_returns_the_refusal() {
    let exchange_deadline = Instant::now() + BUDGET;
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = asked.clone();
    let decide = async move |deadline: Instant| {
        seen.fetch_add(1, Ordering::SeqCst);
        if deadline == exchange_deadline {
            Verdict::<&str, &str>::Refuse(REFUSAL)
        } else {
            Verdict::Refuse("the decision did not get the exchange deadline")
        }
    };
    let before = handoffs();
    deciding!(decide => exchange, _cancel, peer);
    let outcome = exchange.await;
    assert!(
        matches!(outcome, Decided::Refused(REFUSAL, _)),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "refused");
    assert!(outcome.proves_unsent());
    assert_eq!(asked.load(Ordering::SeqCst), 1, "asked exactly once");
    assert_eq!(handoffs(), before, "a refusal called send_request");
    assert!(written(peer).await.is_empty(), "a refusal wrote");
}

pub(super) fn handoffs() -> usize {
    HANDOFFS.with(std::cell::Cell::get)
}

fn serve(mut peer: DuplexStream) -> JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let mut received = Vec::new();
        let mut buffer = [0; 1024];
        while !received.windows(4).any(|end| end == b"\r\n\r\n") {
            let read = peer.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "the client closed before its request ended");
            received.extend_from_slice(&buffer[..read]);
        }
        peer.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
            .await
            .unwrap();
        peer.read_to_end(&mut received).await.unwrap();
        received
    })
}

#[tokio::test(start_paused = true)]
async fn an_allowed_request_is_handed_off_once_and_its_response_kept() {
    let decide = async |_| Verdict::<&str, &str>::Allow(GRANT);
    let before = handoffs();
    deciding!(decide => exchange, _cancel, peer);
    let peer = serve(peer);
    let outcome = exchange.await;
    assert_eq!(handoffs(), before + 1, "not one send_request call");
    assert_eq!(outcome.label(), "handed.responded", "{outcome:?}");
    assert!(!outcome.proves_unsent());
    let Decided::Handed(GRANT, Handed::Responded(response)) = outcome else {
        unreachable!("checked by the label");
    };
    assert_eq!(response.status(), http::StatusCode::OK);
    assert!(matches!(response.body(), Body::Complete(body) if body == "ok"));
    let received = String::from_utf8(peer.await.unwrap()).unwrap();
    let requests = received.matches("GET /effect HTTP/1.1\r\n").count();
    assert_eq!(requests, 1, "{received}");
}

#[tokio::test(start_paused = true)]
async fn a_decision_pending_at_the_deadline_is_dropped_and_undecided() {
    let (dropped, decide) = stalled();
    let started = Instant::now();
    let before = handoffs();
    deciding!(decide => exchange, _cancel, peer);
    let outcome = exchange.await;
    let elapsed = Instant::now() - started;
    assert_eq!(elapsed, BUDGET, "stopped at the exchange deadline");
    assert!(
        matches!(&outcome, Decided::Undecided(undecided) if undecided.reason() == StartRefusal::DeadlineTooClose),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "undecided.deadline");
    assert!(outcome.proves_unsent());
    assert_eq!(
        handoffs(),
        before,
        "an undecided exchange called send_request"
    );
    assert!(dropped.load(Ordering::SeqCst), "the decision survived");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

#[tokio::test(start_paused = true)]
async fn cancellation_while_deciding_drops_the_decision_and_is_undecided() {
    let (dropped, decide) = stalled();
    let before = handoffs();
    deciding!(decide => exchange, cancel, peer);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    assert!(!dropped.load(Ordering::SeqCst), "dropped while pending");
    cancel.store(true, Ordering::SeqCst);
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("cancellation did not stop the exchange");
    };
    assert_eq!(outcome.label(), "undecided.cancelled", "{outcome:?}");
    assert_eq!(
        handoffs(),
        before,
        "an undecided exchange called send_request"
    );
    assert!(dropped.load(Ordering::SeqCst), "the decision survived");
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}

#[tokio::test(start_paused = true)]
async fn cancellation_wins_over_the_deadline_while_the_decision_is_pending() {
    let (_dropped, decide) = stalled();
    let before = handoffs();
    deciding!(decide => exchange, cancel, _peer);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    cancel.store(true, Ordering::SeqCst);
    advance(BUDGET).await;
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("neither stop ended the exchange");
    };
    assert_eq!(outcome.label(), "undecided.cancelled", "{outcome:?}");
    assert_eq!(
        handoffs(),
        before,
        "an undecided exchange called send_request"
    );
}

#[derive(Clone, Copy, Debug)]
enum Stop {
    Deadline,
    Cancellation,
}

async fn verdict_ready_with(verdict: Choice, stop: Stop) -> Decided {
    let (answer, answers) = oneshot::channel();
    deciding!(answered_by(answers) => exchange, cancel, peer);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    answer.send(verdict).unwrap();
    match stop {
        Stop::Deadline => advance(BUDGET).await,
        Stop::Cancellation => cancel.store(true, Ordering::SeqCst),
    }
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("{stop:?}: the exchange kept going");
    };
    assert!(written(peer).await.is_empty(), "{stop:?}: wrote");
    outcome
}

#[tokio::test(start_paused = true)]
async fn a_completed_decision_is_reported_even_when_a_stop_is_ready_in_the_same_poll() {
    let before = handoffs();
    for stop in [Stop::Deadline, Stop::Cancellation] {
        let refused = verdict_ready_with(Verdict::Refuse(REFUSAL), stop).await;
        let refused_kept = matches!(refused, Decided::Refused(REFUSAL, _));
        assert!(refused_kept, "{stop:?}: {refused:?}");
        let allowed = verdict_ready_with(Verdict::Allow(GRANT), stop).await;
        let expected = match stop {
            Stop::Deadline => UnsentReason::DeadlineTooClose,
            Stop::Cancellation => UnsentReason::Cancelled,
        };
        assert!(
            matches!(&allowed, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == expected),
            "{stop:?}: {allowed:?}"
        );
        assert!(allowed.proves_unsent());
    }
    assert_eq!(
        handoffs(),
        before,
        "a verdict at a stop called send_request"
    );
}

async fn allowed_after_a_poll_lasting(elapsed: Duration) -> (Decided, Vec<u8>) {
    let decide = async move |_| {
        let clock = advance(elapsed);
        tokio::pin!(clock);
        poll_fn(|cx| {
            let _ = clock.as_mut().poll(cx);
            Poll::Ready(Verdict::<&str, &str>::Allow(GRANT))
        })
        .await
    };
    deciding!(decide => exchange, _cancel, peer);
    let outcome = exchange.await;
    (outcome, written(peer).await)
}

#[tokio::test(start_paused = true)]
async fn an_allow_verdict_after_the_deadline_never_hands_off() {
    let late = BUDGET + Duration::from_millis(1);
    let before = handoffs();
    let (outcome, received) = allowed_after_a_poll_lasting(late).await;
    assert!(
        matches!(&outcome, Decided::AllowedUnsent(GRANT, unsent) if unsent.reason() == UnsentReason::DeadlineTooClose),
        "{outcome:?}"
    );
    assert_eq!(outcome.label(), "allowed_unsent.deadline");
    assert_eq!(handoffs(), before, "a late verdict called send_request");
    assert!(received.is_empty(), "a late verdict handed off");
    let (on_time, received) = allowed_after_a_poll_lasting(Duration::ZERO).await;
    assert!(
        matches!(
            on_time,
            Decided::Handed(GRANT, Handed::Unknown(UnknownReason::Deadline))
        ),
        "{on_time:?}"
    );
    let handed_off = received.starts_with(b"GET /effect HTTP/1.1\r\n");
    assert!(handed_off, "the control was not handed off");
}

#[tokio::test(start_paused = true)]
async fn dropping_the_exchange_while_deciding_drops_the_decision_and_the_connection() {
    let (dropped, decide) = stalled();
    let peer = {
        deciding!(decide => exchange, _cancel, peer);
        assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
        peer
    };
    assert!(dropped.load(Ordering::SeqCst), "the decision survived");
    assert!(written(peer).await.is_empty(), "a dropped exchange wrote");
}

#[tokio::test(start_paused = true)]
async fn the_decision_is_polled_only_by_the_exchange() {
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = polls.clone();
    let decide = async move |_| {
        poll_fn(|cx| {
            counted.fetch_add(1, Ordering::SeqCst);
            cx.waker().wake_by_ref();
            Poll::<Choice>::Pending
        })
        .await
    };
    deciding!(decide => exchange, _cancel, _peer);
    assert!(poll_once(exchange.as_mut()).await.is_pending(), "too soon");
    let before = polls.load(Ordering::SeqCst);
    assert_eq!(before, 1, "the first exchange poll invoked and polled it");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let after = polls.load(Ordering::SeqCst);
    assert_eq!(after, before, "something else polled the decision");
}

mod ended;
