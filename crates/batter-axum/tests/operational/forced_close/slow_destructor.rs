use super::*;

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

struct SlowlyDestroyed {
    first: bool,
    _guard: SlowDrop,
}

impl http_body::Body for SlowlyDestroyed {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        if std::mem::take(&mut self.first) {
            return Poll::Ready(Some(Ok(http_body::Frame::data(Bytes::from_static(
                b"first",
            )))));
        }
        Poll::Pending
    }
}

#[derive(Clone, Copy)]
enum Holder {
    Body,
    Handler,
}

struct SlowRoute {
    release: std::sync::mpsc::Sender<()>,
    entered: Arc<AtomicBool>,
}

fn slowly_destroyed_route(
    router: Router,
    holder: Holder,
    hold: Duration,
    destroyed: &Arc<AtomicBool>,
) -> (Router, SlowRoute) {
    let (release, released) = std::sync::mpsc::channel();
    let guard = Arc::new(Mutex::new(Some(SlowDrop {
        dropping: None,
        release: released,
        hold,
        destroyed: destroyed.clone(),
    })));
    let entered = Arc::new(AtomicBool::new(false));
    let router = match holder {
        Holder::Body => router.route(
            "/",
            get(move || async move {
                let guard = guard.lock().unwrap().take().unwrap();
                Body::new(SlowlyDestroyed {
                    first: true,
                    _guard: guard,
                })
            }),
        ),
        Holder::Handler => {
            let reached = entered.clone();
            router
                .route("/admitted", get(|| async { "admitted" }))
                .fallback(move || async move {
                    let _guard = guard.lock().unwrap().take();
                    reached.store(true, Ordering::SeqCst);
                    std::future::pending::<&'static str>().await
                })
        }
    };
    (router, SlowRoute { release, entered })
}

