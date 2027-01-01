use super::*;
use crate::serving::forced_close::Gate;
use axum::{
    middleware,
    routing::{get, post},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, DuplexStream, ReadHalf, duplex, join, split};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;

// The server's read half. Notice begins inside the read that hands Hyper a `z`,
// before its dispatcher can yield, and the peer's end of file is reported.
struct Peer {
    read: ReadHalf<DuplexStream>,
    closing: HttpClosing,
    ended: Arc<Notify>,
}

impl AsyncRead for Peer {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let start = buf.filled().len();
        let result = Pin::new(&mut self.read).poll_read(cx, buf);
        if buf.filled()[start..].starts_with(b"z") {
            self.closing.begin();
        }
        if result.is_ready() && buf.filled().len() == start {
            self.ended.notify_one();
        }
        result
    }
}

#[derive(Clone, Copy, Debug)]
enum Retired {
    ByNotice,
    ByDrain,
}

const EITHER: [Retired; 2] = [Retired::ByNotice, Retired::ByDrain];

struct Served {
    client: DuplexStream,
    closing: HttpClosing,
    drain: CancellationToken,
    ended: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Served {
    // `held` is how many bytes the transport takes before its reader must read.
    fn new(app: Router, held: usize) -> Self {
        let (client, server) = duplex(held);
        let (read, write) = split(server);
        let closing = HttpClosing::default();
        let drain = CancellationToken::new();
        let ended = Arc::new(Notify::new());
        let peer = Peer {
            read,
            closing: closing.clone(),
            ended: ended.clone(),
        };
        let io = ForcedCloseIo::new(join(peer, write), Gate::new(), Default::default());
        let app = app.layer(middleware::from_fn(crate::low_level::operational_http));
        let task = tokio::spawn(answer(io, (), app, closing.clone(), drain.clone()));
        Self {
            client,
            closing,
            drain,
            ended,
            task,
        }
    }

    fn retire(&self, by: Retired) {
        match by {
            Retired::ByNotice => self.closing.begin(),
            Retired::ByDrain => self.drain.cancel(),
        }
    }

    async fn send(&mut self, bytes: &str) {
        self.client.write_all(bytes.as_bytes()).await.unwrap();
    }

    async fn read_to(&mut self, end: &str) -> String {
        let mut wire = Vec::new();
        while !wire.ends_with(end.as_bytes()) {
            wire.push(self.client.read_u8().await.unwrap());
        }
        String::from_utf8(wire).unwrap()
    }

    async fn rest(&mut self) -> String {
        let mut wire = String::new();
        self.client.read_to_string(&mut wire).await.unwrap();
        wire
    }
}

// Answers without reading the upload, which a background task goes on reading.
fn answers_early(answer: &'static str, reps: usize, reused: &Arc<AtomicBool>) -> Router {
    let seen = reused.clone();
    Router::new().route(
        "/",
        post(move |body: Body| async move {
            tokio::spawn(axum::body::to_bytes(body, 2));
            answer.repeat(reps)
        })
        .get(move || async move {
            seen.store(true, Ordering::Release);
            "unexpected"
        }),
    )
}

const UPLOAD: &str = "POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\na";

async fn within<T>(test: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(5), test).await.unwrap()
}

fn body_of(wire: &str) -> &str {
    wire.split_once("\r\n\r\n").unwrap().1
}

#[tokio::test]
async fn notice_in_final_upload_read_blocks_pipelined_dispatch() {
    within(async {
        let reused = Arc::new(AtomicBool::new(false));
        let mut served = Served::new(answers_early("x", 8192, &reused), 512);
        served.send(UPLOAD).await;
        let mut wire = served.read_to("xxx").await;
        served.send("zGET / HTTP/1.1\r\nHost: test\r\n\r\n").await;
        wire.push_str(&served.rest().await);
        assert!(served.closing.is_closing());
        assert!(!reused.load(Ordering::Acquire), "pipelined GET ran");
        assert_eq!(body_of(&wire), "x".repeat(8192));
    })
    .await;
}

