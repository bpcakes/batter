"""External HTTP/2 consumer controls for supervised shutdown transport teardown."""

from __future__ import annotations

import re
from pathlib import Path

SELECTED = ("axum",)
PACKAGE_LINTS = '[lints.rust]\nwarnings = "deny"\n'

TEST_SOURCE = r'''use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, Request},
    http::{StatusCode, Version, header},
    response::IntoResponse,
    routing::get,
    serve::Listener,
};
use batter::{
    axum::{
        AssembledHttp, GuardedRouter, HttpBoundary, RequestPolicy, ResponseConstructionBudget,
        low_level::ForcedCloseIo,
    },
    cleanup::{CleanupBudget, SkipReason},
    lifecycle::{ShutdownBudget, ShutdownHandle, Supervisor},
};
use http_body::{Body as _, Frame};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::upgrade::downcast,
};
use std::{
    convert::Infallible,
    future::{Future, poll_fn},
    io::{self, IoSlice},
    net::SocketAddr,
    pin::{Pin, pin},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);
const SHORT_DRAIN: Duration = Duration::from_millis(50);
const SHORT_CANCEL: Duration = Duration::from_millis(400);
const FORCED_ABORT_CANCEL: Duration = Duration::from_millis(800);
const LONG_CANCEL: Duration = Duration::from_secs(2);

const UPGRADE_HEAD: &[u8] =
    b"GET /upgrade HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: raw\r\n\r\n";
const EARLY: &[u8] = b"early;";

struct SlowDrop {
    dropping: Option<oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
    hold: Duration,
    destroyed: Arc<AtomicBool>,
}

impl Drop for SlowDrop {
    fn drop(&mut self) {
        if let Some(dropping) = self.dropping.take() {
            let _ = dropping.send(());
        }
        let (release, hold) = (&self.release, self.hold);
        let _ = tokio::task::block_in_place(|| release.recv_timeout(hold));
        self.destroyed.store(true, Ordering::SeqCst);
    }
}

struct SlowIo {
    inner: TcpStream,
    wrote: Option<oneshot::Sender<()>>,
    _guard: Option<SlowDrop>,
}

impl SlowIo {
    fn note_write(&mut self, poll: &Poll<io::Result<usize>>) {
        if matches!(poll, Poll::Ready(Ok(n)) if *n > 0)
            && let Some(wrote) = self.wrote.take()
        {
            let _ = wrote.send(());
        }
    }
}

impl AsyncRead for SlowIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for SlowIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.note_write(&poll);
        poll
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.note_write(&poll);
        poll
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct SlowListener {
    inner: TcpListener,
    first: Mutex<Option<(SlowDrop, oneshot::Sender<()>)>>,
}

impl Listener for SlowListener {
    type Io = SlowIo;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (inner, addr) = self.inner.accept().await.unwrap();
        let (guard, wrote) = match self.first.lock().unwrap().take() {
            Some((guard, wrote)) => (Some(guard), Some(wrote)),
            None => (None, None),
        };
        (
            SlowIo {
                inner,
                wrote,
                _guard: guard,
            },
            addr,
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

struct HeldBody {
    first: bool,
    release: oneshot::Receiver<()>,
}

impl http_body::Body for HeldBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if std::mem::take(&mut self.first) {
            return Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"first")))));
        }
        Pin::new(&mut self.release).poll(cx).map(|_| None)
    }
}

#[derive(Clone, Copy)]
enum Registration {
    Plain,
    Peer,
}

struct Served {
    handle: ShutdownHandle,
    address: SocketAddr,
    cleaned: Arc<AtomicBool>,
    observed: Arc<Mutex<Option<bool>>>,
    destroyed: Arc<AtomicBool>,
    dropping: oneshot::Receiver<()>,
    wrote: oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    running: batter::lifecycle::RunningSupervisor,
}

impl Served {
    async fn start(
        registration: Registration,
        drain: Duration,
        cancel: Duration,
        hold: Duration,
        routes: impl FnOnce(GuardedRouter) -> GuardedRouter,
    ) -> Self {
        let cleanup = CleanupBudget::new(WAIT, WAIT, WAIT).unwrap();
        let mut supervisor =
            Supervisor::new(ShutdownBudget::new(drain, cancel, WAIT, cleanup).unwrap());
        let handle = supervisor.handle();
        let destroyed = Arc::new(AtomicBool::new(false));
        let cleaned = Arc::new(AtomicBool::new(false));
        let observed = Arc::new(Mutex::new(None));
        let (finalized, seen, flag) = (cleaned.clone(), observed.clone(), destroyed.clone());
        supervisor
            .on_cleanup("dependency", move || async move {
                *seen.lock().unwrap() = Some(flag.load(Ordering::SeqCst));
                finalized.store(true, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();

        let assembled: AssembledHttp = HttpBoundary::new(RequestPolicy::new(
            handle.operation_admission(),
            ResponseConstructionBudget::new(WAIT).unwrap(),
        ))
        .assemble(routes(GuardedRouter::new()))
        .await
        .unwrap();

        let (dropping_tx, dropping) = oneshot::channel();
        let (wrote_tx, wrote) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = tcp.local_addr().unwrap();
        let listener = SlowListener {
            inner: tcp,
            first: Mutex::new(Some((
                SlowDrop {
                    dropping: Some(dropping_tx),
                    release: released,
                    hold,
                    destroyed: destroyed.clone(),
                },
                wrote_tx,
            ))),
        };
        match registration {
            Registration::Plain => assembled
                .register_in(&mut supervisor, "http", listener)
                .unwrap(),
            Registration::Peer => assembled
                .register_with_connect_info_in(&mut supervisor, "http", listener)
                .unwrap(),
        }
        let running = supervisor.start();
        timeout(WAIT, handle.status().wait_ready())
            .await
            .unwrap()
            .unwrap();
        Self {
            handle,
            address,
            cleaned,
            observed,
            destroyed,
            dropping,
            wrote,
            release,
            running,
        }
    }

    async fn shut_down_while_transport_held(mut self) -> batter::lifecycle::SharedShutdownReport {
        self.handle.request();
        let mut waiting = pin!(self.running.wait());
        timeout(WAIT, async {
            tokio::select! {
                biased;
                report = waiting.as_mut() => {
                    panic!(
                        "shutdown finished before the transport destructor began: {:?}",
                        report
                    );
                }
                entered = &mut self.dropping => entered.unwrap(),
            }
        })
        .await
        .unwrap();

        // Give the runtime and supervisor time to run any premature cleanup
        // before releasing the held transport destructor.
        for _ in 0..8 {
            tokio::task::yield_now().await;
            assert!(
                poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending())).await,
                "shutdown completed while the transport destructor was still held"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending())).await,
            "shutdown completed while the transport destructor was still held"
        );
        assert!(
            !self.cleaned.load(Ordering::SeqCst),
            "cleanup ran while the transport destructor was still held"
        );
        assert_eq!(*self.observed.lock().unwrap(), None);

        self.release.send(()).unwrap();
        let report = timeout(WAIT, waiting).await.unwrap().unwrap();
        assert!(self.destroyed.load(Ordering::SeqCst));
        assert_eq!(
            *self.observed.lock().unwrap(),
            Some(true),
            "cleanup ran before the HTTP/2 transport destructor finished"
        );
        report
    }

    async fn shut_down_aborted_while_transport_held(
        mut self,
    ) -> batter::lifecycle::SharedShutdownReport {
        self.handle.request();
        let mut waiting = pin!(self.running.wait());
        timeout(WAIT, async {
            tokio::select! {
                biased;
                report = waiting.as_mut() => {
                    panic!(
                        "shutdown aborted before the transport destructor began: {:?}",
                        report
                    );
                }
                entered = &mut self.dropping => entered.unwrap(),
            }
        })
        .await
        .unwrap();

        let report = timeout(WAIT, waiting).await.unwrap().unwrap();
        let still_destroying = !self.destroyed.load(Ordering::SeqCst);
        let _ = self.release.send(());
        wait_until_destroyed(&self.destroyed).await;
        assert!(
            still_destroying,
            "the HTTP/2 transport destructor finished before the abort report"
        );
        assert!(!report.is_success(), "{report:?}");
        assert!(report.forced_cancellation, "{report:?}");
        assert_eq!(report.abort_requested, ["http"]);
        assert!(report.all_direct_tasks_joined());
        assert_eq!(report.cleanup.skipped.len(), 1);
        assert_eq!(report.cleanup.skipped[0].name, "dependency");
        assert_eq!(report.cleanup.skipped[0].reason, SkipReason::UnsafeTaskExit);
        assert!(!self.cleaned.load(Ordering::SeqCst));
        report
    }
}

async fn connect_h2(
    address: SocketAddr,
) -> (
    hyper::client::conn::http2::SendRequest<Body>,
    tokio::task::JoinHandle<Result<(), hyper::Error>>,
    SocketAddr,
) {
    let stream = TcpStream::connect(address).await.unwrap();
    let local = stream.local_addr().unwrap();
    let (sender, conn) = hyper::client::conn::http2::handshake(
        TokioExecutor::new(),
        TokioIo::new(stream),
    )
    .await
    .unwrap();
    let driver = tokio::spawn(conn);
    (sender, driver, local)
}

async fn finish_h2_driver(
    sender: hyper::client::conn::http2::SendRequest<Body>,
    mut driver: tokio::task::JoinHandle<Result<(), hyper::Error>>,
    allow_transport_error: bool,
) {
    drop(sender);
    let joined = match timeout(WAIT, &mut driver).await {
        Ok(joined) => joined,
        Err(_) => {
            driver.abort();
            let _ = driver.await;
            panic!("HTTP/2 client driver did not exit within {WAIT:?}");
        }
    };
    let result = joined.expect("HTTP/2 client driver task panicked");
    if !allow_transport_error {
        result.expect("HTTP/2 client driver failed on graceful shutdown");
    }
}

async fn assert_h2_round_trip(
    sender: &mut hyper::client::conn::http2::SendRequest<Body>,
    path: &str,
    expected_body: &str,
) {
    let request = Request::builder()
        .uri(format!("http://localhost{path}"))
        .version(Version::HTTP_2)
        .body(Body::empty())
        .unwrap();
    let response = timeout(WAIT, sender.send_request(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = timeout(
        WAIT,
        axum::body::to_bytes(Body::new(response.into_body()), 1024),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&bytes[..], expected_body.as_bytes());
}

async fn wait_until_destroyed(destroyed: &AtomicBool) {
    timeout(WAIT, async {
        while !destroyed.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

async fn run_graceful_h2_pair(registration: Registration) {
    let within = async {
        let served = Served::start(registration, WAIT, LONG_CANCEL, WAIT, |router| {
            match registration {
                Registration::Plain => router.route(
                    "/",
                    get(|request: Request| async move { format!("{:?}", request.version()) }),
                ),
                Registration::Peer => router.route(
                    "/",
                    get(
                        |ConnectInfo(peer): ConnectInfo<SocketAddr>, request: Request| async move {
                            format!("{:?}:{peer}", request.version())
                        },
                    ),
                ),
            }
        })
        .await;
        let (mut sender, driver, local) = connect_h2(served.address).await;
        let expected = match registration {
            Registration::Plain => "HTTP/2.0".to_owned(),
            Registration::Peer => format!("HTTP/2.0:{local}"),
        };
        assert_h2_round_trip(&mut sender, "/", &expected).await;

        let report = served.shut_down_while_transport_held().await;
        assert!(report.is_success(), "{report:?}");
        assert!(!report.forced_cancellation, "{report:?}");
        assert!(report.abort_requested.is_empty(), "{report:?}");
        assert!(report.all_direct_tasks_joined());
        assert!(report.cleanup.skipped.is_empty(), "{report:?}");
        finish_h2_driver(sender, driver, false).await;
    };

    let aborted = async {
        let served = Served::start(registration, SHORT_DRAIN, SHORT_CANCEL, WAIT, |router| {
            router.route(
                "/",
                get(|request: Request| async move { format!("{:?}", request.version()) }),
            )
        })
        .await;
        let (mut sender, driver, _) = connect_h2(served.address).await;
        assert_h2_round_trip(&mut sender, "/", "HTTP/2.0").await;

        let _ = served.shut_down_aborted_while_transport_held().await;
        finish_h2_driver(sender, driver, true).await;
    };

    tokio::join!(within, aborted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_graceful_shutdown_waits_for_held_transport_destructor_or_skips_on_abort() {
    run_graceful_h2_pair(Registration::Plain).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_peer_server_cleanup_waits_for_held_transport_destructor_or_skips_on_abort() {
    run_graceful_h2_pair(Registration::Peer).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_forced_close_cleanup_waits_for_held_transport_destructor_or_skips_on_abort() {
    let within = async {
        let (body_release, body_released) = oneshot::channel();
        let body = Arc::new(Mutex::new(Some(HeldBody {
            first: true,
            release: body_released,
        })));
        let served = Served::start(
            Registration::Plain,
            SHORT_DRAIN,
            LONG_CANCEL,
            WAIT,
            |router| {
                router.route(
                    "/",
                    get(move || async move { Body::new(body.lock().unwrap().take().unwrap()) }),
                )
            },
        )
        .await;
        let (mut sender, driver, _) = connect_h2(served.address).await;
        let request = Request::builder()
            .uri("http://localhost/")
            .version(Version::HTTP_2)
            .body(Body::empty())
            .unwrap();
        let response = timeout(WAIT, sender.send_request(request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.version(), Version::HTTP_2);
        let mut incoming = response.into_body();
        let first = timeout(
            WAIT,
            poll_fn(|cx| Pin::new(&mut incoming).poll_frame(cx)),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(first.into_data().unwrap(), Bytes::from_static(b"first"));

        let report = served.shut_down_while_transport_held().await;
        assert!(report.is_success(), "{report:?}");
        assert!(report.forced_cancellation, "{report:?}");
        assert!(report.abort_requested.is_empty(), "{report:?}");
        assert!(report.all_direct_tasks_joined());
        assert!(report.cleanup.skipped.is_empty(), "{report:?}");
        drop(body_release);
        drop(incoming);
        finish_h2_driver(sender, driver, true).await;
    };

    let aborted = async {
        let (body_release, body_released) = oneshot::channel();
        let body = Arc::new(Mutex::new(Some(HeldBody {
            first: true,
            release: body_released,
        })));
        let served = Served::start(
            Registration::Plain,
            SHORT_DRAIN,
            FORCED_ABORT_CANCEL,
            WAIT,
            |router| {
                router.route(
                    "/",
                    get(move || async move { Body::new(body.lock().unwrap().take().unwrap()) }),
                )
            },
        )
        .await;
        let (mut sender, driver, _) = connect_h2(served.address).await;
        let request = Request::builder()
            .uri("http://localhost/")
            .version(Version::HTTP_2)
            .body(Body::empty())
            .unwrap();
        let response = timeout(WAIT, sender.send_request(request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.version(), Version::HTTP_2);
        let mut incoming = response.into_body();
        let first = timeout(
            WAIT,
            poll_fn(|cx| Pin::new(&mut incoming).poll_frame(cx)),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(first.into_data().unwrap(), Bytes::from_static(b"first"));

        let _ = served.shut_down_aborted_while_transport_held().await;
        drop(body_release);
        drop(incoming);
        finish_h2_driver(sender, driver, true).await;
    };

    tokio::join!(within, aborted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_idle_connection_without_requests_waits_for_held_transport_destructor_or_skips() {
    let within = async {
        let mut served = Served::start(
            Registration::Plain,
            WAIT,
            LONG_CANCEL,
            WAIT,
            |router| router.route("/", get(|| async { "ok" })),
        )
        .await;
        let (mut sender, driver, _) = connect_h2(served.address).await;
        timeout(WAIT, sender.ready()).await.unwrap().unwrap();
        // Wait for the server's HTTP/2 SETTINGS write so the connection has
        // entered Hyper's HTTP/2 state before shutdown begins.
        timeout(WAIT, &mut served.wrote).await.unwrap().unwrap();

        let report = served.shut_down_while_transport_held().await;
        assert!(report.is_success(), "{report:?}");
        assert!(!report.forced_cancellation, "{report:?}");
        assert!(report.abort_requested.is_empty(), "{report:?}");
        assert!(report.cleanup.skipped.is_empty(), "{report:?}");
        finish_h2_driver(sender, driver, false).await;
    };

    let aborted = async {
        let mut served = Served::start(
            Registration::Plain,
            SHORT_DRAIN,
            SHORT_CANCEL,
            WAIT,
            |router| router.route("/", get(|| async { "ok" })),
        )
        .await;
        let (mut sender, driver, _) = connect_h2(served.address).await;
        timeout(WAIT, sender.ready()).await.unwrap().unwrap();
        timeout(WAIT, &mut served.wrote).await.unwrap().unwrap();

        let _ = served.shut_down_aborted_while_transport_held().await;
        finish_h2_driver(sender, driver, true).await;
    };

    tokio::join!(within, aborted);
}

async fn read_until(client: &mut TcpStream, marker: &[u8]) -> String {
    let mut bytes = Vec::new();
    timeout(WAIT, async {
        while !bytes.windows(marker.len()).any(|window| window == marker) {
            assert_ne!(client.read_buf(&mut bytes).await.unwrap(), 0);
        }
    })
    .await
    .unwrap();
    String::from_utf8(bytes).unwrap()
}

#[derive(Clone, Copy)]
enum UpgradeMode {
    DowncastIntoInner,
    PlainUpgraded,
}

async fn run_http1_upgrade_case(mode: UpgradeMode) {
    let (resume, resumed) = oneshot::channel::<()>();
    let resumed = Arc::new(Mutex::new(Some(resumed)));
    let cleanup = CleanupBudget::new(WAIT, WAIT, WAIT).unwrap();
    let mut supervisor =
        Supervisor::new(ShutdownBudget::new(WAIT, SHORT_CANCEL, WAIT, cleanup).unwrap());
    let handle = supervisor.handle();
    let cleaned = Arc::new(AtomicBool::new(false));
    let finalized = cleaned.clone();
    supervisor
        .on_cleanup("dependency", move || async move {
            finalized.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();

    let assembled = HttpBoundary::new(RequestPolicy::new(
        handle.operation_admission(),
        ResponseConstructionBudget::new(WAIT).unwrap(),
    ))
    .assemble(GuardedRouter::new().route(
        "/upgrade",
        get(move |mut request: Request| async move {
            let resumed = resumed.lock().unwrap().take().unwrap();
            let upgrading = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let upgraded = upgrading.await.unwrap();
                match mode {
                    UpgradeMode::DowncastIntoInner => {
                        let parts =
                            downcast::<TokioIo<ForcedCloseIo<TcpStream>>>(upgraded).unwrap();
                        let mut io = parts.io.into_inner().into_inner();
                        let mut protocol = parts.read_buf.to_vec();
                        while protocol.len() < EARLY.len() {
                            assert_ne!(io.read_buf(&mut protocol).await.unwrap(), 0);
                        }
                        io.write_all(b"recovered;").await.unwrap();
                        io.write_all(&protocol).await.unwrap();
                        let _ = resumed.await;
                        io.write_all(b"after shutdown;").await.unwrap();
                    }
                    UpgradeMode::PlainUpgraded => {
                        let mut io = TokioIo::new(upgraded);
                        let mut protocol = Vec::new();
                        while protocol.len() < EARLY.len() {
                            assert_ne!(io.read_buf(&mut protocol).await.unwrap(), 0);
                        }
                        io.write_all(b"upgraded;").await.unwrap();
                        io.write_all(&protocol).await.unwrap();
                        let _ = resumed.await;
                        io.write_all(b"after shutdown;").await.unwrap();
                    }
                }
            });
            (
                StatusCode::SWITCHING_PROTOCOLS,
                [(header::CONNECTION, "upgrade"), (header::UPGRADE, "raw")],
            )
                .into_response()
        }),
    ))
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    assembled
        .register_in(&mut supervisor, "http", listener)
        .unwrap();
    let running = supervisor.start();
    timeout(WAIT, handle.status().wait_ready())
        .await
        .unwrap()
        .unwrap();

    let mut client = TcpStream::connect(address).await.unwrap();
    client.write_all(&[UPGRADE_HEAD, EARLY].concat()).await.unwrap();
    let marker: &[u8] = match mode {
        UpgradeMode::DowncastIntoInner => b"recovered;early;",
        UpgradeMode::PlainUpgraded => b"upgraded;early;",
    };
    let opening = read_until(&mut client, marker).await;
    assert!(opening.starts_with("HTTP/1.1 101 "), "{opening}");

    handle.request();
    let report = timeout(WAIT, running.wait()).await.unwrap().unwrap();
    assert!(report.is_success(), "{report:?}");
    assert!(!report.forced_cancellation, "{report:?}");
    assert!(report.abort_requested.is_empty(), "{report:?}");
    assert!(report.all_direct_tasks_joined());
    assert!(report.cleanup.skipped.is_empty(), "{report:?}");
    assert!(cleaned.load(Ordering::SeqCst));

    resume.send(()).unwrap();
    let tail = read_until(&mut client, b"after shutdown;").await;
    assert!(tail.ends_with("after shutdown;"), "{tail}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_capable_consumer_preserves_http1_upgrade_handoff() {
    run_http1_upgrade_case(UpgradeMode::DowncastIntoInner).await;
    run_http1_upgrade_case(UpgradeMode::PlainUpgraded).await;
}
'''


