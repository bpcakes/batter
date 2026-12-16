use crate::{
    client::Client,
    decided::{Handed, NotAsked},
    exchange::{
        BodyFailure, ConnectFailure, Exchange, IncompleteBody, NotDispatched, NotStarted,
        PartialResponse, Response, StartRefusal, UnknownReason,
    },
    limits::ResponseLimit,
    transport::{self, Gate, Io},
};
use bytes::Bytes;
use http::HeaderMap;
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{
    future::{Future, poll_fn},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::time::{Instant, Sleep, sleep_until};

mod buffer;
pub(crate) mod decided;

use buffer::ZeroizingBuffer;

/// Margin kept before the caller's deadline so outcome classification precedes an outer
/// timer (best-effort across blocking polls); reserve outcome-recording time separately.
pub const RESERVE: Duration = Duration::from_millis(50);

/// The shortest window in which connection establishment will begin.
pub const MINIMUM_ATTEMPT: Duration = Duration::from_millis(50);

const PREALLOCATE_MAX: usize = 1024 * 1024;

pub(crate) type Connected<I> = (
    http1::SendRequest<Full<Bytes>>,
    http1::Connection<I, Full<Bytes>>,
);

type Owned<'g> = TokioIo<Box<dyn Io + 'g>>;

pub(crate) async fn run<C, F>(
    client: Client,
    request: http::Request<Full<Bytes>>,
    deadline: Instant,
    limit: ResponseLimit,
    cancelled: C,
    is_cancelled: F,
) -> Exchange
where
    C: Future<Output = ()>,
    F: Fn() -> bool + Sync,
{
    let gate = match open(deadline, is_cancelled) {
        Ok(gate) => gate,
        Err(reason) => return not_started(reason),
    };
    let timer = sleep_until(gate.deadline);
    tokio::pin!(timer, cancelled);
    let connect_deadline = Instant::now() + client.connect_timeout;
    let established = establish(
        &client,
        &gate,
        connect_deadline,
        timer.as_mut(),
        cancelled.as_mut(),
    );
    match established.await {
        Ok(connected) => send_on(connected, request, &gate, limit, timer, cancelled).await,
        Err(failure) => failure.into_exchange(),
    }
}

fn open<F: Fn() -> bool>(deadline: Instant, is_cancelled: F) -> Result<Gate<F>, StartRefusal> {
    let Some(exchange_deadline) = deadline.checked_sub(RESERVE) else {
        return Err(StartRefusal::DeadlineTooClose);
    };
    let gate = Gate {
        deadline: exchange_deadline,
        is_cancelled,
    };
    if let Some(reason) = gate.stopped() {
        return Err(reason);
    }
    if exchange_deadline.saturating_duration_since(Instant::now()) < MINIMUM_ATTEMPT {
        return Err(StartRefusal::DeadlineTooClose);
    }
    Ok(gate)
}

async fn establish<'g, C, F>(
    client: &Client,
    gate: &'g Gate<F>,
    connect_deadline: Instant,
    timer: Pin<&mut Sleep>,
    cancelled: Pin<&mut C>,
) -> Result<Connected<Owned<'g>>, SetupFailure>
where
    C: Future<Output = ()>,
    F: Fn() -> bool + Sync,
{
    let connect = async {
        let io = transport::connect(client, gate, connect_deadline).await?;
        http1::handshake(TokioIo::new(io))
            .await
            .map_err(std::io::Error::other)
    };
    await_setup(connect, gate, connect_deadline, timer, cancelled).await
}

enum SetupFailure {
    Stopped(StartRefusal),
    Connection(ConnectFailure),
}

impl SetupFailure {
    fn into_exchange(self) -> Exchange {
        match self {
            Self::Stopped(reason) => not_started(reason),
            Self::Connection(failure) => not_dispatched(failure),
        }
    }

    fn into_not_asked(self) -> NotAsked {
        match self {
            Self::Stopped(reason) => NotAsked::NotStarted(NotStarted::new(reason)),
            Self::Connection(failure) => NotAsked::NotDispatched(NotDispatched::new(failure)),
        }
    }
}

async fn await_setup<T, S, C, F>(
    connect: S,
    gate: &Gate<F>,
    connect_deadline: Instant,
    mut timer: Pin<&mut Sleep>,
    mut cancelled: Pin<&mut C>,
) -> Result<T, SetupFailure>
where
    S: Future<Output = std::io::Result<T>>,
    C: Future<Output = ()>,
    F: Fn() -> bool,
{
    let connect_timer = sleep_until(connect_deadline);
    tokio::pin!(connect_timer);
    // Before handoff, stopping wins even over a ready connection. No HTTP
    // request has been submitted, regardless of TCP/TLS progress.
    let established = tokio::select! {
        biased;
        () = &mut cancelled => return Err(SetupFailure::Stopped(StartRefusal::Cancelled)),
        () = &mut timer => return Err(SetupFailure::Stopped(StartRefusal::DeadlineTooClose)),
        () = &mut connect_timer => return Err(SetupFailure::Connection(ConnectFailure::TimedOut)),
        result = connect => result,
    };
    // A setup poll can block (for example the platform certificate verifier).
    // Recheck clocks before accepting its result, even if its timer was pending
    // when the poll began. No late successful setup may extend either budget.
    if let Some(reason) = gate.stopped() {
        return Err(SetupFailure::Stopped(reason));
    }
    if Instant::now() >= connect_deadline {
        return Err(SetupFailure::Connection(ConnectFailure::TimedOut));
    }
    match established {
        Ok(connection) => Ok(connection),
        Err(error) => Err(SetupFailure::Connection(
            if error.kind() == std::io::ErrorKind::TimedOut {
                ConnectFailure::TimedOut
            } else {
                ConnectFailure::Failed
            },
        )),
    }
}