#[tokio::test]
async fn answer_being_sent_goes_out_whole_and_closes_despite_a_paused_upload() {
    for by in EITHER {
        within(async {
            let reused = Arc::default();
            let mut served = Served::new(answers_early("x", 8192, &reused), 512);
            served.send(UPLOAD).await;
            let mut wire = served.read_to("xxx").await;
            served.retire(by);
            wire.push_str(&served.rest().await);
            assert_eq!(body_of(&wire), "x".repeat(8192));
        })
        .await;
    }
}

#[tokio::test]
async fn delivered_answer_with_a_paused_upload_closes_on_notice_and_on_drain() {
    for by in EITHER {
        within(async {
            let reused = Arc::default();
            let mut served = Served::new(answers_early("ok", 1, &reused), 512);
            served.send(UPLOAD).await;
            let wire = served.read_to("\r\n\r\nok").await;
            assert!(!wire.contains("connection: close"));
            served.retire(by);
            assert_eq!(served.rest().await, "");
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn retired_connection_lets_go_of_a_peer_that_never_closes() {
    let reused = Arc::default();
    let mut served = Served::new(answers_early("ok", 1, &reused), 512);
    served.send(UPLOAD).await;
    served.read_to("\r\n\r\nok").await;
    served.closing.begin();
    // The peer keeps its half open and sends nothing more.
    timeout(Duration::from_secs(60), async {
        assert_eq!(served.rest().await, "");
        served.task.await.unwrap();
    })
    .await
    .expect("the connection was still held");
}

#[tokio::test]
async fn upgrade_offer_is_refused_before_its_route_runs() {
    for offer in [
        "GET / HTTP/1.1\r\nHost: test\r\nConnection: Upgrade\r\nUpgrade: raw\r\n\r\n",
        "CONNECT test:443 HTTP/1.1\r\nHost: test:443\r\n\r\n",
    ] {
        within(async {
            let ran = Arc::new(AtomicBool::new(false));
            let seen = ran.clone();
            let route = move || async move {
                seen.store(true, Ordering::Release);
                "ran"
            };
            let app = Router::new().route("/", get(route.clone())).fallback(route);
            let mut served = Served::new(app, 4096);
            served.send(offer).await;
            let wire = served.rest().await;
            assert!(wire.starts_with("HTTP/1.1 501 "), "{wire}");
            assert!(wire.contains("\r\nconnection: close\r\n"), "{wire}");
            assert!(wire.contains("\r\nx-request-id: "), "{wire}");
            assert!(!ran.load(Ordering::Acquire), "the route of {offer} ran");
        })
        .await;
    }
}

#[tokio::test]
async fn refused_offer_is_sent_whole_over_a_slow_transport_even_at_drain() {
    for by in EITHER {
        within(async {
            let app = Router::new().route("/", post(|| async { "ran" }));
            let mut served = Served::new(app, 64);
            served
                .send("POST / HTTP/1.1\r\nHost: test\r\nUpgrade: raw\r\nContent-Length: 9\r\n\r\n")
                .await;
            let mut wire = served.read_to("HTTP/1.1 501 ").await;
            if matches!(by, Retired::ByDrain) {
                served.drain.cancel();
            }
            wire.push_str(&served.rest().await);
            assert!(wire.ends_with("\r\n\r\n"), "cut short: {wire:?}");
        })
        .await;
    }
}

// A route that streams `abc`, waits for `release`, then ends with `def`.
fn streams(release: &Arc<Notify>) -> Router {
    let release = release.clone();
    Router::new().route(
        "/",
        get(move || async move {
            let parts = futures_util::stream::unfold(0, move |part| {
                let release = release.clone();
                async move {
                    match part {
                        0 => Some((Ok::<_, io::Error>("abc"), 1)),
                        1 => {
                            release.notified().await;
                            Some((Ok("def"), 2))
                        }
                        _ => None,
                    }
                }
            });
            ([("content-length", "6")], Body::from_stream(parts))
        }),
    )
}

#[tokio::test]
async fn retiring_answer_survives_the_peer_closing_its_write_half() {
    within(async {
        let release = Arc::new(Notify::new());
        let mut served = Served::new(streams(&release), 4096);
        served.send("GET / HTTP/1.1\r\nHost: test\r\n\r\n").await;
        served.read_to("\r\n\r\nabc").await;
        served.closing.begin();
        served.client.shutdown().await.unwrap();
        // The server has read the end of file before the rest exists.
        served.ended.notified().await;
        release.notify_one();
        assert_eq!(served.rest().await, "def");
    })
    .await;
}

#[tokio::test]
async fn drain_marks_the_answer_still_being_handled_for_close() {
    within(async {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (inside, free) = (entered.clone(), release.clone());
        let app = Router::new().route(
            "/",
            get(move || async move {
                inside.notify_one();
                free.notified().await;
                "done"
            }),
        );
        let mut served = Served::new(app, 4096);
        served.send("GET / HTTP/1.1\r\nHost: test\r\n\r\n").await;
        entered.notified().await;
        served.drain.cancel();
        release.notify_one();
        let wire = served.rest().await;
        assert!(wire.contains("\r\nconnection: close\r\n"), "{wire}");
        assert_eq!(body_of(&wire), "done");
    })
    .await;
}

#[tokio::test]
async fn retiring_connection_still_learns_that_an_upload_was_cut_short() {
    within(async {
        let echo = Router::new().route(
            "/",
            post(|body: Body| async { Body::from_stream(body.into_data_stream()) }),
        );
        let mut served = Served::new(echo, 4096);
        served.send(UPLOAD).await;
        served.read_to("\r\n\r\n1\r\na\r\n").await;
        served.closing.begin();
        served.client.shutdown().await.unwrap();
        // No last chunk: the answer must not claim the echoed upload is whole.
        assert_eq!(served.rest().await, "");
    })
    .await;
}

// A real socket that reports when the server has closed its write half.
struct Shut {
    socket: TcpStream,
    done: Arc<Notify>,
}

impl AsyncRead for Shut {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for Shut {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let shut = Pin::new(&mut self.socket).poll_shutdown(cx);
        if shut.is_ready() {
            self.done.notify_one();
        }
        shut
    }
}

#[tokio::test]
async fn upload_resumed_after_the_close_does_not_cut_the_answer() {
    const ANSWER: usize = 256 * 1024;
    within(async {
        let listening = TcpSocket::new_v4().unwrap();
        listening.set_send_buffer_size(1 << 20).unwrap();
        listening.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = listening.listen(1).unwrap();
        let connecting = TcpSocket::new_v4().unwrap();
        connecting.set_recv_buffer_size(4096).unwrap();
        let address = listener.local_addr().unwrap();
        let (mut client, accepted) = tokio::join!(connecting.connect(address), listener.accept());
        let client = client.as_mut().unwrap();
        let done = Arc::new(Notify::new());
        let socket = Shut {
            socket: accepted.unwrap().0,
            done: done.clone(),
        };
        let closing = HttpClosing::default();
        let app = Router::new().route(
            "/",
            post(|body: Body| async {
                tokio::spawn(axum::body::to_bytes(body, 64));
                "x".repeat(ANSWER)
            }),
        );
        let io = ForcedCloseIo::new(socket, Gate::new(), Default::default());
        tokio::spawn(answer(
            io,
            (),
            app,
            closing.clone(),
            CancellationToken::new(),
        ));
        client
            .write_all(b"POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 64\r\n\r\na")
            .await
            .unwrap();
        let mut wire = vec![0; 64];
        client.read_exact(&mut wire).await.unwrap();
        closing.begin();
        done.notified().await;
        client.write_all(&[b'b'; 63]).await.unwrap();
        client.read_to_end(&mut wire).await.unwrap();
        let head = wire.windows(4).position(|end| end == b"\r\n\r\n").unwrap();
        assert_eq!(wire.len() - head - 4, ANSWER);
    })
    .await;
}