async fn holding(client: &mut TcpStream, holder: Holder, entered: &AtomicBool) {
    match holder {
        Holder::Body => {
            read_first_frame(client).await;
        }
        Holder::Handler => timeout(WAIT, async {
            while !entered.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cleanup_waits_for_a_slow_body_destructor_or_is_skipped_at_the_abort_deadline() {
    slow_destructor(register_http_in::<Supervisor>, Holder::Body).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn peer_server_cleanup_waits_for_a_slow_body_destructor_or_is_skipped() {
    slow_destructor(register_http_with_connect_info_in, Holder::Body).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cleanup_waits_for_a_slow_in_flight_handler_destructor_or_is_skipped() {
    slow_destructor(register_http_in::<Supervisor>, Holder::Handler).await;
}

async fn slow_destructor(register: RegisterHttp, holder: Holder) {
    tokio::join!(
        destroyed_within_the_allowance(register, holder),
        still_destroying_at_the_abort_deadline(register, holder)
    );
}

async fn destroyed_within_the_allowance(register: RegisterHttp, holder: Holder) {
    let destroyed = Arc::new(AtomicBool::new(false));
    let observed = Arc::new(Mutex::new(None));
    let mut route = None;
    let served = Served::start_with(
        register,
        Duration::from_secs(2),
        |router| {
            let (router, slow) =
                slowly_destroyed_route(router, holder, Duration::from_millis(400), &destroyed);
            route = Some(slow);
            router
        },
        |supervisor| {
            let (observed, destroyed) = (observed.clone(), destroyed.clone());
            supervisor
                .on_cleanup("observer", move || async move {
                    *observed.lock().unwrap() = Some(destroyed.load(Ordering::SeqCst));
                    Ok(())
                })
                .unwrap();
        },
    )
    .await;
    let route = route.unwrap();
    let mut client = served.request(GET).await;
    holding(&mut client, holder, &route.entered).await;
    let report = served.shut_down().await;
    drop(route);
    assert!(report.is_success(), "{report:?}");
    assert!(report.forced_cancellation);
    assert!(report.abort_requested.is_empty(), "{report:?}");
    assert!(report.cleanup.skipped.is_empty(), "{report:?}");
    assert!(destroyed.load(Ordering::SeqCst));
    assert_eq!(
        *observed.lock().unwrap(),
        Some(true),
        "cleanup ran before the held value was destroyed"
    );
    drop(client);
}

async fn still_destroying_at_the_abort_deadline(register: RegisterHttp, holder: Holder) {
    let destroyed = Arc::new(AtomicBool::new(false));
    let mut route = None;
    let served = Served::start(register, CANCEL, |router| {
        let (router, slow) = slowly_destroyed_route(router, holder, WAIT, &destroyed);
        route = Some(slow);
        router
    })
    .await;
    let route = route.unwrap();
    let mut client = served.request(GET).await;
    holding(&mut client, holder, &route.entered).await;
    let report = served.shut_down().await;
    let still_destroying = !destroyed.load(Ordering::SeqCst);
    let _ = route.release.send(());
    timeout(WAIT, async {
        while !destroyed.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        still_destroying,
        "the destructor finished before the report"
    );
    assert!(report.forced_cancellation);
    assert_eq!(report.abort_requested, ["http"]);
    assert_eq!(report.cleanup.skipped.len(), 1);
    assert_eq!(report.cleanup.skipped[0].name, "dependency");
    assert_eq!(report.cleanup.skipped[0].reason, SkipReason::UnsafeTaskExit);
    assert!(!served.cleaned.load(Ordering::SeqCst));
    drop(client);
}

struct SlowTransportIo {
    inner: TcpStream,
    _guard: Option<SlowDrop>,
}

impl tokio::io::AsyncRead for SlowTransportIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for SlowTransportIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct SlowTransportListener {
    inner: TcpListener,
    guard: Mutex<Option<SlowDrop>>,
}

impl axum::serve::Listener for SlowTransportListener {
    type Io = SlowTransportIo;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (inner, addr) = self.inner.accept().await.unwrap();
        let guard = self.guard.lock().unwrap().take();
        (
            SlowTransportIo {
                inner,
                _guard: guard,
            },
            addr,
        )
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

const IGNORED_UPGRADE_GET: &[u8] =
    b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: ignored\r\nConnection: close\r\n\r\n";
const IGNORED_UPGRADE_KEEP_ALIVE_GET: &[u8] =
    b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: ignored\r\n\r\n";
const TRANSPORT_ABORT_CANCEL: Duration = Duration::from_millis(800);

struct SlowTransportServer {
    served: Served,
    destroyed: Arc<AtomicBool>,
    observed: Arc<Mutex<Option<bool>>>,
    dropping: oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

impl SlowTransportServer {
    async fn start(cancel: Duration, routes: impl FnOnce(Router) -> Router) -> Self {
        let destroyed = Arc::new(AtomicBool::new(false));
        let observed = Arc::new(Mutex::new(None));
        let (dropping_tx, dropping) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let guard = SlowDrop {
            dropping: Some(dropping_tx),
            release: released,
            hold: WAIT,
            destroyed: destroyed.clone(),
        };
        let served = Served::start_with(
            move |supervisor, name, inner, app| {
                let listener = SlowTransportListener {
                    inner,
                    guard: Mutex::new(Some(guard)),
                };
                register_http_in::<Supervisor>(supervisor, name, listener, app)
            },
            cancel,
            routes,
            |supervisor| {
                let (observed, destroyed) = (observed.clone(), destroyed.clone());
                supervisor
                    .on_cleanup("observer", move || async move {
                        *observed.lock().unwrap() = Some(destroyed.load(Ordering::SeqCst));
                        Ok(())
                    })
                    .unwrap();
            },
        )
        .await;
        Self {
            served,
            destroyed,
            observed,
            dropping,
            release,
        }
    }

    async fn shut_down_while_held(mut self) -> SharedShutdownReport {
        self.served.handle.request();
        let mut waiting = std::pin::pin!(self.served.running.wait());
        timeout(WAIT, async {
            tokio::select! {
                biased;
                report = waiting.as_mut() => {
                    panic!("shutdown finished before transport drop began: {report:?}");
                }
                entered = &mut self.dropping => entered.unwrap(),
            }
        })
        .await
        .unwrap();
        for _ in 0..8 {
            tokio::task::yield_now().await;
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending()))
                    .await
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            std::future::poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending())).await
        );
        assert!(!self.served.cleaned.load(Ordering::SeqCst));
        assert_eq!(*self.observed.lock().unwrap(), None);

        self.release.send(()).unwrap();
        let report = timeout(WAIT, waiting).await.unwrap().unwrap();
        assert!(report.is_success(), "{report:?}");
        assert!(report.abort_requested.is_empty(), "{report:?}");
        assert!(report.cleanup.skipped.is_empty(), "{report:?}");
        assert!(self.destroyed.load(Ordering::SeqCst));
        assert_eq!(
            *self.observed.lock().unwrap(),
            Some(true),
            "cleanup ran before the transport destructor finished"
        );
        report
    }

    async fn shut_down_aborted_while_held(mut self) {
        self.served.handle.request();
        let mut waiting = std::pin::pin!(self.served.running.wait());
        timeout(WAIT, async {
            tokio::select! {
                biased;
                report = waiting.as_mut() => {
                    panic!("shutdown aborted before transport drop began: {report:?}");
                }
                entered = &mut self.dropping => entered.unwrap(),
            }
        })
        .await
        .unwrap();
        let report = timeout(WAIT, waiting).await.unwrap().unwrap();
        let still_destroying = !self.destroyed.load(Ordering::SeqCst);
        let _ = self.release.send(());
        timeout(WAIT, async {
            while !self.destroyed.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            still_destroying,
            "the transport destructor finished before the abort report"
        );
        assert!(report.forced_cancellation);
        assert_eq!(report.abort_requested, ["http"]);
        assert_eq!(report.cleanup.skipped.len(), 2);
        assert!(
            report
                .cleanup
                .skipped
                .iter()
                .all(|skipped| skipped.reason == SkipReason::UnsafeTaskExit)
        );
        assert!(!self.served.cleaned.load(Ordering::SeqCst));
        assert_eq!(*self.observed.lock().unwrap(), None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cleanup_waits_for_a_slow_transport_destructor_even_after_an_ignored_upgrade_header() {
    tokio::join!(
        transport_destroyed_within_allowance(IGNORED_UPGRADE_GET),
        transport_still_destroying_at_abort_deadline(IGNORED_UPGRADE_GET),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cleanup_waits_for_a_slow_transport_destructor_on_keep_alive_ignored_upgrade_forced_close()
{
    tokio::join!(
        keep_alive_ignored_upgrade_forced_close_within_allowance(),
        keep_alive_ignored_upgrade_forced_close_aborted_at_deadline(),
    );
}

async fn transport_destroyed_within_allowance(head: &[u8]) {
    let server = SlowTransportServer::start(Duration::from_secs(2), |router| {
        router.route("/", get(|| async { "ok" }))
    })
    .await;
    let mut client = server.served.request(head).await;
    let mut answer = String::new();
    timeout(WAIT, client.read_to_string(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    let _ = server.shut_down_while_held().await;
}

async fn transport_still_destroying_at_abort_deadline(head: &[u8]) {
    let server =
        SlowTransportServer::start(CANCEL, |router| router.route("/", get(|| async { "ok" })))
            .await;
    let mut client = server.served.request(head).await;
    let mut answer = [0_u8; 13];
    timeout(WAIT, client.read_exact(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&answer, b"HTTP/1.1 200 ");
    server.shut_down_aborted_while_held().await;
    drop(client);
}

async fn keep_alive_ignored_upgrade_forced_close_within_allowance() {
    let mut held = None;
    let server = SlowTransportServer::start(Duration::from_secs(2), |router| {
        let (router, body) = held_route(router);
        held = Some(body);
        router
    })
    .await;
    let held = held.unwrap();
    let mut client = server.served.request(IGNORED_UPGRADE_KEEP_ALIVE_GET).await;
    read_first_frame(&mut client).await;
    let report = server.shut_down_while_held().await;
    assert!(report.forced_cancellation, "{report:?}");
    drop(held.release);
    drop(client);
}

async fn keep_alive_ignored_upgrade_forced_close_aborted_at_deadline() {
    let mut held = None;
    let server = SlowTransportServer::start(TRANSPORT_ABORT_CANCEL, |router| {
        let (router, body) = held_route(router);
        held = Some(body);
        router
    })
    .await;
    let held = held.unwrap();
    let mut client = server.served.request(IGNORED_UPGRADE_KEEP_ALIVE_GET).await;
    read_first_frame(&mut client).await;
    server.shut_down_aborted_while_held().await;
    drop(held.release);
    drop(client);
}
