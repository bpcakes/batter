use super::*;
use axum::{
    extract::Request,
    http::{StatusCode, header},
    response::IntoResponse,
    serve::Listener,
};
use batter_axum::low_level::ForcedCloseIo;
use hyper_util::{rt::TokioIo, server::conn::auto::upgrade::downcast};
use std::net::SocketAddr;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream};

const HEAD: &[u8] =
    b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: raw\r\n\r\n";
const EARLY: &[u8] = b"early;";

type Recovered<T> = Result<(T, Bytes), &'static str>;

fn upgrade_route<I, T>(
    router: Router,
    describe: fn(&I) -> T,
    recovered: oneshot::Sender<Recovered<T>>,
    resume: oneshot::Receiver<()>,
) -> Router
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: Send + 'static,
{
    let channels = Arc::new(Mutex::new(Some((recovered, resume))));
    router.route(
        "/",
        get(move |mut request: Request| async move {
            let (recovered, resume) = channels.lock().unwrap().take().unwrap();
            let upgrading = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let upgraded = upgrading.await.unwrap();
                let upgraded = match downcast::<TokioIo<I>>(upgraded) {
                    Ok(_) => {
                        let _ = recovered.send(Err("the listener's bare I/O type matched"));
                        return;
                    }
                    Err(upgraded) => upgraded,
                };
                let Ok(parts) = downcast::<TokioIo<ForcedCloseIo<I>>>(upgraded) else {
                    let _ = recovered.send(Err("the forced-close wrapper did not match"));
                    return;
                };
                let buffered = parts.read_buf;
                let wrapped = parts.io.into_inner();
                let described = describe(wrapped.get_ref());
                let mut io = wrapped.into_inner();
                let _ = recovered.send(Ok((described, buffered.clone())));
                let mut protocol = buffered.to_vec();
                while protocol.len() < EARLY.len() {
                    assert_ne!(io.read_buf(&mut protocol).await.unwrap(), 0);
                }
                io.write_all(b"recovered;").await.unwrap();
                io.write_all(&protocol).await.unwrap();
                let _ = resume.await;
                io.write_all(b"after shutdown;").await.unwrap();
            });
            (
                StatusCode::SWITCHING_PROTOCOLS,
                [(header::CONNECTION, "upgrade"), (header::UPGRADE, "raw")],
            )
                .into_response()
        }),
    )
}