def run_http2_shutdown_case(
    facade,
    cargo: list[str],
    host: str,
    root_lock: bytes,
    known: set[tuple[str, str, str | None]],
    parent: Path,
    target: Path,
) -> None:
    """Verify HTTP/2 transport teardown ordering and HTTP/1 upgrade handoff."""
    case = parent / "http2-shutdown"
    (case / "src").mkdir(parents=True)
    (case / "tests").mkdir()
    dependencies = [
        facade.facade_dependency(SELECTED),
        'axum = { version = "0.8.9", features = ["http2"] }',
        'http-body = "1.0.1"',
        'hyper = { version = "1.11.1", default-features = false, features = ["client", "http1", "http2"] }',
        'hyper-util = { version = "0.1.20", default-features = false, features = ["http1", "http2", "server", "tokio"] }',
        'tokio = { version = "1.54.1", features = ["macros", "rt-multi-thread", "time", "net", "io-util", "sync"] }',
    ]
    (case / "Cargo.toml").write_text(
        facade.manifest("facade-http2-shutdown-consumer", dependencies, SELECTED)
        + "\n"
        + PACKAGE_LINTS
    )
    (case / "Cargo.lock").write_bytes(root_lock)
    (case / "src/main.rs").write_text("fn main() {}\n")
    (case / "tests/http2_shutdown.rs").write_text(TEST_SOURCE)
    metadata = facade.run_metadata(cargo, host, case)
    facade.check_graph(metadata, SELECTED, known)
    if "http2" not in facade.resolved_features(metadata, "axum"):
        raise RuntimeError("HTTP/2 shutdown consumer did not activate axum/http2")
    output = facade.execute(
        cargo
        + [
            "test",
            "--locked",
            "--offline",
            "--test",
            "http2_shutdown",
            "--target-dir",
            str(target),
        ],
        case,
        timeout=600,
    )
    match = re.search(
        r"(?m)^test result: ok\. (5) passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;",
        output,
    )
    if not match:
        raise RuntimeError("HTTP/2 shutdown consumer did not pass all five tests")
    if (facade.ROOT / "Cargo.lock").read_bytes() != root_lock:
        raise RuntimeError("repository Cargo.lock changed during HTTP/2 shutdown consumer checks")
    print(
        f"facade http2 shutdown: {match.group(1)} HTTP/2 teardown and HTTP/1 upgrade tests passed",
        flush=True,
    )
