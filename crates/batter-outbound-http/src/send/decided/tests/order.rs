//! The decision phase's documented order within one poll: the idle
//! connection, then the decision, then the cancellation future and then the
//! timer, with the gate read after both stop sources. The timer cannot report
//! its own poll, so each test first polls it with a waker of its own. Tokio
//! 1.54.1 drops that waker inside the exchange's poll of the timer, when that
//! poll registers another (`runtime/time/entry.rs:145`,
//! `sync/task/atomic_waker.rs`), so the waker's last drop marks the timer poll.

use super::*;
use std::sync::Mutex;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// What one exchange poll touched, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Read,
    Decision,
    Cancellation,
    Timer,
}

type Log = Arc<Mutex<Vec<Step>>>;

/// Record `step` unless it repeats the last one, so several reads in a row
/// count once.
fn record(log: &Log, step: Step) {
    let mut steps = log.lock().unwrap();
    if steps.last() != Some(&step) {
        steps.push(step);
    }
}

/// Duplex I/O that records each read the connection makes.
struct Logged {
    inner: DuplexStream,
    log: Log,
}

impl AsyncRead for Logged {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        record(&self.log, Step::Read);
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Logged {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A waker whose last drop records the timer's poll.
struct RecordsOnLastDrop(Log);

#[allow(
    clippy::manual_noop_waker,
    reason = "waking does nothing; its last drop records the timer poll"
)]
impl Wake for RecordsOnLastDrop {
    fn wake(self: Arc<Self>) {}
}

impl Drop for RecordsOnLastDrop {
    fn drop(&mut self) {
        record(&self.0, Step::Timer);
    }
}

/// One poll of a pending decision drives the idle connection, then the
/// decision, then the cancellation future and then the timer, as documented.
#[tokio::test(start_paused = true)]
async fn one_poll_drives_the_connection_then_the_decision_then_cancellation_then_the_timer() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let cancel = AtomicBool::new(false);
    let gate = gate(&cancel);
    let (stream, peer) = tokio::io::duplex(4096);
    let logged = Logged {
        inner: stream,
        log: log.clone(),
    };
    let connection = http1::handshake(TokioIo::new(logged)).await.unwrap();
    let mut timer = Box::pin(sleep_until(gate.deadline));
    {
        let first = Waker::from(Arc::new(RecordsOnLastDrop(log.clone())));
        let registered = timer.as_mut().poll(&mut Context::from_waker(&first));
        assert!(registered.is_pending(), "the timer fired early");
    }
    assert!(
        log.lock().unwrap().is_empty(),
        "something ran before the exchange"
    );
    let cancelled = poll_fn(|_| {
        record(&log, Step::Cancellation);
        Poll::<()>::Pending
    });
    tokio::pin!(cancelled);
    let decision = poll_fn(|_| {
        record(&log, Step::Decision);
        Poll::<Choice>::Pending
    });
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer.as_mut(),
        cancelled,
        |_| Ok(((), decision)),
    );
    tokio::pin!(exchange);
    assert!(
        poll_once(exchange.as_mut()).await.is_pending(),
        "nothing should end this poll"
    );
    assert_eq!(
        *log.lock().unwrap(),
        [Step::Read, Step::Decision, Step::Cancellation, Step::Timer],
        "the decision phase's poll order"
    );
    drop(peer);
}

/// What the cancellation waiter saw when the exchange polled it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observed {
    NotPolled,
    Clear,
    Cancelled,
}

/// A waker whose last drop sets the cancellation flag. The timer below holds
/// its last reference until the exchange's own poll of the timer replaces it.
struct CancelsOnLastDrop(Arc<AtomicBool>);

#[allow(
    clippy::manual_noop_waker,
    reason = "waking does nothing; its last drop sets the cancellation flag"
)]
impl Wake for CancelsOnLastDrop {
    fn wake(self: Arc<Self>) {}
}

impl Drop for CancelsOnLastDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// The stop sources are polled in their documented order, cancellation and
/// then the timer, and the gate is read after both. Here the stop arrives
/// during the timer poll itself. The timer was first polled with a waker of
/// its own whose last drop sets the cancellation flag, and the timer drops
/// that waker when the exchange's poll registers another (Tokio 1.54.1
/// `runtime/time/entry.rs` and `sync/task/atomic_waker.rs`). The cancellation
/// waiter, polled before the timer, must have seen the flag clear, and the gate
/// read after the timer must end that same poll.
#[tokio::test(start_paused = true)]
async fn a_cancellation_arriving_during_the_timer_poll_ends_that_poll() {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let gate = Gate {
        deadline: Instant::now() + BUDGET,
        is_cancelled: move || flag.load(Ordering::SeqCst),
    };
    let (connection, peer) = idle().await;
    let mut timer = Box::pin(sleep_until(gate.deadline));
    {
        let first = Waker::from(Arc::new(CancelsOnLastDrop(cancel.clone())));
        let registered = timer.as_mut().poll(&mut Context::from_waker(&first));
        assert!(registered.is_pending(), "the timer fired early");
    }
    assert!(
        !cancel.load(Ordering::SeqCst),
        "the timer did not keep its first waker"
    );
    let observed = std::cell::Cell::new(Observed::NotPolled);
    let cancelled = poll_fn(|_| {
        observed.set(if cancel.load(Ordering::SeqCst) {
            Observed::Cancelled
        } else {
            Observed::Clear
        });
        Poll::<()>::Pending
    });
    tokio::pin!(cancelled);
    let before = super::super::HANDOFFS.with(std::cell::Cell::get);
    let silent = |_| Ok(((), pending::<Choice>()));
    let exchange = decide_on(
        connection,
        request(),
        &gate,
        limit(),
        timer.as_mut(),
        cancelled,
        silent,
    );
    tokio::pin!(exchange);
    let Poll::Ready(outcome) = poll_once(exchange.as_mut()).await else {
        panic!("a cancellation that arrived during the timer poll did not end that poll");
    };
    assert_eq!(outcome.label(), "undecided.cancelled", "{outcome:?}");
    assert_eq!(
        observed.get(),
        Observed::Clear,
        "the stop did not arrive after the cancellation waiter's poll"
    );
    assert_eq!(
        super::super::HANDOFFS.with(std::cell::Cell::get),
        before,
        "an undecided exchange called send_request"
    );
    assert!(
        written(peer).await.is_empty(),
        "an undecided exchange wrote"
    );
}
