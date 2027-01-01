// What the connection relies on Hyper to do, each shown on plain Hyper, so that a
// version that stops doing it fails here. The rest is pinned through the server:
// `closing_answer_never_promises_keep_alive` (a graceful shutdown before the
// head), `malformed_bytes_hyper_already_holds_leave_the_queued_answer_alone`
// (one on the turn Hyper is left), `request_hyper_only_buffered_is_read_after_the_close`
// (`into_parts` gives what was read) and
// `arrived_upload_not_yet_taken_is_cut_with_an_error_not_shortened` (dropping the
// connection cuts an upload with an error).
use super::*;
use futures_util::{StreamExt, stream};
use http_body::{Frame, SizeHint};
use std::sync::Mutex;
use tokio::io::{DuplexStream, duplex};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    // Hyper dropped the answer's body.
    Dropped,
    // The transport was asked to flush, or to shut down, having taken so many
    // bytes.
    Flush(usize),
    Shutdown(usize),
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<Event>>>);

impl Log {
    fn push(&self, event: Event) {
        crate::lock(&self.0).push(event);
    }

    fn events(&self) -> Vec<Event> {
        crate::lock(&self.0).clone()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Writes {
    Vectored,
    Plain,
}

#[derive(Clone, Copy, PartialEq)]
enum Flushes {
    Pass,
    // Stay pending, as the connection's do once it hands over.
    Held,
}

struct Wire {
    io: DuplexStream,
    taken: usize,
    writes: Writes,
    flushes: Flushes,
    log: Log,
}

impl AsyncRead for Wire {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl Wire {
    fn count(&mut self, written: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if let Poll::Ready(Ok(written)) = &written {
            self.taken += written;
        }
        written
    }
}

impl AsyncWrite for Wire {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.io).poll_write(cx, buf);
        self.count(written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.count(written)
    }

    fn is_write_vectored(&self) -> bool {
        self.writes == Writes::Vectored
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.log.push(Event::Flush(self.taken));
        if self.flushes == Flushes::Held {
            return Poll::Pending;
        }
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.log.push(Event::Shutdown(self.taken));
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

struct Watched {
    inner: Body,
    log: Log,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.log.push(Event::Dropped);
    }
}

impl http_body::Body for Watched {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, axum::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

const LENGTH: usize = 65536;

fn sized() -> Response {
    Response::new(Body::from("x".repeat(LENGTH)))
}

fn empty() -> Response {
    Response::new(Body::empty())
}

// Of unknown length, with a wait between its parts.
fn streamed() -> Response {
    let parts = stream::unfold(0, |part| async move {
        if part == 1 {
            tokio::task::yield_now().await;
        }
        (part < 4).then(|| (Ok::<_, io::Error>("x".repeat(LENGTH / 4)), part + 1))
    });
    Response::new(Body::from_stream(parts))
}

fn fails() -> Response {
    let parts = [Ok("x"), Err(io::Error::other("broken"))];
    Response::new(Body::from_stream(stream::iter(parts)))
}

fn fails_late() -> Response {
    let first = stream::once(async { Ok("x") });
    let then = stream::once(async {
        tokio::task::yield_now().await;
        Err(io::Error::other("broken"))
    });
    Response::new(Body::from_stream(first.chain(then)))
}

fn ends_short() -> Response {
    let parts = stream::iter([Ok::<_, io::Error>("x")]);
    ([("content-length", "9")], Body::from_stream(parts)).into_response()
}

// Ends in trailers, behind more than Hyper buffers, which has left by the time
// they come.
struct Trailed {
    step: u8,
    pause: Pin<Box<tokio::time::Sleep>>,
}

impl http_body::Body for Trailed {
    type Data = axum::body::Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, io::Error>>> {
        if self.step == 1 {
            ready!(self.pause.as_mut().poll(cx));
        }
        self.step += 1;
        Poll::Ready(match self.step {
            1 => Some(Ok(Frame::data("x".repeat(LONG).into()))),
            2 => {
                let mut trailers = axum::http::HeaderMap::new();
                trailers.insert("sum", HeaderValue::from_static("1"));
                Some(Ok(Frame::trailers(trailers)))
            }
            _ => None,
        })
    }
}

const LONG: usize = 1 << 20;

// The peer has not asked for trailers, so Hyper leaves them out and encodes the
// last chunk behind the drop of the body.
fn trailed() -> Response {
    let pause = Box::pin(tokio::time::sleep(Duration::from_secs(1)));
    Response::new(Body::new(Trailed { step: 0, pause }))
}

const GET_CLOSE: &str = "GET / HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n";
// A body that never comes, which the service drops.
const GIVEN_UP: &str = "POST / HTTP/1.1\r\nHost: t\r\nContent-Length: 9\r\n\r\n";

struct Ran {
    wire: String,
    events: Vec<Event>,
    // `None` while Hyper still waits.
    ended_well: Option<bool>,
}

impl Ran {
    fn behind_the_drop(&self) -> &[Event] {
        let dropped = |event: &Event| *event == Event::Dropped;
        let at = self.events.iter().position(dropped).expect("never dropped");
        assert_eq!(self.events.iter().filter(|event| dropped(event)).count(), 1);
        &self.events[at + 1..]
    }
}

// One request served by plain Hyper over a transport that takes little at a time.
async fn hyper_serves(
    request: &str,
    (writes, flushes): (Writes, Flushes),
    answer: fn() -> Response,
) -> Ran {
    let (mut client, server) = duplex(64);
    let log = Log::default();
    let wire = Wire {
        io: server,
        taken: 0,
        writes,
        flushes,
        log: log.clone(),
    };
    let seen = log.clone();
    let service = service_fn(move |request: Request<Incoming>| {
        drop(request);
        let log = seen.clone();
        async move { Ok::<_, Infallible>(answer().map(|inner| Watched { inner, log })) }
    });
    let connection = http1::Builder::new().serve_connection(TokioIo::new(wire), service);
    let mut connection = tokio::spawn(connection);
    client.write_all(request.as_bytes()).await.unwrap();
    let mut wire = Vec::new();
    let _ = timeout(Duration::from_secs(5), client.read_to_end(&mut wire)).await;
    let ended = timeout(Duration::from_secs(5), &mut connection).await;
    Ran {
        wire: String::from_utf8(wire).unwrap(),
        events: log.events(),
        ended_well: ended.ok().map(|ended| ended.unwrap().is_ok()),
    }
}

// The server takes the answer from Hyper once Hyper drops its body: all of it is
// encoded by then, Hyper asks for a flush behind it, and asks for one only with
// nothing left in its own buffer.
#[tokio::test(start_paused = true)]
async fn hyper_flushes_only_behind_the_whole_answer_once_it_has_dropped_its_body() {
    let head = "HEAD / HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n";
    let old = "GET / HTTP/1.0\r\n\r\n";
    for (name, request, answer, length) in [
        ("sized", GET_CLOSE, sized as fn() -> Response, LENGTH),
        ("streamed", GET_CLOSE, streamed, LENGTH),
        ("until close", old, streamed, LENGTH),
        ("empty", GET_CLOSE, empty, 0),
        ("to HEAD", head, sized, 0),
        ("trailers left out", GET_CLOSE, trailed, LONG),
        // The connection goes back to idle on this flush.
        (
            "kept",
            "GET / HTTP/1.1\r\nHost: t\r\n\r\n",
            streamed,
            LENGTH,
        ),
    ] {
        for writes in [Writes::Vectored, Writes::Plain] {
            let ran = hyper_serves(request, (writes, Flushes::Pass), answer).await;
            let case = format!("{name} {writes:?}: {:?}", ran.events);
            assert_eq!(ran.wire.matches('x').count(), length, "{case}");
            let chunked = ran.wire.contains("transfer-encoding: chunked");
            assert!(!chunked || ran.wire.ends_with("\r\n0\r\n\r\n"), "{case}");
            let behind = ran.behind_the_drop();
            let whole = Event::Flush(ran.wire.len());
            assert!(behind.contains(&whole), "{case}");
            let early = behind
                .iter()
                .any(|event| matches!(event, Event::Flush(taken) if *taken != ran.wire.len()));
            assert!(!early, "{case}");
        }
    }
}

// A retirement can find Hyper in the middle of an answer. Told then, it goes on
// reading the upload, which the peer may have to finish before it takes the rest.
#[tokio::test(start_paused = true)]
async fn hyper_told_while_it_takes_an_answer_still_reads_the_upload() {
    for (version, asks) in [("1.1", ""), ("1.1", "Connection: close\r\n"), ("1.0", "")] {
        let (mut client, server) = duplex(4096);
        let (taken, upload) = tokio::sync::oneshot::channel();
        let taken = Arc::new(Mutex::new(Some(taken)));
        let service = service_fn(move |request: Request<Incoming>| {
            let taken = crate::lock(&taken).take().unwrap();
            tokio::spawn(async move {
                let body = Body::new(request.into_body());
                let read = axum::body::to_bytes(body, 100).await;
                taken.send(read.map(|read| read.len()).ok()).unwrap();
            });
            let first = stream::once(async { Ok::<_, io::Error>("first") });
            let never = first.chain(stream::pending());
            async move { Ok::<_, Infallible>(Response::new(Body::from_stream(never))) }
        });
        let mut connection = http1::Builder::new().serve_connection(TokioIo::new(server), service);
        let tell = Arc::new(Notify::new());
        let told = tell.clone();
        let served = tokio::spawn(async move {
            tokio::select! {
                _ = &mut connection => return,
                () = told.notified() => {}
            }
            Pin::new(&mut connection).graceful_shutdown();
            let _ = connection.await;
        });
        client
            .write_all(
                format!("POST / HTTP/{version}\r\nHost: t\r\n{asks}Content-Length: 9\r\n\r\na")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut wire = Vec::new();
        while !wire.windows(5).any(|part| part == b"first") {
            wire.push(client.read_u8().await.unwrap());
        }
        tell.notify_one();
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        client.write_all(b"bbbbbbbb").await.unwrap();
        let read = timeout(Duration::from_secs(5), upload).await;
        assert_eq!(
            read.expect("the upload was left").unwrap(),
            Some(9),
            "{version} {asks:?}"
        );
        served.abort();
    }
}

// A body that fails, or whose stream ends before the length it declared, is not
// taken for a sent one: Hyper asks for no flush behind the body it drops.
#[tokio::test(start_paused = true)]
async fn hyper_asks_for_no_flush_behind_a_failed_answer() {
    for (name, answer) in [
        ("fails", fails as fn() -> Response),
        ("fails late", fails_late),
        ("ends short", ends_short),
    ] {
        let transport = (Writes::Vectored, Flushes::Pass);
        let ran = hyper_serves(GET_CLOSE, transport, answer).await;
        assert_eq!(ran.ended_well, Some(false), "{name}");
        assert_eq!(ran.behind_the_drop(), [], "{name}: {:?}", ran.events);
    }
}

// A request body given up leaves Hyper done as soon as the answer is encoded.
// It shuts the transport down only behind a flush of all it holds, so while the
// connection keeps that flush pending, the transport stays open.
#[tokio::test(start_paused = true)]
async fn hyper_shuts_down_only_behind_a_flush() {
    for writes in [Writes::Vectored, Writes::Plain] {
        let ran = hyper_serves(GIVEN_UP, (writes, Flushes::Pass), sized).await;
        assert_eq!(ran.wire.matches('x').count(), LENGTH);
        let all = ran.wire.len();
        assert!(
            ran.events
                .ends_with(&[Event::Flush(all), Event::Shutdown(all)]),
            "{:?}",
            ran.events
        );

        let held = hyper_serves(GIVEN_UP, (writes, Flushes::Held), sized).await;
        assert_eq!(held.wire.len(), all);
        assert_eq!(held.ended_well, None);
        let shut = held
            .events
            .iter()
            .any(|event| matches!(event, Event::Shutdown(_)));
        assert!(!shut, "{:?}", held.events);
    }
}
