use super::support::{self, TlsListener, WAIT};
use axum::{
    body::{Body, Bytes},
    routing::get,
};
use batter_axum::{
    GuardedRouter, HttpBoundary, HttpClosing, RequestPolicy, ResponseConstructionBudget,
};
use batter_core::{
    cleanup::CleanupBudget,
    lifecycle::{ShutdownBudget, Supervisor},
    operation::OperationOwner,
    startup::Startup,
};
use futures_util::{StreamExt, stream};
use std::{convert::Infallible, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Notify,
    time::timeout,
};

// The download's headers have left before the notice, so nothing but the end of
// the TLS session tells this peer that the connection is over and nothing is cut.
#[tokio::test]
async fn download_cut_over_by_notice_arrives_whole_and_ends_the_tls_session() {
    let (server_config, client_config) = support::certificates();
    let cleanup = CleanupBudget::new(WAIT, WAIT, WAIT).unwrap();
    let mut supervisor = Supervisor::new(ShutdownBudget::new(WAIT, WAIT, WAIT, cleanup).unwrap());
    let handle = supervisor.handle();
    let release = Arc::new(Notify::new());
    let held = release.clone();
    let download = get(move || {
        let held = held.clone();
        async move {
            let first = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"first")) });
            let last = stream::once(async move {
                held.notified().await;
                Ok(Bytes::from_static(b"last"))
            });
            Body::from_stream(first.chain(last))
        }
    });
    let app = HttpBoundary::new(RequestPolicy::new(
        handle.operation_admission(),
        ResponseConstructionBudget::new(WAIT).unwrap(),
    ))
    .assemble(GuardedRouter::new().route("/download", download))
    .await
    .unwrap();
    let (listener, _observations) = TlsListener::bind(server_config).await;
    let address = listener.address();
    let closing = HttpClosing::default();
    app.register_http1_with_connect_info_in(&mut supervisor, "http", listener, closing.clone())
        .unwrap();
    let running = Startup::scoped(
        supervisor,
        OperationOwner::new(WAIT).unwrap().into_context(),
        cleanup,
        |_scope| Box::pin(async { Ok::<_, std::io::Error>(()) }),
    )
    .start()
    .finish()
    .await
    .unwrap();
    running.status().wait_ready().await.unwrap();

    timeout(WAIT, async {
        let mut client = support::connect(&client_config, address).await;
        client
            .write_all(b"GET /download HTTP/1.1\r\nHost: listener.test\r\n\r\n")
            .await
            .unwrap();
        let mut wire = Vec::new();
        while !wire.windows(5).any(|bytes| bytes == b"first") {
            assert_ne!(client.read_buf(&mut wire).await.unwrap(), 0);
        }
        closing.begin();
        release.notify_one();
        // Reading to the end fails on a session that ends without `close_notify`.
        client.read_to_end(&mut wire).await.unwrap();
        assert!(wire.ends_with(b"\r\nlast\r\n0\r\n\r\n"));
    })
    .await
    .expect("the connection was not closed");

    handle.request();
    let report = running.wait().await.unwrap();
    assert!(report.is_success(), "{report:?}");
}