pub(crate) async fn send_on<C, F, I>(
    (mut sender, connection): Connected<I>,
    request: http::Request<Full<Bytes>>,
    gate: &Gate<F>,
    limit: ResponseLimit,
    timer: Pin<&mut Sleep>,
    cancelled: Pin<&mut C>,
) -> Exchange
where
    C: Future<Output = ()>,
    F: Fn() -> bool,
    I: hyper::rt::Read + hyper::rt::Write + Unpin,
{
    // The real commit point: no await between this check and send_request,
    // which synchronously hands the request to this owned connection.
    if let Some(reason) = gate.stopped() {
        return not_started(reason);
    }
    let pending = sender.send_request(request);
    let mut driver = Driver::Running(connection);
    match conclude(pending, &mut driver, limit, timer, cancelled).await {
        Handed::Unknown(reason) => Exchange::Unknown(reason),
        Handed::PartialResponse(partial) => Exchange::PartialResponse(partial),
        Handed::Responded(response) => Exchange::Responded(response),
    }
}

async fn conclude<P, C, D>(
    pending: P,
    driver: &mut Driver<D>,
    limit: ResponseLimit,
    mut timer: Pin<&mut Sleep>,
    mut cancelled: Pin<&mut C>,
) -> Handed
where
    P: Future<Output = hyper::Result<http::Response<Incoming>>>,
    C: Future<Output = ()>,
    D: Future + Unpin,
{
    let response = tokio::select! {
        biased;
        result = drive(pending, driver) => match result {
            Ok(response) => response,
            Err(_) => return Handed::Unknown(UnknownReason::Transport),
        },
        () = &mut cancelled => return Handed::Unknown(UnknownReason::Cancelled),
        () = &mut timer => return Handed::Unknown(UnknownReason::Deadline),
    };
    let status = response.status();
    let headers = sensitive(response.headers());
    match read_body(response.into_body(), limit, timer, cancelled, driver).await {
        Ok(body) => Handed::Responded(Response {
            status,
            headers,
            body,
        }),
        Err(failure) => Handed::PartialResponse(PartialResponse {
            status,
            headers,
            failure,
        }),
    }
}

fn not_started(reason: StartRefusal) -> Exchange {
    Exchange::NotStarted(NotStarted::new(reason))
}

fn not_dispatched(failure: ConnectFailure) -> Exchange {
    Exchange::NotDispatched(NotDispatched::new(failure))
}

enum Driver<D> {
    Running(D),
    Finished,
}

impl<D: Future + Unpin> Driver<D> {
    fn poll(&mut self, cx: &mut Context<'_>) {
        if let Self::Running(connection) = self
            && Pin::new(connection).poll(cx).is_ready()
        {
            *self = Self::Finished;
        }
    }
}

// Drive both halves in this task. Re-poll the receiver after the connection
// so a response it just published is observed before interruption.
async fn drive<F: Future, D: Future + Unpin>(future: F, driver: &mut Driver<D>) -> F::Output {
    tokio::pin!(future);
    poll_fn(|cx| {
        if let Poll::Ready(value) = future.as_mut().poll(cx) {
            return Poll::Ready(value);
        }
        driver.poll(cx);
        future.as_mut().poll(cx)
    })
    .await
}

fn sensitive(headers: &HeaderMap) -> HeaderMap {
    let mut copy = headers.clone();
    for value in copy.values_mut() {
        value.set_sensitive(true);
    }
    copy
}

async fn read_body<C: Future<Output = ()>, D: Future + Unpin>(
    mut body: Incoming,
    limit: ResponseLimit,
    mut timer: Pin<&mut Sleep>,
    mut cancelled: Pin<&mut C>,
    driver: &mut Driver<D>,
) -> Result<Bytes, IncompleteBody> {
    use hyper::body::Body as _;
    let limit = limit.bytes();
    let declared = body.size_hint().exact();
    if declared.is_some_and(|length| length > limit as u64) {
        return Err(IncompleteBody::TooLarge);
    }
    let capacity = declared.map_or(0, |length| (length as usize).min(PREALLOCATE_MAX));
    let mut buffer = ZeroizingBuffer::with_capacity(capacity);
    loop {
        tokio::select! {
            biased;
            frame = drive(body.frame(), driver) => match frame {
                Some(Ok(frame)) => {
                    let Ok(chunk) = frame.into_data() else { continue };
                    if buffer.append(&chunk, limit).is_err() {
                        return Err(IncompleteBody::TooLarge);
                    }
                }
                None => return Ok(buffer.into_bytes()),
                Some(Err(_)) => return Err(IncompleteBody::Failed(BodyFailure::Transport)),
            },
            () = &mut cancelled => return Err(IncompleteBody::Failed(BodyFailure::Cancelled)),
            () = &mut timer => return Err(IncompleteBody::Failed(BodyFailure::Deadline)),
        }
    }
}

#[cfg(test)]
mod body_storage_tests;
#[cfg(test)]
mod tests;
