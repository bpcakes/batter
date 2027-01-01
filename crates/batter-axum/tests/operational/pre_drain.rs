use axum::{body::Body, extract::ConnectInfo, response::Response, routing::get};
use batter_axum::{
    BrowserPolicy, GroupPolicy, GuardedRouter, HttpBoundary, HttpClosing, MutationCheckWaiver,
    RequestPolicy, ResponseConstructionBudget, browser::PrivateResponsePolicy,
};
use batter_core::{
    cleanup::CleanupBudget,
    lifecycle::{SharedShutdownReport, ShutdownBudget, ShutdownHandle, Supervisor},
    operation::OperationOwner,
    startup::Startup,
};
use futures_util::{StreamExt, stream};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::timeout,
};

const SECOND: Duration = Duration::from_secs(1);

async fn server(test: impl AsyncFnOnce(SocketAddr, HttpClosing, ShutdownHandle, Arc<Notify>)) {
    let ((), report) = drain_server(test).await;
    assert!(!report.forced_cancellation);
}

async fn drain_server<T>(
    test: impl AsyncFnOnce(SocketAddr, HttpClosing, ShutdownHandle, Arc<Notify>) -> T,
) -> (T, SharedShutdownReport) {
    let cleanup = CleanupBudget::new(SECOND, SECOND, SECOND).unwrap();
    let mut supervisor =
        Supervisor::new(ShutdownBudget::new(SECOND, SECOND, SECOND, cleanup).unwrap());
    let drain = supervisor.handle();
    let (control, approval) = ShutdownHandle::new_with_readiness_approval();
    approval.approve();
    let closing = HttpClosing::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let release = Arc::new(Notify::new());
    let signal = release.clone();
    let last = closing.clone();
    let routes = GuardedRouter::new()
        .route(
            "/upgrade",
            get(|| async { axum::http::StatusCode::SWITCHING_PROTOCOLS }),
        )
        .route(
            "/last",
            get(move |uri: axum::http::Uri| {
                let last = last.clone();
                let bytes = if uri.query() == Some("large") {
                    vec![b'x'; 420_000]
                } else {
                    b"end".to_vec()
                };
                async move {
                    let length = bytes.len();
                    let body = stream::once(async move {
                        last.begin();
                        Ok::<_, std::io::Error>(bytes)
                    });
                    Response::builder()
                        .header("Content-Length", length)
                        .body(Body::from_stream(body))
                        .unwrap()
                }
            }),
        )
        .route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
        )
        .route(
            "/stream",
            get(move || {
                let signal = signal.clone();
                async move {
                    let stream = stream::once(async { Ok::<_, std::io::Error>("abc") }).chain(
                        stream::once(async move {
                            signal.notified().await;
                            Ok::<_, std::io::Error>("def")
                        }),
                    );
                    Response::builder()
                        .header("Content-Length", "6")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        );
    let app = HttpBoundary::new(GroupPolicy::browser(
        RequestPolicy::new(
            control.operation_admission(),
            ResponseConstructionBudget::new(SECOND).unwrap(),
        ),
        BrowserPolicy::without_mutation_checks(
            PrivateResponsePolicy::NoReferrer,
            MutationCheckWaiver::NoAmbientCredentials,
        ),
    ))
    .assemble(routes)
    .await
    .unwrap();
    app.register_http1_with_connect_info_in(&mut supervisor, "http", listener, closing.clone())
        .unwrap();
    let running = Startup::scoped(
        supervisor,
        OperationOwner::new(SECOND).unwrap().into_context(),
        cleanup,
        |_scope| Box::pin(async { Ok::<_, std::io::Error>(()) }),
    )
    .start()
    .finish()
    .await
    .unwrap();
    running.status().wait_ready().await.unwrap();
    let kept = test(address, closing, control, release).await;
    drain.request();
    let report = running.wait().await.unwrap();
    assert!(
        report.is_success() && report.all_direct_tasks_joined(),
        "{report:?}"
    );
    (kept, report)
}

async fn send(stream: &mut TcpStream, path: &str) {
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: test\r\n\r\n").as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn closing_finishes_an_answer_started_before_notice_then_retires_its_connection() {
    timeout(
        SECOND * 10,
        server(async |address, closing, _, release| {
            let mut client = TcpStream::connect(address).await.unwrap();
            send(&mut client, "/stream").await;
            let mut first = Vec::new();
            while !first.ends_with(b"\r\n\r\nabc") {
                first.push(client.read_u8().await.unwrap());
                assert!(first.len() < 8192);
            }
            let headers = String::from_utf8(first).unwrap().to_ascii_lowercase();
            assert!(headers.starts_with("http/1.1 200") && !headers.contains("connection: close"));
            closing.begin();
            release.notify_one();
            let mut rest = Vec::new();
            client.read_to_end(&mut rest).await.unwrap();
            assert_eq!(rest, b"def");
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn closing_marks_both_peer_answers_and_admission_refusals() {
    timeout(
        SECOND * 10,
        server(async |address, closing, control, _| {
            closing.begin();
            for status in [200, 503] {
                if status == 503 {
                    control.request();
                }
                let mut client = TcpStream::connect(address).await.unwrap();
                let peer = client.local_addr().unwrap();
                send(&mut client, "/peer").await;
                let mut answer = String::new();
                client.read_to_string(&mut answer).await.unwrap();
                let (head, body) = answer.split_once("\r\n\r\n").unwrap();
                assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{head}");
                assert!(
                    head.to_ascii_lowercase()
                        .lines()
                        .any(|line| line == "connection: close"),
                    "{head}"
                );
                if status == 200 {
                    assert_eq!(body, peer.to_string());
                }
            }
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn closing_lets_an_idle_keep_alive_peer_receive_its_next_answer() {
    timeout(
        SECOND * 10,
        server(async |address, closing, _, _| {
            let mut client = TcpStream::connect(address).await.unwrap();
            let peer = client.local_addr().unwrap().to_string();
            send(&mut client, "/peer").await;
            let mut first = Vec::new();
            while !first.ends_with(peer.as_bytes()) {
                first.push(client.read_u8().await.unwrap());
                assert!(first.len() < 8192);
            }
            assert!(
                !String::from_utf8(first)
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("connection: close")
            );
            closing.begin();
            send(&mut client, "/peer").await;
            let mut second = String::new();
            client.read_to_string(&mut second).await.unwrap();
            assert!(second.starts_with("HTTP/1.1 200 ") && second.ends_with(&peer));
            assert!(
                second
                    .to_ascii_lowercase()
                    .contains("\r\nconnection: close\r\n")
            );
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn closing_from_final_body_poll_blocks_a_pipelined_request() {
    // The second frame size forces a flush within Hyper's write loop,
    // before its usual end-of-poll flush.
    for (path, expected) in [
        ("/last", "end".to_owned()),
        ("/last?large", "x".repeat(420_000)),
    ] {
        timeout(SECOND * 10, server(async |address, _, _, _| {
            let mut client = TcpStream::connect(address).await.unwrap();
            let requests = format!(
                "GET {path} HTTP/1.1\r\nHost: test\r\n\r\nGET /peer HTTP/1.1\r\nHost: test\r\n\r\n"
            );
            client.write_all(requests.as_bytes()).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "));
            let body = response.split_once("\r\n\r\n").unwrap().1;
            assert_eq!(body.len(), expected.len());
            assert!(body == expected);
        })).await.unwrap();
    }
}

#[tokio::test]
async fn closing_overrides_http_ten_keep_alive_on_admission_refusal() {
    timeout(
        SECOND * 10,
        server(async |address, closing, control, _| {
            closing.begin();
            control.request();
            let mut client = TcpStream::connect(address).await.unwrap();
            client
                .write_all(b"GET /peer HTTP/1.0\r\nHost: test\r\nConnection: keep-alive\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.0 503 "));
            assert!(
                response
                    .to_ascii_lowercase()
                    .contains("\r\nconnection: close\r\n")
            );
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn supervised_drain_closes_an_idle_peer_without_force() {
    timeout(SECOND * 10, async {
        let (mut client, report) = drain_server(async |address, _, _, _| {
            let mut client = TcpStream::connect(address).await.unwrap();
            let peer = client.local_addr().unwrap().to_string();
            send(&mut client, "/peer").await;
            let mut first = Vec::new();
            while !first.ends_with(peer.as_bytes()) {
                first.push(client.read_u8().await.unwrap());
                assert!(first.len() < 8192);
            }
            assert!(
                !String::from_utf8(first)
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("connection: close")
            );
            client
        })
        .await;
        assert!(!report.forced_cancellation);
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn supervised_force_close_drops_a_pending_body_after_notice() {
    timeout(SECOND * 10, async {
        let ((mut client, release), report) = drain_server(async |address, closing, _, release| {
            let mut client = TcpStream::connect(address).await.unwrap();
            send(&mut client, "/stream").await;
            let mut first = Vec::new();
            while !first.ends_with(b"\r\n\r\nabc") {
                first.push(client.read_u8().await.unwrap());
                assert!(first.len() < 8192);
            }
            assert!(first.starts_with(b"HTTP/1.1 200 "));
            closing.begin();
            (client, release)
        })
        .await;
        assert!(report.forced_cancellation);
        assert_eq!(
            Arc::strong_count(&release),
            1,
            "pending body survived shutdown"
        );
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

#[test]
fn upgrade_refusal_closes_http_ten_keep_alive_before_notice() {
    let capture = crate::capture::Capture::new();
    let mut request_id = String::new();
    capture.block_on(async {
        timeout(
            SECOND * 10,
            server(async |address, _, _, _| {
                let mut client = TcpStream::connect(address).await.unwrap();
                client
                    .write_all(
                        b"GET /upgrade HTTP/1.0\r\nHost: test\r\nConnection: keep-alive\r\n\r\n",
                    )
                    .await
                    .unwrap();
                let mut response = String::new();
                client.read_to_string(&mut response).await.unwrap();
                assert!(response.starts_with("HTTP/1.0 501 "), "{response}");
                let headers = response.to_ascii_lowercase();
                for header in [
                    "connection: close",
                    "cache-control: no-store",
                    "x-content-type-options: nosniff",
                    "referrer-policy: no-referrer",
                ] {
                    assert!(headers.lines().any(|line| line == header), "{headers}");
                }
                request_id = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("x-request-id: "))
                    .unwrap()
                    .to_owned();
                assert_eq!(request_id.len(), 36);
            }),
        )
        .await
        .unwrap();
    });
    let text = capture.text();
    let mut events = text
        .lines()
        .filter_map(|line| line.split_once("HTTP response boundary finished"));
    let (_, event) = events.next().unwrap();
    assert!(events.next().is_none(), "duplicate completion: {text}");
    assert!(event.contains(&format!("request_id=\"{request_id}\"")));
    assert!(
        event.contains("status=501") && event.contains("http_outcome=\"server_error\""),
        "{text}"
    );
}

#[tokio::test]
async fn retiring_stream_survives_client_write_half_close() {
    timeout(
        SECOND * 10,
        server(async |address, closing, _, release| {
            let mut client = TcpStream::connect(address).await.unwrap();
            send(&mut client, "/stream").await;
            let mut first = Vec::new();
            while !first.ends_with(b"\r\n\r\nabc") {
                first.push(client.read_u8().await.unwrap());
                assert!(first.len() < 8192);
            }
            closing.begin();
            client.shutdown().await.unwrap();
            release.notify_one();
            let mut rest = Vec::new();
            client.read_to_end(&mut rest).await.unwrap();
            assert_eq!(rest, b"def");
        }),
    )
    .await
    .unwrap();
}