async fn read_until(client: &mut (impl AsyncRead + Unpin), marker: &[u8]) -> String {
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

async fn outlives_the_server(
    served: Served,
    resume: oneshot::Sender<()>,
    client: &mut (impl AsyncRead + Unpin),
) {
    let report = served.shut_down().await;
    served.assert_joined_and_cleaned(&report);
    resume.send(()).unwrap();
    let text = read_until(client, b"after shutdown;").await;
    assert!(text.ends_with("after shutdown;"), "{text}");
}

#[tokio::test]
async fn an_upgraded_connection_is_recovered_through_the_forced_close_wrapper() {
    upgraded_socket(register_http_in::<Supervisor>).await;
}

#[tokio::test]
async fn peer_server_upgraded_connection_is_recovered_through_the_same_wrapper() {
    upgraded_socket(register_http_with_connect_info_in).await;
}

async fn upgraded_socket(register: RegisterHttp) {
    let (recovered, found) = oneshot::channel();
    let (resume, resumed) = oneshot::channel();
    let served = Served::start(register, CANCEL, |router| {
        let peer: fn(&TcpStream) -> SocketAddr = |socket| socket.peer_addr().unwrap();
        upgrade_route(router, peer, recovered, resumed)
    })
    .await;
    let mut client = served.request(&[HEAD, EARLY].concat()).await;
    let text = read_until(&mut client, b"recovered;early;").await;
    assert!(text.starts_with("HTTP/1.1 101 "), "{text}");
    let (peer, buffered) = timeout(WAIT, found).await.unwrap().unwrap().unwrap();
    assert_eq!(peer, client.local_addr().unwrap());
    assert!(EARLY.starts_with(&buffered), "{buffered:?}");

    outlives_the_server(served, resume, &mut client).await;
}

struct OneConnection(Option<DuplexStream>);

impl Listener for OneConnection {
    type Io = DuplexStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (DuplexStream, SocketAddr) {
        match self.0.take() {
            Some(io) => (io, SocketAddr::from(([127, 0, 0, 1], 0))),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(SocketAddr::from(([127, 0, 0, 1], 0)))
    }
}

#[tokio::test]
async fn bytes_read_with_the_upgrade_request_come_back_in_the_downcasts_buffer() {
    let (sent, later) = EARLY.split_at(3);
    let (server, mut client) = tokio::io::duplex(1024);
    let (recovered, found) = oneshot::channel();
    let (resume, resumed) = oneshot::channel();
    let served = Served::start(
        move |supervisor, name, _bound, app| {
            register_http_in::<Supervisor>(supervisor, name, OneConnection(Some(server)), app)
        },
        CANCEL,
        |router| {
            let nothing: fn(&DuplexStream) = |_| {};
            upgrade_route(router, nothing, recovered, resumed)
        },
    )
    .await;
    client.write_all(&[HEAD, sent].concat()).await.unwrap();
    let ((), buffered) = timeout(WAIT, found).await.unwrap().unwrap().unwrap();
    assert_eq!(&buffered[..], sent);
    client.write_all(later).await.unwrap();
    let text = read_until(&mut client, b"recovered;early;").await;
    assert!(text.starts_with("HTTP/1.1 101 "), "{text}");

    outlives_the_server(served, resume, &mut client).await;
}

#[tokio::test]
async fn an_upgraded_connection_used_without_downcast_outlives_the_server() {
    plain_upgraded_socket(register_http_in::<Supervisor>).await;
}

#[tokio::test]
async fn peer_server_upgraded_connection_used_without_downcast_outlives_the_server() {
    plain_upgraded_socket(register_http_with_connect_info_in).await;
}

async fn plain_upgraded_socket(register: RegisterHttp) {
    let (resume, resumed) = oneshot::channel::<()>();
    let resumed = Arc::new(Mutex::new(Some(resumed)));
    let served = Served::start(register, CANCEL, |router| {
        router.route(
            "/",
            get(move |mut request: Request| async move {
                let resumed = resumed.lock().unwrap().take().unwrap();
                let upgrading = hyper::upgrade::on(&mut request);
                tokio::spawn(async move {
                    let upgraded = upgrading.await.unwrap();
                    let mut io = TokioIo::new(upgraded);
                    let mut protocol = Vec::new();
                    while protocol.len() < EARLY.len() {
                        assert_ne!(io.read_buf(&mut protocol).await.unwrap(), 0);
                    }
                    io.write_all(b"plain;").await.unwrap();
                    io.write_all(&protocol).await.unwrap();
                    let _ = resumed.await;
                    io.write_all(b"after shutdown;").await.unwrap();
                });
                (
                    StatusCode::SWITCHING_PROTOCOLS,
                    [(header::CONNECTION, "upgrade"), (header::UPGRADE, "raw")],
                )
                    .into_response()
            }),
        )
    })
    .await;
    let mut client = served.request(&[HEAD, EARLY].concat()).await;
    let text = read_until(&mut client, b"plain;early;").await;
    assert!(text.starts_with("HTTP/1.1 101 "), "{text}");

    outlives_the_server(served, resume, &mut client).await;
}

#[tokio::test]
async fn shutdown_does_not_wait_for_into_inner_on_an_upgraded_connection() {
    let (upgraded_tx, upgraded_rx) = oneshot::channel::<()>();
    let (recover_tx, recover_rx) = oneshot::channel::<()>();
    let channels = Arc::new(Mutex::new(Some((upgraded_tx, recover_rx))));
    let served = Served::start(register_http_in::<Supervisor>, CANCEL, |router| {
        router.route(
            "/",
            get(move |mut request: Request| async move {
                let (upgraded_tx, recover_rx) = channels.lock().unwrap().take().unwrap();
                let upgrading = hyper::upgrade::on(&mut request);
                tokio::spawn(async move {
                    let upgraded = upgrading.await.unwrap();
                    let _ = upgraded_tx.send(());
                    let _ = recover_rx.await;
                    let parts = downcast::<TokioIo<ForcedCloseIo<TcpStream>>>(upgraded).unwrap();
                    let mut io = parts.io.into_inner().into_inner();
                    io.write_all(b"recovered late;").await.unwrap();
                });
                (
                    StatusCode::SWITCHING_PROTOCOLS,
                    [(header::CONNECTION, "upgrade"), (header::UPGRADE, "raw")],
                )
                    .into_response()
            }),
        )
    })
    .await;
    let mut client = served.request(HEAD).await;
    let text = read_until(&mut client, b"\r\n\r\n").await;
    assert!(text.starts_with("HTTP/1.1 101 "), "{text}");
    timeout(WAIT, upgraded_rx).await.unwrap().unwrap();

    let report = served.shut_down().await;
    assert!(!report.forced_cancellation, "{report:?}");
    served.assert_joined_and_cleaned(&report);

    recover_tx.send(()).unwrap();
    let tail = read_until(&mut client, b"recovered late;").await;
    assert!(tail.ends_with("recovered late;"), "{tail}");
}

#[tokio::test]
async fn a_connect_upgraded_connection_outlives_the_server() {
    let (resume, resumed) = oneshot::channel::<()>();
    let resumed = Arc::new(Mutex::new(Some(resumed)));
    let served = Served::start(register_http_in::<Supervisor>, CANCEL, |router| {
        router
            .route("/admitted", get(|| async { "admitted" }))
            .fallback(move |mut request: Request| async move {
                assert_eq!(request.method(), axum::http::Method::CONNECT);
                let resumed = resumed.lock().unwrap().take().unwrap();
                let upgrading = hyper::upgrade::on(&mut request);
                tokio::spawn(async move {
                    let upgraded = upgrading.await.unwrap();
                    let mut io = TokioIo::new(upgraded);
                    let mut protocol = Vec::new();
                    while protocol.len() < EARLY.len() {
                        assert_ne!(io.read_buf(&mut protocol).await.unwrap(), 0);
                    }
                    io.write_all(b"tunneled;").await.unwrap();
                    io.write_all(&protocol).await.unwrap();
                    let _ = resumed.await;
                    io.write_all(b"after shutdown;").await.unwrap();
                });
                StatusCode::OK.into_response()
            })
    })
    .await;
    let connect_head = b"CONNECT tunnel.test:443 HTTP/1.1\r\nHost: tunnel.test:443\r\n\r\n";
    let mut client = served
        .request(&[connect_head.as_slice(), EARLY].concat())
        .await;
    let text = read_until(&mut client, b"tunneled;early;").await;
    assert!(text.starts_with("HTTP/1.1 200 "), "{text}");

    outlives_the_server(served, resume, &mut client).await;
}
